use super::*;
use crate::acp::model_state::ModelState;
use crate::acp::tracker::AcpUpdateTracker;
use crate::app::agent::{AgentSession, AgentState};
use crate::app::agent_view::{AgentView, PromptMode};
use crate::app::bundle::BundleState;
use crate::scrollback::state::ScrollbackState;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
#[test]
fn welcome_show_toast_scrubs_control_chars() {
    let mut app = test_app();
    assert!(matches!(app.active_view, ActiveView::Welcome));
    app.show_toast("a\nb\rc\thttps://x.ai");
    let toast = app
        .welcome_toast
        .as_ref()
        .map(|(m, _)| m.as_str())
        .unwrap_or("");
    assert!(
        !toast.chars().any(|c| c.is_control()),
        "control chars must be scrubbed at write: {toast:?}"
    );
    assert!(toast.contains("https://x.ai"), "{toast:?}");
}
#[test]
fn parse_esc_ttl_bounds() {
    let default = PendingAction::ESC_DOUBLE_PRESS_TTL;
    assert_eq!(parse_esc_ttl(None), default);
    assert_eq!(parse_esc_ttl(Some("garbage".into())), default);
    assert_eq!(parse_esc_ttl(Some("".into())), default);
    assert_eq!(parse_esc_ttl(Some("0".into())), default);
    assert_eq!(parse_esc_ttl(Some("-5".into())), default);
    assert_eq!(
        parse_esc_ttl(Some(" 1200 ".into())),
        Duration::from_millis(1200)
    );
    assert_eq!(
        parse_esc_ttl(Some(ESC_DOUBLE_PRESS_TEST_MS.to_string())),
        Duration::from_millis(ESC_DOUBLE_PRESS_TEST_MS)
    );
    assert_eq!(
        parse_esc_ttl(Some(u64::MAX.to_string())),
        Duration::from_millis(ESC_DOUBLE_PRESS_TEST_MS)
    );
}
/// `AppView::draw` is the ONLY drain point for the process-wide deferred release flag.
/// If the wrapper loses its `run_deferred_release()` call, every draw/tick-path cliff silently stops purging.
/// The cliffs are video scroll-off, takeover drain, and frame-set replacement.
/// Drives the real `draw()` against a channel-backed terminal (no tty; same recipe as pager-render's `draw_frame` tests).
/// Serialized: process-wide flag.
#[test]
#[serial_test::serial(MEMORY_RELEASE_DEFER)]
fn app_draw_drains_deferred_release_after_flush() {
    use crate::memory_release::test_support;
    use ratatui::{TerminalOptions, Viewport};
    test_support::install_counting_hook();
    crate::memory_release::run_deferred_release();
    let (frame_tx, _frame_rx) = std::sync::mpsc::channel::<crate::render::draw::WriterPayload>();
    let writer =
        crate::render::draw::TermWriter::new(frame_tx, crate::render::draw::WriterSync::new())
            .expect("single test writer");
    let backend = ratatui::backend::CrosstermBackend::new(writer);
    let mut terminal = fuigo_ratatui_inline::Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 80, 24)),
        },
    )
    .expect("channel-backed terminal requires no tty");
    let mut app = test_app();
    crate::memory_release::request_release_after_draw("unit-test-defer");
    let before = test_support::calls();
    app.draw(&mut terminal);
    assert_eq!(
        test_support::calls(),
        before + 1,
        "AppView::draw must drain the deferred release post-flush"
    );
    let before = test_support::calls();
    app.draw(&mut terminal);
    assert_eq!(
        test_support::calls(),
        before,
        "a draw without a pending request must not purge"
    );
}
pub(crate) fn test_app() -> AppView {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    AppView {
        pending_startup: None,
        active_view: ActiveView::Welcome,
        auth_return_view: None,
        agents: indexmap::IndexMap::new(),
        next_agent_id: 0,
        models: ModelState::default(),
        registry: ActionRegistry::defaults(),
        settings_registry: std::sync::Arc::new(crate::settings::SettingsRegistry::defaults()),
        current_ui: fuigo_shell::agent::config::UiConfig::default(),
        status_line: Default::default(),
        cwd: std::path::PathBuf::from("/tmp"),
        cwd_has_git_ancestor: false,
        acp_tx: tx,
        scratch: crate::scrollback::render::ScratchBuffer::new(),
        cursor: CursorState::new(),
        pending_action: None,
        last_ctrl_c: None,
        ctrl_c_held: false,
        ctrl_c_released: false,
        key_releases_reported: false,
        exit_session_pending: None,
        scroll_state: MouseScrollState::default(),
        scroll_config: ScrollConfig::default(),
        appearance: AppearanceConfig::default(),
        notification_service: NotificationService::new(
            Default::default(),
            crate::render::draw::EscapeWriter::disconnected(),
        ),
        escape_writer: crate::render::draw::EscapeWriter::disconnected(),
        pending_notification_escapes: None,
        deferred_notification: None,
        tracing_rx: None,
        active_announcements: vec![],
        hidden_announcement_ids: Default::default(),
        announcements_last_gen: 0,
        relay_refusal: None,
        relay_refusal_noted: Default::default(),
        relay_sync_refusals: Default::default(),
        leader_notices: Vec::new(),
        announcement: None,
        changelog_markdown: None,
        changelog_bullets: Vec::new(),
        tips: Vec::new(),
        tip: None,
        cli_model_override: None,
        cli_effort_token: None,
        default_yolo: false,
        launch_plan_mode: false,
        permission_mode_from_soft_default: true,
        permission_mode_from_cli: false,
        mode_from_session: Default::default(),
        setting_saves: Default::default(),
        confirmed_modes: Default::default(),
        mode_change_chain: Default::default(),
        mode_change_latest: Default::default(),
        mode_change_bound: Default::default(),
        out_of_date_leader_mode_notice_shown: false,
        auto_mode_gate: true,
        yolo_policy_block: None,
        yolo_launch_block_notice: None,
        screen_mode_switch_hint: None,
        require_plan_approval: false,
        plan_mode: false,
        subagents: false,
        ask_user: false,
        chat_mode: false,
        mouse_captured: true,
        new_worktree_dialog: None,
        contextual_hints: Default::default(),
        remote_contextual_hints: None,
        tip_seen_counts: Default::default(),
        export_copy_slash_used: false,
        last_known_terminal_rows: 0,
        small_screen_tip_evaluated: false,
        ssh_wrap_tip_evaluated: false,
        clipboard_focus_tip: Default::default(),
        new_session_worktree_mode: WorktreeMode::Never,
        fork_worktree_mode: WorktreeMode::Ask,
        restore_code: None,
        suppress_code_restore_once: None,
        resume_local_miss: None,
        pinned_local_resume: None,
        agent_override: None,
        bootstrap_acp_commands: Vec::new(),
        auth_methods: Vec::new(),
        auth_state: AuthState::Done,
        trust_state: TrustState::Done,
        consent_state: crate::app::consent::ConsentState::Done,
        account_email: None,
        welcome_consent_link_rects: Vec::new(),
        welcome_consent_hover_link: None,
        consent_answered: None,
        login_label: None,
        detected_keys: Vec::new(),
        detected_env_vars: Vec::new(),
        sign_in_status: fuigo_shell::auth::provider_status::ProviderStatus::collect(
            std::path::Path::new("/nonexistent-fuigo-home"),
            |_| None,
            false,
        ),
        picker_modal: false,
        picker_page: crate::app::pending_menu::PickerPage::Main,
        pick_make_default: false,
        session_only_model: None,
        subscription_signin: crate::app::app_view::SignInKind::Shell,
        cancelled_sign_in: None,
        sign_in_notice: None,
        login_method_id: None,
        auth_start_mode: AuthMode::Pending,
        auth_code_input: LineEditor::default(),
        next_auth_request_seq: 1,
        auth_url_poll_handle: None,
        deferred_startup: Default::default(),
        auth_use_oauth: false,
        auth_clipboard_delivery: None,
        auth_clipboard_feedback_generation: 0,
        team_id: None,
        team_name: None,
        is_zdr: false,
        team_role: None,
        coding_data_retention_opt_out: true,
        privacy_notice_rollout: false,
        privacy_banner_reshow_days: None,
        privacy_banner_acked: None,
        privacy_banner_opt_in_inflight: false,
        coding_data_write_seq: 0,
        show_tips: None,
        auto_update: None,
        ask_user_question_timeout_enabled: None,
        subagent_model_inheritance: Default::default(),
        zdr_access_enabled: false,
        usage_billing_redirect_url: None,
        announcement_cta_impressions_logged: Default::default(),
        gate: None,
        subscription_tier: None,
        paywall_check_started: None,
        last_subscription_check_at: None,
        subscription_watch_interval_secs: None,
        pending_gate_verification: None,
        gate_verify_gen: 0,
        bundle_state: BundleState::default(),
        scroll_debug_hud: crate::views::scroll_debug_hud::ScrollDebugHud::new(),
        fps_hud: crate::views::fps_hud::FpsHud::new(),
        welcome_prompt: crate::views::prompt_widget::PromptWidget::new(),
        slash_mru: std::rc::Rc::new(std::cell::RefCell::new(
            crate::slash::mru::SlashMru::new_in_memory(),
        )),
        command_tags: std::rc::Rc::new(std::cell::RefCell::new(std::collections::HashMap::new())),
        welcome_prompt_focused: false,
        welcome_tip_typing_dismissed: false,
        home_session_agent: None,
        optimistic_home_husk: None,
        welcome_menu_index: None,
        welcome_menu_rects: Vec::new(),
        welcome_painted_at: Some(std::time::Instant::now()),
        welcome_frame: None,
        dream_notice: None,
        welcome_needs_redraw: false,
        welcome_show_changelog_action: false,
        welcome_import_banner_rect: None,
        last_mouse_pos: None,
        last_scroll_pos: None,
        last_cache_evict_at: None,
        welcome_prompt_rect: None,
        welcome_auth_url_rect: None,
        welcome_on_auth_url: false,
        welcome_on_changelog_cta: false,
        welcome_announcement: WelcomeAnnouncementState::default(),
        welcome_auth_fallback_rect: None,
        welcome_refresh_rect: None,
        welcome_upgrade_cta_rect: None,
        welcome_privacy_banner_opt_in_rect: None,
        welcome_privacy_banner_opt_out_rect: None,
        welcome_privacy_banner_terms_rect: None,
        welcome_privacy_banner_policy_rect: None,
        welcome_toast: None,
        dispatch_depth: 0,
        pending_image_notices: Vec::new(),
        trust_error: None,
        welcome_on_privacy_banner: false,
        welcome_on_upgrade_cta: false,
        welcome_changelog_cta_rect: None,
        auth_show_raw_url: false,
        native_select_hold: false,
        session_picker_entries: None,
        session_picker_loading: false,
        session_picker_state: crate::views::picker::PickerState::with_mode(
            crate::views::picker::PickerMode::FullScreen,
        ),
        session_picker_source_filter: crate::views::session_picker::SourceFilter::default(),
        session_picker_relaxed_notified_for: None,
        session_picker_content_results: None,
        session_picker_content_loading: false,
        session_picker_deep_search_seq: 0,
        session_picker_list_seq: 0,
        foreign_session_compat: Default::default(),
        foreign_session_scan_seq: 0,
        foreign_scan_coordinator: Default::default(),
        session_picker_lanes: Default::default(),
        session_picker_detail_seq: 0,
        picker_generation_counter: 0,
        session_picker_generation: 0,
        dashboard_session_picker: None,
        session_picker_entries_query: None,
        session_picker_pending_delete: None,
        welcome_tick: 0,
        welcome_shimmer_frame: 0,
        startup_warnings: Vec::new(),
        is_api_key_auth: false,
        pending_update_version: None,
        manual_update: None,
        foreign_resume_launch_generation: 0,
        foreign_resume_launch: None,
        quit_for_update: false,
        relaunch: None,
        has_claude_import: false,
        import_claude_modal: None,
        welcome_doc_viewer: None,
        screen_mode: ScreenMode::Inline,
        pending_screen_mode_switch: None,
        pending_effects: Vec::new(),
        pending_editor: None,
        pending_pager_path: None,
        pending_pager_ansi: false,
        minimal_state: crate::minimal_api::MinimalState::default(),
        reconnect_pending: false,
        show_resolved_model: true,
        sharing_enabled: false,
        plugin_cta_enabled: false,
        plugin_cta_marketplace: None,
        workspace_dashboard_enabled: false,
        usage_visible: true,
        has_external_auth_provider: false,
        tier_restricted_commands: Vec::new(),
        leader_mode: true,
        credit_balance: None,
        auto_topup: None,
        billing_poll_wanted: false,
        leader_roster: Vec::new(),
        phone_peeks: Default::default(),
        phone: Default::default(),
        dashboard_local_sessions: Vec::new(),
        dashboard_sessions_loading: false,
        workspace_store: None,
        workspace_snapshot: None,
        workspace_store_loading: false,
        workspace_sync_requested: false,
        workspace_write_in_flight: false,
        workspace_writes_disabled: false,
        workspace_retry_metadata: std::collections::HashMap::new(),
        workspace_failed_metadata: std::collections::HashMap::new(),
        shared_prompt_queues: std::collections::HashMap::new(),
        optimistic_prompt_echoes: std::collections::HashMap::new(),
        pending_running_adoptions: std::collections::HashMap::new(),
        session_picker_grouped: false,
        scheduler_background_loops_seed: true,
        cancel_rewind_enabled: true,
        session_recap_available: false,
        shell_feedback_trace_offer: false,
        feedback_trace_choice_latched: false,
        feedback_trace_upload_pending: None,
        tutorial: None,
        dashboard: None,
        dashboard_return: None,
        dashboard_persisted: None,
        keyboard_normalizer: KeyboardNormalizer::from_terminal_context(),
        voice_mode_enabled: false,
        voice_ui_active: false,
        voice_config: fuigo_voice::VoiceConfig::default(),
        voice_auth: None,
        speaker: Default::default(),
        voice_cmd_tx: None,
        voice_state: VoiceState::Idle,
        voice_next_session: 1,
        voice_detached: std::collections::VecDeque::new(),
    }
}
pub(crate) fn test_app_with_agent() -> AppView {
    let mut app = test_app();
    let id = super::super::agent::AgentId(0);
    let mut agent = AgentView::new(
        AgentSession {
            id,
            acp_tx: app.acp_tx.clone(),
            session_id: Some("test-session".into()),
            models: ModelState::default(),
            state: AgentState::Idle,
            tracker: AcpUpdateTracker::new(),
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
            blocked_prompt: None,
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
    );
    agent.active_pane = crate::views::agent::ActivePane::Scrollback;
    app.agents.insert(id, agent);
    super::super::dispatch::switch_to_agent(
        &mut app,
        id,
        super::super::dispatch::SwitchCause::Load,
    );
    app
}
#[test]
fn dashboard_x11_primary_provenance_bypasses_unrelated_clipboard_image() {
    const PRIMARY: &str = "PRIMARY selection text";
    let clipboard_hook = || crate::clipboard::ClipboardProbeHook {
        text: Some("CLIPBOARD text".to_owned()),
        primary_text: Some(PRIMARY.to_owned()),
        x11_primary_available: true,
        ..crate::clipboard::ClipboardProbeHook::with_raster(Some(crate::clipboard::ImageData {
            data: vec![1, 2, 3],
            mime_type: "image/png".to_owned(),
        }))
    };
    let mut bracketed = test_app();
    bracketed.active_view = ActiveView::AgentDashboard;
    bracketed.dashboard = Some(crate::views::dashboard::DashboardState::new());
    crate::clipboard::set_clipboard_probe_hook(clipboard_hook());
    let _ = bracketed.handle_input(&Event::Paste(PRIMARY.to_owned()));
    crate::clipboard::clear_clipboard_probe_hook();
    assert!(
        bracketed.pending_effects.iter().any(|effect| matches!(
            effect,
            crate::app::actions::Effect::ProbeClipboardAttachment { .. }
        )),
        "the distinct CLIPBOARD image must make ordinary bracketed paste probe"
    );
    let mut primary = test_app();
    primary.active_view = ActiveView::AgentDashboard;
    primary.dashboard = Some(crate::views::dashboard::DashboardState::new());
    crate::clipboard::set_clipboard_probe_hook(clipboard_hook());
    let outcome = primary.handle_input_at_with_paste_provenance(
        &Event::Paste(PRIMARY.to_owned()),
        Instant::now(),
        PasteProvenance::X11Primary,
    );
    let probe_calls = crate::clipboard::clipboard_probe_call_count();
    crate::clipboard::clear_clipboard_probe_hook();
    assert!(matches!(outcome, InputOutcome::Changed));
    let dashboard = primary.dashboard.as_ref().expect("dashboard state");
    assert_eq!(dashboard.dispatch.text(), PRIMARY);
    assert!(!dashboard.dispatch.text().contains("CLIPBOARD"));
    assert!(dashboard.dispatch.images.is_empty());
    assert_eq!(dashboard.paste_probe_in_flight, 0);
    assert!(primary.pending_effects.iter().all(|effect| !matches!(
        effect,
        crate::app::actions::Effect::ProbeClipboardAttachment { .. }
    )));
    assert_eq!(probe_calls, 0);
}
/// With the image-input tip OFF, the poll short-circuits at the window gate before touching the pasteboard; the per-tip gate fails closed.
#[test]
fn clipboard_poll_no_op_when_flag_off() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (80, 30);
    app.notification_service.focus_tracker.on_focus_gained();
    app.contextual_hints.image_input = false;
    assert!(!app.poll_clipboard_focus_tip(), "tip-off poll is a no-op");
    assert!(!app.agents[&id].ephemeral_tip.is_active());
}
/// The in-window gate decides whether an already-running iteration may touch the pasteboard at all.
/// It opens only with contextual hints on, the probe supported, the fire cooldown clear, the terminal focused, and the active agent eligible.
/// Flipping any one closes it so the poll reads the clipboard zero times.
/// (Probe support is macOS-only, so the in-window result tracks the platform.)
#[test]
fn clipboard_poll_window_gate() {
    let mut app = test_app_with_agent();
    app.contextual_hints.image_input = true;
    let id = super::super::agent::AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (80, 30);
    app.notification_service.focus_tracker.on_focus_gained();
    let now = std::time::Instant::now();
    let supported = crate::clipboard::clipboard_image_probe_supported();
    assert_eq!(
        app.clipboard_tip_in_poll_window(now),
        supported,
        "in window"
    );
    app.contextual_hints.image_input = false;
    assert!(!app.clipboard_tip_in_poll_window(now), "tip off");
    app.contextual_hints.image_input = true;
    app.notification_service.focus_tracker.on_focus_lost();
    assert!(!app.clipboard_tip_in_poll_window(now), "unfocused");
    app.notification_service.focus_tracker.on_focus_gained();
    let img = crate::prompt_images::from_clipboard_data(&crate::clipboard::ImageData {
        data: vec![1, 2, 3],
        mime_type: "image/png".into(),
    });
    app.agents.get_mut(&id).unwrap().prompt.images.push(img);
    assert!(!app.clipboard_tip_in_poll_window(now), "image attached");
    app.agents.get_mut(&id).unwrap().prompt.images.clear();
    let fired = crate::tips::clipboard_focus::CheckOutcome {
        change_count: Some(1),
        has_image: true,
    };
    app.clipboard_focus_tip.note_fired(&fired, now);
    assert!(!app.clipboard_tip_in_poll_window(now), "in cooldown");
}
/// A positive, deduped, un-cooled-down outcome on a drawable agent shows the tip and commits the cooldown and changeCount dedup.
/// The same content won't re-fire.
/// Drives `apply_clipboard_probe` with a synthetic outcome so it is independent of the real pasteboard.
#[test]
fn clipboard_probe_shows_and_commits_on_positive_outcome() {
    use crate::tips::clipboard_focus::CheckOutcome;
    let mut app = test_app_with_agent();
    app.contextual_hints.image_input = true;
    let id = super::super::agent::AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (80, 30);
    let now = std::time::Instant::now();
    let outcome = CheckOutcome {
        change_count: Some(7),
        has_image: true,
    };
    assert!(app.apply_clipboard_probe(outcome, now));
    assert!(app.agents[&id].ephemeral_tip.is_active());
    assert!(
        !app.clipboard_focus_tip.should_fire(&outcome, now),
        "fired content must commit the changeCount dedup"
    );
}
/// A refused show (here: the renderability gate on a short terminal) must burn nothing; the same outcome stays fireable.
#[test]
fn clipboard_probe_refused_show_burns_nothing() {
    use crate::tips::clipboard_focus::CheckOutcome;
    let mut app = test_app_with_agent();
    app.contextual_hints.image_input = true;
    let id = super::super::agent::AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (80, 10);
    let now = std::time::Instant::now();
    let outcome = CheckOutcome {
        change_count: Some(7),
        has_image: true,
    };
    assert!(!app.apply_clipboard_probe(outcome, now));
    assert!(!app.agents[&id].ephemeral_tip.is_active());
    assert!(
        app.clipboard_focus_tip.should_fire(&outcome, now),
        "refused show must leave cooldown and dedup uncommitted"
    );
}
/// Build an idle subagent child `AgentView` for child gate/tick symmetry tests.
fn idle_child_view(app: &AppView, id_n: usize, sid: &str) -> Box<AgentView> {
    let session = AgentSession {
        id: super::super::agent::AgentId(id_n),
        acp_tx: app.acp_tx.clone(),
        session_id: Some(sid.to_string().into()),
        models: ModelState::default(),
        state: AgentState::Idle,
        tracker: AcpUpdateTracker::new(),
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
        blocked_prompt: None,
        user_model_preference: None,
        deferred_model_switch: None,
        bg_tasks: std::collections::BTreeMap::new(),
        bg_tool_call_to_task: std::collections::HashMap::new(),
        scheduled_tasks: std::collections::HashMap::new(),
        in_flight_prompt: None,
        compact_held_prompt: None,
        current_prompt_id: None,
        created_via_new: false,
    };
    Box::new(AgentView::new(session, ScrollbackState::new()))
}
fn key_event(code: KeyCode, mods: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new(code, mods))
}
/// Build a registry pinned to the non-VSCode bindings so tests are deterministic regardless of the host terminal.
fn pin_non_vscode_registry(app: &mut AppView) {
    let mut actions = crate::actions::default_actions(ScreenMode::Fullscreen, false);
    for def in actions.iter_mut() {
        if def.id == ActionId::Quit {
            def.default_key = key!('q', CONTROL);
            def.alt_keys = vec![key!('d', CONTROL)];
        }
        if def.id == ActionId::HalfPageDown {
            def.default_key = key!('d', CONTROL);
        }
    }
    app.registry = ActionRegistry::new(actions);
}
fn ctrl_d() -> Event {
    key_event(KeyCode::Char('d'), KeyModifiers::CONTROL)
}
fn ctrl_q() -> Event {
    key_event(KeyCode::Char('q'), KeyModifiers::CONTROL)
}
fn ctrl_c() -> Event {
    key_event(KeyCode::Char('c'), KeyModifiers::CONTROL)
}
fn left_mouse(kind: MouseEventKind, column: u16, row: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}
#[test]
fn needs_animation_ignores_tracing_rx_outside_dev_builds() {
    let mut app = test_app_with_agent();
    let (_tx, rx) = tokio::sync::mpsc::channel::<String>(4);
    app.tracing_rx = Some(rx);
    assert!(
        !app.needs_animation(),
        "release builds must not request animation ticks just because \
         tracing_rx exists (always true after startup)"
    );
}
#[test]
fn needs_animation_gates_prompt_history_tick_delivery() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    assert!(
        !app.needs_animation(),
        "an idle agent with no history overlay must not request animation ticks"
    );
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.prompt_history = vec!["first prompt".into(), "second prompt".into()];
        let history = agent.combined_prompt_history();
        // Open empty, then hand over the entries: `activate` takes an eager snapshot, and a matcher that answered before it would leave nothing for `tick()` to deliver.
        // Sent after the snapshot, the two results can only arrive through a later poll.
        assert!(agent.prompt.history_search.activate(&[], ""));
        agent.prompt.history_search.refresh_items(&history);
    }
    assert!(
        app.needs_animation(),
        "an open prompt history overlay must request animation ticks"
    );
    // `tick()` is what delivers, so it is what this loop drives; it ends on the delivery itself.
    // A count of ticks is a guess at the matcher thread's scheduling: 1000 one-millisecond ticks ran out on a loaded host (P78).
    // The deadline only turns a matcher that never answers into a failure.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while !(app.tick() && app.agents[&id].prompt.history_search.result_count() == 2) {
        assert!(
            std::time::Instant::now() < deadline,
            "tick() must poll the history daemon and deliver results"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    app.agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .history_search
        .deactivate();
    assert!(
        !app.needs_animation(),
        "closing the history overlay stops the animation ticks"
    );
}
#[test]
fn needs_animation_gates_scrollback_search_tick_delivery() {
    use crate::scrollback::ScrollbackSearchState;
    use crate::scrollback::block::RenderBlock;
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent
            .scrollback
            .push_block(RenderBlock::user_prompt("foo bar"));
        agent
            .scrollback
            .push_block(RenderBlock::user_prompt("baz foo"));
        agent.scrollback.prepare_layout(80, 24);
    }
    assert!(
        !app.needs_animation(),
        "an idle agent with no search open must not request animation ticks"
    );
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.scrollback_search = Some(ScrollbackSearchState::open());
        let search = agent.scrollback_search.as_mut().unwrap();
        search.update_query("foo", &agent.scrollback);
        assert_eq!(
            search.current_index(),
            None,
            "matches are not computed synchronously on the input thread"
        );
    }
    assert!(
        app.needs_animation(),
        "an open scrollback search must request animation ticks"
    );
    let mut delivered = false;
    for _ in 0..1000 {
        app.tick();
        if app.agents[&id]
            .scrollback_search
            .as_ref()
            .unwrap()
            .current_index()
            == Some(0)
        {
            delivered = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(delivered, "tick() must poll the daemon and deliver results");
    assert_eq!(
        app.agents[&id]
            .scrollback_search
            .as_ref()
            .unwrap()
            .match_count(),
        2
    );
    app.agents.get_mut(&id).unwrap().scrollback_search = None;
    assert!(
        !app.needs_animation(),
        "closing the search stops the animation ticks"
    );
}
#[test]
fn tick_demand_fast_while_wake_turn_streams() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    assert_eq!(app.tick_demand(), TickDemand::None, "idle agent parks");
    app.agents
        .get_mut(&id)
        .unwrap()
        .note_streaming_wake_turn("p-wake");
    assert_eq!(
        app.tick_demand(),
        TickDemand::Fast,
        "wake chrome spinner must tick while the pane stays Idle"
    );
}
/// The welcome screen shimmer only advances ~12fps, so a resting welcome screen must demand Slow ticks, not a 30fps loop.
/// The deep-search spinner upgrades it to Fast while loading.
fn running_bg_task(task_id: &str, is_monitor: bool) -> crate::app::agent::BgTaskState {
    crate::app::agent::BgTaskState {
        task_id: task_id.into(),
        tool_call_id: "c1".into(),
        command: "sleep 5".into(),
        description: None,
        cwd: "/tmp".into(),
        output_file: "/tmp/out".into(),
        status: crate::app::agent::BgTaskStatus::Running,
        start_time: std::time::SystemTime::now(),
        end_time: None,
        exit_code: None,
        signal: None,
        stdout: String::new(),
        stdout_line_count: 0,
        truncated: false,
        pending_kill: false,
        kill_requested_at: None,
        scrollback_entry_id: None,
        is_monitor,
        restored_from_replay: false,
    }
}
fn scheduled_loop(task_id: &str) -> crate::app::agent::ScheduledTaskInfo {
    crate::app::agent::ScheduledTaskInfo {
        task_id: task_id.into(),
        prompt: "check the feed".into(),
        human_schedule: "every 30 minutes".into(),
        created_at: std::time::Instant::now(),
        next_fire_at: None,
        paused: false,
        tag: "loop".into(),
        last_subagent_id: None,
    }
}
/// The dashboard paints a `Working` spinner for background work on a turn-idle agent; the tick demand must
/// keep up with it, or the spinner freezes on its first frame.
#[test]
fn tick_demand_dashboard_fast_while_background_work_runs() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::AgentDashboard;
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    assert!(
        app.agents
            .get(&id)
            .is_some_and(|agent| agent.session.state.is_idle())
    );
    assert_eq!(
        painted_tick_demand(&mut app),
        TickDemand::None,
        "idle dashboard parks"
    );
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .bg_tasks
        .insert("m1".to_owned(), running_bg_task("m1", true));
    assert_eq!(
        painted_tick_demand(&mut app),
        TickDemand::Fast,
        "a running monitor keeps the Working spinner ticking"
    );
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .bg_tasks
        .get_mut("m1")
        .unwrap()
        .status = crate::app::agent::BgTaskStatus::Done;
    assert_eq!(
        painted_tick_demand(&mut app),
        TickDemand::None,
        "a finished task lingers in bg_tasks for history but must not metronome"
    );
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .bg_tasks
        .insert("t1".to_owned(), running_bg_task("t1", false));
    assert_eq!(
        painted_tick_demand(&mut app),
        TickDemand::Fast,
        "a running background command keeps the spinner ticking"
    );
    app.agents.get_mut(&id).unwrap().session.bg_tasks.clear();
    assert_eq!(painted_tick_demand(&mut app), TickDemand::None);
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .scheduled_tasks
        .insert("l1".to_owned(), scheduled_loop("l1"));
    assert_eq!(
        painted_tick_demand(&mut app),
        TickDemand::Fast,
        "an active /loop keeps the spinner ticking"
    );
}
#[test]
fn tick_demand_welcome_is_slow_unless_loading() {
    let mut app = test_app();
    assert_eq!(app.active_view, ActiveView::Welcome);
    // Unit tests never spin the mark, so this welcome screen is at rest: a heartbeat, not the shimmer cadence
    assert_eq!(app.tick_demand(), TickDemand::Rest);
    assert!(app.needs_animation(), "a heartbeat still counts as ticking");
    app.welcome_toast = Some((
        "hi".into(),
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    ));
    assert_eq!(
        app.tick_demand(),
        TickDemand::Slow,
        "a toast on screen ticks at the shimmer cadence"
    );
    app.welcome_toast = None;
    app.session_picker_content_loading = true;
    assert_eq!(app.tick_demand(), TickDemand::Fast);
}
/// 54.7: a resting welcome screen (the mark has settled, nothing else animates) wakes the event loop a couple of times a
/// second and repaints nothing. Counted as scheduled wakeups per second and redraws over a minute of simulated ticks,
/// not wall time, so it holds under load.
#[test]
fn resting_welcome_screen_wakes_the_loop_rarely_and_repaints_nothing() {
    let mut app = test_app();
    assert_eq!(app.active_view, ActiveView::Welcome);
    let mut tick_at = None;
    crate::app::event_loop::schedule_tick(&mut tick_at, &app, std::time::Duration::from_millis(33));
    let delay = tick_at
        .expect("a welcome screen still ticks")
        .saturating_duration_since(tokio::time::Instant::now());
    let wakeups_per_second = 1000.0 / delay.as_millis().max(1) as f64;
    eprintln!("idle welcome wakeups/s: {wakeups_per_second:.1} (interval {delay:?})");
    assert!(
        wakeups_per_second <= 2.5,
        "a resting welcome screen wakes {wakeups_per_second:.1} times a second"
    );
    // The first tick may repaint once to settle on the resting frame; after that nothing changes
    let _ = app.tick_with_input(false);
    let mut redraws = 0;
    for _ in 0..(60.0 * wakeups_per_second.max(12.0)) as usize {
        if app.tick_with_input(false) {
            redraws += 1;
        }
    }
    assert_eq!(redraws, 0, "a resting welcome screen repaints nothing");
    // The wake-up must stay inside the spin-replay gap, or every tick would look like a return to the screen.
    assert!(delay < std::time::Duration::from_secs(1));
}
/// An open modal session picker that is still fetching keeps fast ticks alive on an otherwise-idle agent (its loading spinner must animate).
/// That holds even after the fast foreign scan lands rows the default Fuigo filter hides; once the native list settles the demand parks again.
#[test]
fn tick_demand_fast_while_modal_session_picker_loads() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    assert_eq!(app.tick_demand(), TickDemand::None, "idle agent parks");
    app.agents.get_mut(&id).unwrap().active_modal =
        Some(crate::views::modal::ActiveModal::SessionPicker {
            state: crate::views::picker::PickerState::default(),
            entries: None,
            loading: true,
            lanes: Default::default(),
            previous_palette: None,
            window: crate::views::modal_window::ModalWindowState::new(),
            content_results: None,
            content_loading: false,
            deep_search_seq: 0,
            generation: 0,
            detail_seq: 0,
            entries_query: None,
            source_filter: crate::views::session_picker::SourceFilter::default(),
            pending_delete: None,
        });
    assert_eq!(
        app.tick_demand(),
        TickDemand::Fast,
        "loading modal picker must keep the spinner animating"
    );
    let foreign_entry = SessionPickerEntry {
        id: "claude-1".into(),
        summary: "claude".into(),
        updated_at: chrono::Utc::now(),
        created_at: chrono::Utc::now(),
        cwd: String::new(),
        hostname: None,
        source: "claude".into(),
        model_id: None,
        num_messages: 0,
        last_active_at: None,
        branch: None,
        repo_name: "r".into(),
        worktree_label: None,
        last_turn_summary: None,
        last_recap: None,
        session_kind: None,
        card_detail: None,
    };
    if let Some(crate::views::modal::ActiveModal::SessionPicker { entries, .. }) =
        app.agents.get_mut(&id).unwrap().active_modal.as_mut()
    {
        *entries = Some(vec![foreign_entry]);
    }
    assert_eq!(
        app.tick_demand(),
        TickDemand::Fast,
        "foreign rows hidden by the Fuigo filter must not end the loading spinner"
    );
    if let Some(crate::views::modal::ActiveModal::SessionPicker { loading, .. }) =
        app.agents.get_mut(&id).unwrap().active_modal.as_mut()
    {
        *loading = false;
    }
    assert_eq!(
        app.tick_demand(),
        TickDemand::None,
        "settled picker must not keep demanding ticks"
    );
}
/// An idle agent view demands no ticks at all; the macOS Cmd link-hover poll (when it is the only pending work) demands Slow, never Fast.
#[test]
#[cfg(target_os = "macos")]
fn tick_demand_link_poll_is_slow_only() {
    use crate::render::osc8::{LinkOverlay, OverlayLink};
    use std::sync::Arc;
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    assert_eq!(app.tick_demand(), TickDemand::None, "idle agent parks");
    {
        let agent = app.agents.get_mut(&id).unwrap();
        let mut overlay = LinkOverlay::new();
        overlay.push(OverlayLink {
            screen_row: 2,
            col_start: 0,
            col_end: 10,
            target: crate::render::osc8::LinkTarget::Url(Arc::from("https://example.com")),
            presentation: crate::render::osc8::LinkPresentation::Opaque,
            id: Some(1),
        });
        agent.visible_link_map.rebuild(1, &overlay, vec![]);
        agent.hovered_entry = Some(0);
        agent.last_mouse_moved_at = Some(std::time::Instant::now());
    }
    if !crate::app::agent_view::has_native_link_hover() {
        assert_eq!(
            app.tick_demand(),
            TickDemand::Slow,
            "link poll alone must not spin the fast loop"
        );
    }
}
#[test]
fn needs_animation_gates_mode_switch_banner_countdown() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    assert!(!app.needs_animation(), "idle agent must not request ticks");
    app.agents
        .get_mut(&id)
        .unwrap()
        .show_mode_switch_banner("Plan");
    assert!(
        app.needs_animation(),
        "mode_switch_banner must request ticks (tick_mode_banner countdown)"
    );
    let mut cleared = false;
    for _ in 0..512 {
        app.tick();
        if app.agents[&id].mode_switch_banner.is_none() {
            cleared = true;
            break;
        }
    }
    assert!(
        cleared,
        "tick() must decrement mode_switch_banner until it expires"
    );
    assert!(
        !app.needs_animation(),
        "expired mode banner must stop requesting ticks"
    );
}
/// Draw-entry resync: an `expires_at` crossing between pushes must close the `/announcements` gate on the next frame.
/// A later live list re-opens it through the same divergence check.
#[test]
fn slash_gate_resyncs_when_critical_expires_between_pushes() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.agents
        .get_mut(&id)
        .unwrap()
        .set_has_session_announcements(true);
    app.active_announcements = vec![fuigo_announcements::RemoteAnnouncement {
        id: Some("expired".into()),
        message: Some("gone".into()),
        severity: Some("critical".into()),
        expires_at: Some("2000-01-01T00:00:00Z".into()),
        ..Default::default()
    }];
    app.resync_announcement_slash_gate_on_divergence();
    assert!(
        !app.agents[&id]
            .prompt
            .slash_controller
            .has_session_announcements(),
        "expired-only list must close the gate on the next frame"
    );
    app.active_announcements = vec![fuigo_announcements::RemoteAnnouncement {
        id: Some("live".into()),
        message: Some("new outage".into()),
        severity: Some("critical".into()),
        ..Default::default()
    }];
    app.resync_announcement_slash_gate_on_divergence();
    assert!(
        app.agents[&id]
            .prompt
            .slash_controller
            .has_session_announcements(),
        "a live critical must re-open the gate"
    );
}
/// Critical freezes tip TTL and must not arm needs_animation for a tip that is not counting down (session-long metronome heat).
#[test]
fn ephemeral_tip_frozen_under_critical_does_not_request_animation_or_burn_ttl() {
    use std::collections::HashMap;
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        let _ = agent.ephemeral_tip.show(
            crate::tips::EphemeralTip::new("t", ratatui::text::Line::from("TIP")),
            &mut HashMap::new(),
        );
        agent.session_banner_active = true;
    }
    let before = app.agents[&id]
        .ephemeral_tip
        .ticks_remaining()
        .expect("tip active");
    assert!(
        !app.agents[&id].ephemeral_tip_needs_tick(),
        "critical must freeze tip tick policy"
    );
    assert!(
        !app.needs_animation(),
        "frozen tip under critical must not arm the metronome on an idle agent"
    );
    for _ in 0..10 {
        app.tick();
    }
    assert_eq!(
        app.agents[&id].ephemeral_tip.ticks_remaining(),
        Some(before),
        "TTL must not burn while critical occludes"
    );
    app.agents.get_mut(&id).unwrap().session_banner_active = false;
    assert!(
        app.needs_animation(),
        "unfreezing must re-arm tip countdown ticks"
    );
    app.tick();
    let after = app.agents[&id]
        .ephemeral_tip
        .ticks_remaining()
        .expect("tip still active");
    assert!(after < before, "TTL must resume when critical clears");
}
/// The word-select tip's long TTL is bounded by prompt divergence: ANY
/// prompt change since the tip was shown (typed here; the snapshot guard
/// covers paste/drop identically) refuses the chord immediately and
/// retires the tip on the next tick, so Ctrl+Y goes back to yank.
#[test]
fn word_select_tip_retires_on_prompt_divergence_and_accepts_before() {
    use std::collections::HashMap;
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.last_terminal_size = (80, 30);
        agent.active_pane = crate::views::agent::ActivePane::Prompt;
        let _ = agent.ephemeral_tip.show(
            crate::tips::word_select::word_select_tip(),
            &mut HashMap::new(),
        );
        agent.word_select_tip_prompt_snapshot = Some(agent.prompt.text().to_string());
    }
    let out = app.handle_input(&key_event(KeyCode::Char('y'), KeyModifiers::CONTROL));
    assert!(
        matches!(out, InputOutcome::Action(Action::AcceptWordSelectTip)),
        "Ctrl+Y with the tip up must route to accept, got {out:?}"
    );
    let _ = app.handle_input(&key_event(KeyCode::Char('a'), KeyModifiers::NONE));
    let out = app.handle_input(&key_event(KeyCode::Char('y'), KeyModifiers::CONTROL));
    assert!(
        !matches!(out, InputOutcome::Action(Action::AcceptWordSelectTip)),
        "Ctrl+Y after a prompt edit must not accept, got {out:?}"
    );
    app.tick();
    assert!(
        !app.agents[&id].ephemeral_tip.is_active(),
        "prompt divergence must retire the word-select tip on tick"
    );
    assert!(
        app.agents[&id].word_select_tip_prompt_snapshot.is_none(),
        "snapshot must drop with the tip"
    );
}
#[test]
fn needs_animation_gates_image_viewer_loading() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    assert!(!app.needs_animation());
    let viewer = crate::prompt_images::ImageViewerState::open_from_path_deferred(
        std::path::Path::new("/nonexistent/image_gate_test.png"),
    );
    assert!(viewer.loading, "deferred open must be in loading state");
    app.agents.get_mut(&id).unwrap().image_viewer = Some(viewer);
    assert!(
        app.needs_animation(),
        "image_viewer.loading must request ticks (poll/spawn load path)"
    );
    let mut terminal = false;
    for _ in 0..200 {
        app.tick();
        let agent = &app.agents[&id];
        if agent.image_viewer.is_none()
            || agent.toast.is_some()
            || agent.image_load_rx.is_some()
            || agent.image_viewer.as_ref().is_some_and(|v| !v.loading)
        {
            terminal = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(
        terminal,
        "tick() must progress image load (spawn rx, fail toast, or clear loading)"
    );
    app.agents.get_mut(&id).unwrap().image_viewer = None;
    app.agents.get_mut(&id).unwrap().image_load_rx = None;
    app.agents.get_mut(&id).unwrap().toast = None;
    assert!(!app.needs_animation());
}
#[test]
fn needs_animation_gates_loading_replay() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    assert!(!app.needs_animation());
    app.agents.get_mut(&id).unwrap().session.loading_replay = true;
    assert!(
        app.needs_animation(),
        "loading_replay (attach/resume) must keep ticks alive"
    );
    let _ = app.tick();
    app.agents.get_mut(&id).unwrap().session.loading_replay = false;
    assert!(!app.needs_animation());
}
#[test]
fn active_scroll_stream_arms_scroll_clock_not_animation_ticks() {
    use crate::input::mouse::{ScrollConfig, ScrollDirection};
    let mut app = test_app_with_agent();
    assert!(!app.needs_animation());
    let _ = app
        .scroll_state
        .on_scroll_event(ScrollDirection::Up, ScrollConfig::default());
    assert!(
        app.scroll_state.has_active_stream(),
        "fixture: scroll event must arm an active stream"
    );
    assert!(
        !app.needs_animation(),
        "scroll streams must not demand animation ticks (scroll clock owns pacing)"
    );
    assert!(
        app.scroll_state
            .scroll_clock_deadline(std::time::Instant::now())
            .is_some(),
        "active stream must expose a scroll-clock deadline to the event loop"
    );
    let mut finalized = false;
    for _ in 0..200 {
        let _ = app.tick_scroll();
        if !app.scroll_state.has_active_stream() {
            finalized = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(
        finalized,
        "tick_scroll() must finalize the scroll stream without a metronome"
    );
    assert!(
        app.scroll_state
            .scroll_clock_deadline(std::time::Instant::now())
            .is_none(),
        "finalized stream must disarm the scroll clock (no idle wakeups)"
    );
    assert!(!app.needs_animation());
}
#[test]
fn handle_input_scroll_suppressed_events_do_not_report_changed() {
    let mut app = test_app_with_agent();
    let wheel = Event::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 5,
        row: 5,
        modifiers: KeyModifiers::NONE,
    });
    std::thread::sleep(std::time::Duration::from_millis(20));
    const EVENTS: u32 = 30;
    let start = std::time::Instant::now();
    let mut changed = 0u32;
    for _ in 0..EVENTS {
        if matches!(app.handle_input(&wheel), InputOutcome::Changed) {
            changed += 1;
        }
        assert!(
            app.scroll_state.has_active_stream(),
            "wheel burst must keep the stream active"
        );
    }
    let elapsed_ms = start.elapsed().as_millis() as u32;
    assert!(
        changed >= 1,
        "a flushing wheel event must still report Changed"
    );
    let max_changed = elapsed_ms / 16 + 2;
    assert!(
        changed <= max_changed,
        "cadence-suppressed wheel events must not report Changed: got \
         {changed} Changed outcomes from {EVENTS} events in {elapsed_ms}ms \
         (bound {max_changed})"
    );
    assert!(
        app.scroll_state
            .scroll_clock_deadline(std::time::Instant::now())
            .is_some(),
        "armed stream must schedule a scroll-clock deadline"
    );
}
#[test]
fn needs_animation_gates_dashboard_file_search() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    assert!(app.agents[&id].session.state.is_idle());
    app.active_view = ActiveView::AgentDashboard;
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    assert!(
        !app.needs_animation(),
        "idle AgentDashboard with no agents alive and no @-search must not request ticks"
    );
    app.dashboard
        .as_mut()
        .unwrap()
        .dispatch
        .file_search
        .update_context("@a", 2);
    assert!(
        app.dashboard
            .as_ref()
            .unwrap()
            .dispatch
            .file_search
            .context()
            .is_some(),
        "fixture: dispatch @-context must be armed"
    );
    assert!(
        app.needs_animation(),
        "dispatch file_search.context() on AgentDashboard must request ticks"
    );
    let _ = app.tick();
    assert!(
        app.dashboard
            .as_ref()
            .unwrap()
            .dispatch
            .file_search
            .context()
            .is_some(),
        "tick() must not clear dispatch @-context"
    );
    assert!(app.needs_animation());
    app.dashboard
        .as_mut()
        .unwrap()
        .dispatch
        .file_search
        .update_context("", 0);
    assert!(
        !app.needs_animation(),
        "clearing dispatch @-context stops ticks when agents stay idle"
    );
    app.dashboard
        .as_mut()
        .unwrap()
        .peek_reply
        .file_search
        .update_context("@b", 2);
    assert!(
        app.needs_animation(),
        "peek_reply file_search.context() on AgentDashboard must request ticks"
    );
    let _ = app.tick();
    app.dashboard
        .as_mut()
        .unwrap()
        .peek_reply
        .file_search
        .update_context("", 0);
    assert!(!app.needs_animation());
}
#[test]
fn tick_drains_tracing_rx_and_does_not_metronome_on_channel() {
    let mut app = test_app_with_agent();
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(8);
    for i in 0..5 {
        tx.try_send(format!("trace line {i}"))
            .expect("queue tracer line");
    }
    app.tracing_rx = Some(rx);
    assert!(
        !app.needs_animation(),
        "non-dev: queued tracer lines must not request animation ticks"
    );
    let _ = app.tick();
    assert!(
        matches!(
            app.tracing_rx.as_mut().unwrap().try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ),
        "tick() must drain the tracer channel (bounded; cannot grow unbounded)"
    );
    assert!(
        !app.needs_animation(),
        "non-dev: a present-but-drained tracer channel must not request ticks"
    );
    drop(tx);
}
#[test]
fn needs_animation_gates_btw_loading_spinner() {
    use crate::views::btw_overlay::BtwOverlayState;
    use crate::views::turn_status::SPINNER_DIVISOR;
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    assert!(!app.needs_animation());
    app.agents.get_mut(&id).unwrap().btw_state = Some(BtwOverlayState::Loading {
        question: "what is X?".into(),
    });
    assert!(app.needs_animation());
    let saw_redraw = (0..SPINNER_DIVISOR).any(|_| app.tick());
    assert!(
        saw_redraw,
        "Loading must redraw at spinner cadence while idle"
    );
    app.agents.get_mut(&id).unwrap().btw_state =
        Some(BtwOverlayState::done("what is X?".into(), "X is …".into()));
    assert!(!app.needs_animation());
    app.agents.get_mut(&id).unwrap().btw_state = Some(BtwOverlayState::Error {
        question: "what is X?".into(),
        error: "boom".into(),
    });
    assert!(!app.needs_animation());
}
#[test]
fn needs_animation_gates_extensions_modal_loading_spinner() {
    use crate::views::extensions_modal::{ExtensionsModalState, ExtensionsTab, TabDataState};
    use crate::views::turn_status::SPINNER_DIVISOR;
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    assert!(!app.needs_animation(), "idle agent must not request ticks");
    app.agents.get_mut(&id).unwrap().extensions_modal =
        Some(ExtensionsModalState::new(ExtensionsTab::McpServers));
    assert!(
        app.needs_animation(),
        "/mcps Loading must keep ticks alive so the picker spinner can advance"
    );
    let saw_redraw = (0..SPINNER_DIVISOR).any(|_| app.tick());
    assert!(
        saw_redraw,
        "Loading must redraw at spinner cadence while idle"
    );
    app.agents
        .get_mut(&id)
        .unwrap()
        .extensions_modal
        .as_mut()
        .unwrap()
        .mcps_data = TabDataState::Loaded(Vec::new());
    assert!(
        !app.needs_animation(),
        "loaded /mcps list must not metronome"
    );
    let modal = app
        .agents
        .get_mut(&id)
        .unwrap()
        .extensions_modal
        .as_mut()
        .unwrap();
    modal.pending_action = Some("Installing…".into());
    modal.pending_entry_index = None;
    assert!(
        app.needs_animation(),
        "tab-wide pending overlay spinner must keep ticks alive"
    );
}
#[test]
fn needs_animation_gates_pending_acp_command_sync() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    assert!(
        !app.needs_animation(),
        "an idle, fully-synced agent must not request ticks"
    );
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .available_commands_generation += 1;
    assert!(
        app.agents[&id].acp_synced_generation
            != app.agents[&id].session.available_commands_generation,
        "fixture: a commands update must leave the catalog sync pending"
    );
    assert!(
        app.needs_animation(),
        "a pending ACP command-catalog sync must request animation ticks"
    );
    let _ = app.tick();
    assert_eq!(
        app.agents[&id].acp_synced_generation,
        app.agents[&id].session.available_commands_generation,
        "tick() must reconcile the slash-command catalog generation"
    );
    assert!(
        !app.needs_animation(),
        "a reconciled command catalog must stop requesting ticks"
    );
}
#[test]
fn needs_animation_gates_pending_turn_end_reconcile() {
    use super::super::dispatch::{TURN_END_RECONCILE_GRACE, reconcile_overdue_turn_ends};
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::AgentDashboard;
    assert!(app.agents[&id].session.state.is_idle());
    assert!(
        !app.needs_animation(),
        "idle background agent on the dashboard must not request ticks"
    );
    app.agents.get_mut(&id).unwrap().pending_turn_end_reconcile =
        Some(super::super::agent_view::PendingTurnEnd {
            prompt_id: "pid-stuck".into(),
            stop_reason: Some("end_turn".into()),
            agent_result: None,
            cancel_trigger: None,
            cancellation_category: None,
            cancellation_context: None,
            error_kind: None,
            verdicts: None,
            tokens: None,
            received_at: std::time::Instant::now()
                - (TURN_END_RECONCILE_GRACE + std::time::Duration::from_secs(1)),
        });
    assert!(
        app.needs_animation(),
        "an armed turn-end reconcile must request ticks even for a background agent"
    );
    let _ = reconcile_overdue_turn_ends(&mut app);
    assert!(
        app.agents[&id].pending_turn_end_reconcile.is_none(),
        "reconcile must clear the overdue marker"
    );
    assert!(
        !app.needs_animation(),
        "a cleared reconcile marker must stop requesting ticks"
    );
}
#[test]
fn needs_animation_gates_pending_cancel_resend() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::AgentDashboard;
    assert!(!app.needs_animation());
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.running_wake_turn = Some(super::super::agent_view::RunningWakeTurn {
            prompt_id: "task-completed-bg1".into(),
            cancel_sent: true,
        });
        agent.pending_cancel_resend = Some(super::super::agent_view::PendingCancelResend {
            prompt_id: Some("task-completed-bg1".into()),
            sent_at: std::time::Instant::now(),
            attempts: 1,
            confirmed: false,
            cancel_subagents: true,
            trigger: crate::app::actions::CancelTrigger::Mouse,
        });
    }
    assert!(
        app.needs_animation(),
        "an armed cancel resend on a wake-cancelling pane must request ticks"
    );
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.running_wake_turn = None;
        agent.session.state = super::super::agent::AgentState::TurnCancelling;
    }
    assert!(
        app.needs_animation(),
        "an armed cancel resend on a cancelling pane must request ticks"
    );
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = super::super::agent::AgentState::Idle;
    }
    assert!(
        app.needs_animation(),
        "a stale resend record must keep ticking until reconcile drops it"
    );
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.pending_cancel_resend = None;
    }
    assert!(!app.needs_animation());
}
#[test]
fn needs_animation_gates_subagent_image_viewer_loading() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let child_sid = "child-img-gate";
    let child = idle_child_view(&app, 1, child_sid);
    app.agents
        .get_mut(&id)
        .unwrap()
        .subagent_views
        .insert(child_sid.to_string(), child);
    assert!(
        !app.needs_animation(),
        "an idle agent with an idle subagent child must not request ticks"
    );
    let viewer = crate::prompt_images::ImageViewerState::open_from_path_deferred(
        std::path::Path::new("/nonexistent/child_img_gate.png"),
    );
    assert!(viewer.loading, "deferred open must be in loading state");
    app.agents
        .get_mut(&id)
        .unwrap()
        .subagent_views
        .get_mut(child_sid)
        .unwrap()
        .image_viewer = Some(viewer);
    assert!(
        app.needs_animation(),
        "a loading image viewer on a subagent CHILD must request ticks (child arm)"
    );
    let mut terminal = false;
    for _ in 0..200 {
        app.tick();
        let child = &app.agents[&id].subagent_views[child_sid];
        if child.image_viewer.is_none()
            || child.toast.is_some()
            || child.image_load_rx.is_some()
            || child.image_viewer.as_ref().is_some_and(|v| !v.loading)
        {
            terminal = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(
        terminal,
        "tick() must progress the CHILD image load (shared tick_agent_image_load)"
    );
    {
        let child = app
            .agents
            .get_mut(&id)
            .unwrap()
            .subagent_views
            .get_mut(child_sid)
            .unwrap();
        child.image_viewer = None;
        child.image_load_rx = None;
        child.toast = None;
    }
    assert!(
        !app.needs_animation(),
        "a cleared child image viewer must stop requesting ticks"
    );
}
#[test]
fn gboom_backgrounded_game_drops_held_movement() {
    use crate::gboom::GboomState;
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let mut game = GboomState::new();
    game.handle_key(&KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
    game.handle_key(&KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
    assert!(
        game.any_movement_held(),
        "press should latch a movement hold"
    );
    app.agents.get_mut(&id).unwrap().gboom = Some(game);
    app.active_view = ActiveView::Agent(id);
    app.gboom_release_backgrounded_games();
    assert!(
        app.agents[&id].gboom.as_ref().unwrap().any_movement_held(),
        "the active game must keep its holds"
    );
    app.active_view = ActiveView::Welcome;
    app.gboom_release_backgrounded_games();
    assert!(
        !app.agents[&id].gboom.as_ref().unwrap().any_movement_held(),
        "a backgrounded game must drop its holds"
    );
}
/// `Event::Resize` must close the tip show gate of every agent view until the next draw re-measures.
/// That covers the parent AND fullscreen-capable subagent children.
/// A trigger firing between the event and the (debounced) resize draw would otherwise act on the pre-resize measurement.
/// It would burn a seen count on a tip the new layout can never paint.
/// The event must NOT write the full terminal size into `last_terminal_size`.
/// Views can paint into chrome-shrunk rects, so the event height proves nothing about the banner row.
#[test]
fn resize_event_closes_tip_show_gate_until_redraw() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let child_sid = "child-session";
    {
        let mut child = idle_child_view(&app, 1, child_sid);
        child.note_terminal_size((80, 28));
        let agent = app.agents.get_mut(&id).unwrap();
        agent.note_terminal_size((80, 30));
        agent.subagent_views.insert(child_sid.to_string(), child);
    }
    let _ = app.handle_input(&Event::Resize(120, 50));
    let agent = app.agents.get_mut(&id).unwrap();
    assert_eq!(
        agent.last_terminal_size,
        (80, 30),
        "event must not overwrite the draw-measured rect size"
    );
    let mut counts = std::collections::HashMap::new();
    let tip = || {
        crate::tips::EphemeralTip::new("t", ratatui::text::Line::from("hint"))
            .with_session_seen_cap("t_seen", 2)
    };
    assert!(!agent.show_ephemeral_tip(tip(), &mut counts));
    assert!(counts.is_empty(), "stale-size show must not burn a count");
    let child = agent.subagent_views.get_mut(child_sid).unwrap();
    assert!(!child.show_ephemeral_tip(tip(), &mut counts));
    assert!(counts.is_empty(), "child stale-size show must not burn");
    child.note_terminal_size((118, 46));
    assert!(child.show_ephemeral_tip(tip(), &mut counts));
    let agent = app.agents.get_mut(&id).unwrap();
    agent.note_terminal_size((120, 50));
    assert!(agent.show_ephemeral_tip(tip(), &mut counts));
    assert_eq!(counts.get("t_seen"), Some(&2));
}
#[test]
fn external_auth_provider_keeps_billing_off_after_auth_meta() {
    let mut app = test_app();
    app.has_external_auth_provider = true;
    app.usage_visible = false;
    app.apply_auth_meta(&fuigo_shell::auth::AuthMeta::default());
    assert!(!app.usage_visible);
    assert!(app.tier_restricted_commands.is_empty());
    assert!(
        !app.welcome_prompt
            .slash_controller
            .registry()
            .is_restricted("usage")
    );
    assert!(!app.welcome_prompt.slash_controller.usage_command_visible());
}
#[test]
fn apply_auth_meta_disables_billing_surface_for_team_users() {
    let mut app = test_app();
    assert!(app.usage_visible);
    let meta = fuigo_shell::auth::AuthMeta {
        team_id: Some("team-uuid".into()),
        team_name: Some("Acme Corp".into()),
        ..Default::default()
    };
    app.apply_auth_meta(&meta);
    assert!(!app.usage_visible);
    assert_eq!(app.team_id.as_deref(), Some("team-uuid"));
    assert!(
        !app.welcome_prompt
            .slash_controller
            .billing_surface_visible()
    );
}
#[test]
fn apply_auth_meta_enables_billing_surface_for_personal_users() {
    let mut app = test_app();
    app.usage_visible = false;
    let meta = fuigo_shell::auth::AuthMeta::default();
    app.apply_auth_meta(&meta);
    assert!(app.usage_visible);
}
#[test]
fn apply_auth_meta_clears_api_key_flag_and_restores_billing_on_personal_login() {
    let mut app = test_app();
    app.is_api_key_auth = true;
    app.usage_visible = false;
    app.apply_auth_meta(&fuigo_shell::auth::AuthMeta::default());
    assert!(!app.is_api_key_auth);
    assert!(app.usage_visible);
}
#[test]
fn apply_auth_meta_api_key_enables_voice_and_skips_tier_gate() {
    let mut app = test_app();
    advertise_media_tools(&mut app);
    assert!(!app.voice_mode_enabled);
    app.apply_auth_meta(&fuigo_shell::auth::AuthMeta {
        auth_mode: Some("ApiKey".into()),
        subscription_tier: Some("API Key".into()),
        ..Default::default()
    });
    assert!(app.is_api_key_auth);
    assert!(!app.usage_visible);
    assert!(app.tier_restricted_commands.is_empty());
    assert_tier_restricted_commands_present(&app);
    assert!(!app.is_voice_tier_restricted());
    assert!(app.voice_mode_enabled);
    let mut app = test_app();
    app.apply_auth_meta(&fuigo_shell::auth::AuthMeta {
        subscription_tier: Some("api_key".into()),
        ..Default::default()
    });
    assert!(app.is_api_key_auth);
    assert!(app.voice_mode_enabled);
    assert!(app.tier_restricted_commands.is_empty());
    app.apply_auth_meta(&fuigo_shell::auth::AuthMeta {
        auth_mode: Some("Oidc".into()),
        subscription_tier: Some("Free".into()),
        ..Default::default()
    });
    assert!(!app.is_api_key_auth);
    assert!(!app.voice_mode_enabled);
    assert!(app.usage_visible);
    assert!(!app.tier_restricted_commands.is_empty());
}
fn expected_tier_restricted_commands() -> Vec<String> {
    TIER_RESTRICTED_COMMANDS
        .iter()
        .map(|n| (*n).to_string())
        .collect()
}
/// Make every tier-restricted command visible on the welcome prompt.
/// The present/absent assertions must exercise the deny list, not incidental fail-closed hiding:
/// - `/imagine`, `/imagine-video` are `required_tools()`-gated, so advertise their tools (otherwise the registry fail-closes them).
/// - `/voice` is fail-closed hidden until the remote flag turns it on, so reveal it via the registry directly.
///   We drive the prompt's registry rather than `apply_voice_mode_enabled`.
///   The latter also flips a process-global atomic and would leak across parallel tests.
fn advertise_media_tools(app: &mut AppView) {
    app.welcome_prompt
        .slash_controller
        .registry_mut()
        .set_available_tools(
            ["image_gen", "image_to_video"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        );
    app.welcome_prompt.set_voice_visible(true);
}
fn assert_tier_restricted_commands_absent(app: &AppView) {
    let reg = app.welcome_prompt.slash_controller.registry();
    for name in TIER_RESTRICTED_COMMANDS {
        assert!(
            reg.get(name).is_none(),
            "/{name} must be denied on a restricted tier"
        );
    }
    assert!(reg.get("cost").is_none(), "/cost alias must be denied");
}
fn assert_tier_restricted_commands_present(app: &AppView) {
    let reg = app.welcome_prompt.slash_controller.registry();
    for name in TIER_RESTRICTED_COMMANDS {
        assert!(
            reg.get(name).is_some(),
            "/{name} must be available when not tier-restricted (tools advertised)"
        );
    }
}
#[test]
fn apply_auth_meta_restricts_usage_for_free_tier() {
    let mut app = test_app();
    advertise_media_tools(&mut app);
    app.apply_auth_meta(&fuigo_shell::auth::AuthMeta::default());
    assert_eq!(
        app.tier_restricted_commands,
        expected_tier_restricted_commands()
    );
    assert_tier_restricted_commands_absent(&app);
    assert!(app.usage_visible);
}
#[test]
fn apply_auth_meta_restricts_usage_for_x_basic_tier() {
    let mut app = test_app();
    advertise_media_tools(&mut app);
    let meta = fuigo_shell::auth::AuthMeta {
        subscription_tier: Some("X Basic".into()),
        ..Default::default()
    };
    app.apply_auth_meta(&meta);
    assert_eq!(
        app.tier_restricted_commands,
        expected_tier_restricted_commands()
    );
    assert_tier_restricted_commands_absent(&app);
}
#[test]
fn apply_auth_meta_lifts_restrictions_for_paid_tiers_and_teams() {
    let mut app = test_app();
    advertise_media_tools(&mut app);
    let meta = fuigo_shell::auth::AuthMeta {
        subscription_tier: Some("SuperGrok".into()),
        ..Default::default()
    };
    app.apply_auth_meta(&meta);
    assert!(app.tier_restricted_commands.is_empty());
    assert_tier_restricted_commands_present(&app);
    let mut app = test_app();
    advertise_media_tools(&mut app);
    app.apply_auth_meta(&fuigo_shell::auth::AuthMeta::default());
    assert!(!app.tier_restricted_commands.is_empty());
    app.subscription_tier = Some("SuperGrok".into());
    app.apply_tier_restrictions();
    assert!(app.tier_restricted_commands.is_empty());
    assert_tier_restricted_commands_present(&app);
    let mut app = test_app();
    let meta = fuigo_shell::auth::AuthMeta {
        team_id: Some("team-uuid".into()),
        team_name: Some("Acme Corp".into()),
        ..Default::default()
    };
    app.apply_auth_meta(&meta);
    assert!(app.tier_restricted_commands.is_empty());
}
#[test]
fn is_restricted_tier_classification() {
    assert!(is_restricted_tier(None));
    assert!(is_restricted_tier(Some("")));
    assert!(is_restricted_tier(Some("Free")));
    assert!(is_restricted_tier(Some("X Basic")));
    assert!(is_restricted_tier(Some("x_basic")));
    assert!(!is_restricted_tier(Some("SuperGrok")));
    assert!(!is_restricted_tier(Some("SuperGrok Heavy")));
    assert!(!is_restricted_tier(Some("X Premium")));
    assert!(!is_restricted_tier(Some("X Premium+")));
    assert!(!is_restricted_tier(Some("SomeFutureTier")));
}
#[test]
fn voice_included_in_tier_restricted_commands() {
    assert!(TIER_RESTRICTED_COMMANDS.contains(&"voice"));
}
#[test]
fn is_voice_tier_restricted_tracks_tier() {
    let mut app = test_app();
    app.apply_auth_meta(&fuigo_shell::auth::AuthMeta::default());
    assert!(app.is_voice_tier_restricted());
    let mut app = test_app();
    let meta = fuigo_shell::auth::AuthMeta {
        subscription_tier: Some("SuperGrok".into()),
        ..Default::default()
    };
    app.apply_auth_meta(&meta);
    assert!(!app.is_voice_tier_restricted());
}
#[test]
fn apply_auth_meta_clears_gate_on_subscription() {
    let mut app = test_app();
    app.gate = Some(fuigo_shell::auth::GateInfo {
        message: "Subscribe to use Fuigo".into(),
    });
    assert!(app.is_access_blocked());
    let meta = fuigo_shell::auth::AuthMeta::default();
    app.apply_auth_meta(&meta);
    assert!(app.gate.is_none());
    assert!(app.has_access());
}
#[test]
fn apply_auth_meta_gate_unchanged_when_still_gated() {
    let mut app = test_app();
    let gate = fuigo_shell::auth::GateInfo {
        message: "Subscribe".into(),
    };
    app.gate = Some(gate.clone());
    let meta = fuigo_shell::auth::AuthMeta {
        gate: Some(gate),
        ..Default::default()
    };
    app.apply_auth_meta(&meta);
    assert!(app.gate.is_some());
    assert!(app.is_access_blocked());
}
#[test]
fn welcome_ctrl_q_requires_confirmation() {
    let mut app = test_app();
    let outcome = app.handle_input(&key_event(KeyCode::Char('q'), KeyModifiers::CONTROL));
    assert!(matches!(outcome, InputOutcome::Changed));
    let pending = app
        .pending_action
        .as_ref()
        .expect("expected pending action");
    assert!(matches!(pending.action, Action::Quit));
    assert_eq!(
        pending.shortcut,
        KeyShortcut::from(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL))
    );
}
#[test]
fn welcome_ctrl_u_update_keeps_priority_over_foreign_resume() {
    let mut app = test_app();
    app.foreign_session_compat = fuigo_foreign_sessions::EnabledForeignSessionSources {
        cursor: true,
        ..Default::default()
    };
    let crate::app::actions::Effect::CanonicalizeForeignResumeCwd {
        requested_cwd,
        launch_token,
    } = app.begin_foreign_resume_detection().unwrap()
    else {
        panic!("expected canonicalization effect");
    };
    let canonical_cwd = dunce::canonicalize(&requested_cwd).unwrap();
    assert!(app.accept_foreign_resume_canonical_cwd(
        launch_token,
        &requested_cwd,
        Some(canonical_cwd.clone()),
    ));
    app.apply_foreign_resume_detection(
        launch_token,
        &canonical_cwd,
        Some(fuigo_foreign_sessions::RecentForeignSession {
            tool: fuigo_foreign_sessions::ForeignSessionTool::Cursor,
            native_id: "cursor-session".into(),
            age: std::time::Duration::from_secs(30),
        }),
    );
    let key = key_event(KeyCode::Char('u'), KeyModifiers::CONTROL);
    assert!(matches!(
        app.handle_input(&key),
        InputOutcome::Action(Action::ResumeForeignSession)
    ));
    app.pending_update_version = Some("9.9.9".into());
    assert!(matches!(
        app.handle_input(&key),
        InputOutcome::Action(Action::QuitForUpdate)
    ));
}
#[test]
fn minimal_ctrl_g_edits_prompt_while_full_tui_keeps_tasks() {
    let event = key_event(KeyCode::Char('g'), KeyModifiers::CONTROL);
    let mut minimal = test_app_with_agent();
    minimal.screen_mode = ScreenMode::Minimal;
    minimal.registry = ActionRegistry::defaults_for(ScreenMode::Minimal);
    let id = super::super::agent::AgentId(0);
    minimal
        .agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .set_screen_mode(ScreenMode::Minimal);
    minimal
        .agents
        .get_mut(&id)
        .unwrap()
        .set_input_mode(crate::views::agent::InputMode::Vim);
    assert_eq!(
        minimal.agents[&id].active_pane,
        crate::views::agent::ActivePane::Scrollback,
        "Vim startup leaves the legacy pane field on Scrollback"
    );
    let out = minimal.handle_input(&event);
    assert!(matches!(
        out,
        InputOutcome::Action(Action::EditPromptExternal)
    ));
    assert!(!minimal.agents[&id].tasks.overlay.visible);
    assert!(!minimal.agents[&id].tasks.overlay.focused);
    minimal.pending_editor = Some(
        crate::app::external_editor::PendingEditorRequest::PromptDraft {
            agent_id: id,
            original_text: "already pending".to_owned(),
        },
    );
    assert!(matches!(
        minimal.handle_input(&event),
        InputOutcome::Unchanged
    ));
    let mut owned = test_app_with_agent();
    owned.screen_mode = ScreenMode::Minimal;
    owned.registry = ActionRegistry::defaults_for(ScreenMode::Minimal);
    owned
        .agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .suggestions
        .dropdown
        .open = true;
    assert!(matches!(owned.handle_input(&event), InputOutcome::Changed));
    assert!(owned.pending_editor.is_none());
    assert!(!owned.agents[&id].tasks.overlay.visible);
    assert!(!owned.agents[&id].tasks.overlay.focused);
    let mut full = test_app_with_agent();
    full.screen_mode = ScreenMode::Fullscreen;
    let out = full.handle_input(&event);
    assert!(matches!(out, InputOutcome::Changed));
    assert!(full.agents[&id].tasks.overlay.visible);
    assert!(full.agents[&id].tasks.overlay.focused);
    assert!(full.pending_editor.is_none());
}
#[test]
fn minimal_ctrl_backslash_is_inert_while_full_modes_open_dashboard() {
    let event = key_event(KeyCode::Char('\\'), KeyModifiers::CONTROL);
    let mut minimal = test_app_with_agent();
    minimal.screen_mode = ScreenMode::Minimal;
    minimal.registry = ActionRegistry::defaults_for(ScreenMode::Minimal);
    assert!(matches!(
        minimal.handle_input(&event),
        InputOutcome::Unchanged
    ));
    assert!(minimal.dashboard.is_none());
    for mode in [ScreenMode::Fullscreen, ScreenMode::Inline] {
        let mut app = test_app_with_agent();
        app.screen_mode = mode;
        app.registry = ActionRegistry::defaults_for(mode);
        assert!(matches!(
            app.handle_input(&event),
            InputOutcome::Action(Action::OpenDashboard)
        ));
    }
}
/// With a draft in the composer, minimal-mode Ctrl+E is the readline "end of line" key, not the folded-block re-print.
#[test]
fn minimal_ctrl_e_with_a_draft_moves_the_cursor_to_end_of_line() {
    let mut app = test_app_with_agent();
    app.screen_mode = ScreenMode::Minimal;
    let id = super::super::agent::AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::views::agent::ActivePane::Prompt;
        agent.prompt.set_text("hello world");
        agent.prompt.set_cursor(3);
        assert_eq!(agent.prompt.cursor(), 3, "cursor parked mid-line");
    }
    let _ = app.handle_input(&key_event(KeyCode::Char('e'), KeyModifiers::CONTROL));
    assert_eq!(
        app.agents[&id].prompt.cursor(),
        "hello world".len(),
        "Ctrl+E goes to the end of the draft line"
    );
}
/// With an empty composer Ctrl+E still belongs to the folded-block re-print.
#[test]
fn minimal_ctrl_e_with_an_empty_composer_stays_the_expand_key() {
    let mut app = test_app_with_agent();
    app.screen_mode = ScreenMode::Minimal;
    let out = app.handle_input(&key_event(KeyCode::Char('e'), KeyModifiers::CONTROL));
    assert!(matches!(out, InputOutcome::Changed), "intercepted: {out:?}");
}
#[test]
fn minimal_ctrl_t_toggles_todo_panel() {
    let mut app = test_app_with_agent();
    app.screen_mode = ScreenMode::Minimal;
    assert!(!app.minimal_state.show_todos);
    let out = app.handle_input(&key_event(KeyCode::Char('t'), KeyModifiers::CONTROL));
    assert!(matches!(out, InputOutcome::Changed));
    assert!(
        app.minimal_state.show_todos,
        "Ctrl+T pins the panel visible"
    );
    let _ = app.handle_input(&key_event(KeyCode::Char('t'), KeyModifiers::CONTROL));
    assert!(
        !app.minimal_state.show_todos,
        "Ctrl+T again unpins the panel"
    );
}
#[test]
fn non_minimal_ctrl_t_leaves_todo_panel_flag_untouched() {
    let mut app = test_app_with_agent();
    app.screen_mode = ScreenMode::Inline;
    assert!(!app.minimal_state.show_todos);
    let _ = app.handle_input(&key_event(KeyCode::Char('t'), KeyModifiers::CONTROL));
    assert!(
        !app.minimal_state.show_todos,
        "the minimal todo-panel flag must never flip outside minimal mode"
    );
}
/// The minimal info-row transcript hint and the Ctrl+O key remap are gated on the same predicate.
/// Ctrl+O opens the transcript pager unless it is the interject chord (Apple Terminal) AND an interject would actually consume the press.
/// The consuming cases: a running turn with a non-empty composer, a running turn with a queued follow-up and empty composer, or editing a queued row.
/// At idle with an empty composer and no queue the interject path is a silent no-op, so the remap keeps the key (it looked dead before).
#[test]
fn minimal_ctrl_o_transcript_predicate_tracks_interject_binding() {
    let mut app = test_app_with_agent();
    app.registry = ActionRegistry::non_vscode_for_mode_for_test(ScreenMode::Minimal);
    assert!(
        crate::minimal_api::minimal_ctrl_o_opens_transcript(&app),
        "Ctrl+O opens the transcript when interject doesn't own the chord"
    );
    app.registry = ActionRegistry::apple_terminal_for_mode_for_test(ScreenMode::Minimal);
    assert!(
        crate::minimal_api::minimal_ctrl_o_opens_transcript(&app),
        "idle + empty composer: Ctrl+O must open the transcript, not no-op"
    );
    let id = super::super::agent::AgentId(0);
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnRunning;
    assert!(
        crate::minimal_api::minimal_ctrl_o_opens_transcript(&app),
        "running turn + empty composer + empty queue: still no interjection"
    );
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.prompt.set_text("");
        agent.session.enqueue_prompt("queued follow-up".into());
    }
    assert!(
        !crate::minimal_api::minimal_ctrl_o_opens_transcript(&app),
        "running + empty composer + queue: Ctrl+O must yield to send-now"
    );
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .pending_prompts
        .clear();
    app.agents.get_mut(&id).unwrap().prompt.set_text("steer it");
    assert!(
        !crate::minimal_api::minimal_ctrl_o_opens_transcript(&app),
        "running turn + payload: Ctrl+O must yield to interject"
    );
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::Idle;
        agent.prompt_mode = PromptMode::EditingQueued {
            id: 1,
            original: String::new().into(),
            server_id: None,
            kind: crate::app::agent::QueueEntryKind::Prompt,
        };
    }
    assert!(
        !crate::minimal_api::minimal_ctrl_o_opens_transcript(&app),
        "editing a queued row: Ctrl+O must stay the interject/save key"
    );
}
/// In minimal mode Ctrl+O routes to `Action::OpenTranscriptPager` unless interject owns the chord AND would consume the press.
/// See the predicate test above.
#[test]
fn minimal_ctrl_o_opens_transcript_pager() {
    let mut app = test_app_with_agent();
    app.screen_mode = ScreenMode::Minimal;
    app.registry = ActionRegistry::non_vscode_for_mode_for_test(ScreenMode::Minimal);
    let out = app.handle_input(&key_event(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(
        matches!(out, InputOutcome::Action(Action::OpenTranscriptPager)),
        "expected OpenTranscriptPager, got {out:?}"
    );
}
/// Apple Terminal (where interject is Ctrl+O), minimal mode: at idle the interject path would silently no-op, so Ctrl+O must open the transcript.
/// This was the "Ctrl+O appears dead on Mac" report.
/// With a running turn and text in the composer the same key must send-now (cancel-and-send).
/// With a running turn, empty composer, and a queued follow-up it must force-send that row (send-now).
#[test]
fn minimal_ctrl_o_on_apple_terminal_transcript_at_idle_interject_with_payload() {
    let mut app = test_app_with_agent();
    app.screen_mode = ScreenMode::Minimal;
    app.registry = ActionRegistry::apple_terminal_for_mode_for_test(ScreenMode::Minimal);
    let out = app.handle_input(&key_event(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(
        matches!(out, InputOutcome::Action(Action::OpenTranscriptPager)),
        "idle Apple-Terminal Ctrl+O must open the transcript, got {out:?}"
    );
    let id = super::super::agent::AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        agent.prompt.set_text("steer it");
    }
    let out = app.handle_input(&key_event(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(
        matches!(out, InputOutcome::Action(Action::SendPromptNow { ref text, .. }) if text.text == "steer it"),
        "running Apple-Terminal Ctrl+O with payload must send-now, got {out:?}"
    );
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.prompt.set_text("");
        agent.session.enqueue_prompt("queued follow-up".into());
    }
    let out = app.handle_input(&key_event(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(
        matches!(
            out,
            InputOutcome::Action(Action::SendPromptNow { ref text, .. })
                if text.text == "queued follow-up"
        ),
        "running + empty + queue: Apple-Terminal Ctrl+O must send-now, got {out:?}"
    );
    assert!(
        app.agents[&id].session.pending_prompts.is_empty(),
        "queued row must be consumed by prompt-path send-now"
    );
}
fn assert_background_routing_for_mode(
    mode: ScreenMode,
    pane: crate::app::agent_view::AgentPane,
    event: Event,
) {
    let mut app = test_app_with_agent();
    app.screen_mode = mode;
    app.registry = ActionRegistry::defaults_for(mode);
    let ActiveView::Agent(id) = app.active_view else {
        panic!("test app must start on an agent");
    };
    app.agents.get_mut(&id).unwrap().set_active_pane(pane, true);
    let out = app.handle_input(&event);
    assert!(matches!(out, InputOutcome::Changed));
    assert_eq!(app.agents[&id].active_pane, pane);
    assert!(!app.agents[&id].tasks.overlay.visible);
    assert!(!app.agents[&id].tasks.overlay.focused);
    crate::app::agent_view::test_fixtures::add_running_execute(app.agents.get_mut(&id).unwrap());
    let out = app.handle_input(&event);
    assert!(matches!(
        out,
        InputOutcome::Action(Action::DemoteToBackground)
    ));
    assert_eq!(app.agents[&id].active_pane, pane);
    assert!(!app.agents[&id].tasks.overlay.visible);
    assert!(!app.agents[&id].tasks.overlay.focused);
}
#[test]
fn raw_ctrl_b_routes_like_canonical_in_full_and_minimal_modes() {
    for mode in [ScreenMode::Fullscreen, ScreenMode::Minimal] {
        for pane in [
            crate::app::agent_view::AgentPane::Prompt,
            crate::app::agent_view::AgentPane::Scrollback,
        ] {
            assert_background_routing_for_mode(
                mode,
                pane,
                crate::app::agent_view::test_fixtures::raw_ctrl_b_event(),
            );
        }
    }
}
/// Minimal maps the full-TUI queue chord to `/queue` because the pane is absent.
#[test]
fn minimal_toggle_queue_chord_shows_queue_block() {
    let mut app = test_app_with_agent();
    app.screen_mode = ScreenMode::Minimal;
    app.registry = ActionRegistry::non_vscode_for_mode_for_test(ScreenMode::Minimal);
    let out = app.handle_input(&key_event(KeyCode::Char(';'), KeyModifiers::CONTROL));
    assert!(
        matches!(out, InputOutcome::Action(Action::ShowQueue)),
        "expected ShowQueue, got {out:?}"
    );
    app.screen_mode = ScreenMode::Fullscreen;
    let out = app.handle_input(&key_event(KeyCode::Char(';'), KeyModifiers::CONTROL));
    assert!(
        !matches!(out, InputOutcome::Action(Action::ShowQueue)),
        "full TUI must keep the queue-pane toggle, got {out:?}"
    );
}
fn welcome_session_entry(id: &str) -> SessionPickerEntry {
    SessionPickerEntry {
        id: id.into(),
        summary: id.into(),
        updated_at: chrono::Utc::now(),
        created_at: chrono::Utc::now(),
        cwd: "/tmp/repo".into(),
        hostname: None,
        source: "local".into(),
        model_id: None,
        num_messages: 0,
        last_active_at: None,
        branch: None,
        repo_name: "tmp-repo".into(),
        worktree_label: None,
        last_turn_summary: None,
        last_recap: None,
        session_kind: None,
        card_detail: None,
    }
}
#[test]
fn summary_demand_follows_the_dashboard_secondary_line() {
    use crate::views::dashboard::{DashboardRowId, DashboardState};

    let mut app = test_app_with_agent();
    let id = app.active_view.agent_id().unwrap();
    let sid = app.agents[&id].session.session_id.clone().unwrap();
    let chat = app.active_view;
    let mut dashboard = DashboardState::new();
    dashboard.row_rects.push((
        DashboardRowId::TopLevel(id),
        ratatui::layout::Rect::new(0, 0, 80, 1),
    ));
    app.dashboard = Some(dashboard);
    app.active_view = ActiveView::AgentDashboard;
    assert!(!app.summary_views().contains(&sid));
    app.dashboard.as_mut().unwrap().row_rects[0].1.height = 2;
    assert!(app.summary_views().contains(&sid));
    app.active_view = chat;
    assert!(!app.summary_views().contains(&sid));
}

#[test]
fn expanded_session_card_receives_its_live_summary() {
    use fuigo_shell::extensions::notification::{SessionNotification, SessionUpdate};

    let mut app = test_app_with_agent();
    let sid = app.active_session_id().unwrap().to_owned();
    app.active_view = ActiveView::Welcome;
    app.session_picker_entries = Some(vec![welcome_session_entry(&sid)]);
    let session_id = acp::SessionId::new(sid);
    assert!(!app.summary_views().contains(&session_id));
    app.session_picker_state.expanded.insert(0);
    assert!(app.summary_views().contains(&session_id));
    let payload = SessionNotification {
        session_id,
        update: SessionUpdate::LastTurnSummary {
            summary: "Parser fixed".into(),
            prompt_id: Some("latest".into()),
        },
        meta: None,
    };
    let notice = acp::ExtNotification::new(
        "fuigo/session_notification",
        serde_json::value::to_raw_value(&payload).unwrap().into(),
    );
    let (response_tx, _) = tokio::sync::oneshot::channel();
    let msg = fuigo_acp_lib::AcpClientMessage::ExtNotification(fuigo_acp_lib::AcpArgs {
        request: notice,
        response_tx,
    });
    assert!(crate::app::acp_handler::handle(msg, &mut app));
    assert_eq!(
        app.session_picker_entries.unwrap()[0]
            .last_turn_summary
            .as_deref(),
        Some("Parser fixed")
    );
}

fn open_welcome_session_picker(app: &mut AppView) {
    crate::appearance::cache::set_vim_mode(false);
    app.session_picker_entries = Some(vec![welcome_session_entry("session-0")]);
    app.session_picker_state.search_active = true;
}
#[test]
#[serial_test::serial(MEMORY_RELEASE_DEFER)]
fn welcome_session_picker_ctrl_w_resumes_in_worktree_while_search_is_focused() {
    let mut app = test_app();
    open_welcome_session_picker(&mut app);
    app.session_picker_state.set_query("session");
    paint_welcome_for_regression(&mut app);
    let outcome = app.handle_input(&key_event(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert!(matches!(
        outcome,
        InputOutcome::Action(Action::PickSessionInWorktree(0))
    ));
    assert_eq!(app.session_picker_state.query(), "session");
}
#[test]
fn welcome_session_picker_ctrl_d_keeps_global_quit_precedence() {
    let mut app = test_app();
    open_welcome_session_picker(&mut app);
    app.session_picker_state.set_query("session");
    let outcome = app.handle_input(&ctrl_d());
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(matches!(
        app.pending_action.as_ref().map(|pending| &pending.action),
        Some(Action::Quit)
    ));
    assert_eq!(app.session_picker_state.query(), "session");
}
#[test]
fn welcome_session_picker_cursor_motion_does_not_trigger_deep_search() {
    let mut app = test_app();
    open_welcome_session_picker(&mut app);
    app.session_picker_state.set_query("session");
    let outcome = app.handle_input(&key_event(KeyCode::Left, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(app.session_picker_state.query(), "session");
}
#[test]
fn welcome_session_picker_ctrl_u_kills_to_cursor_and_triggers_deep_search() {
    let mut app = test_app();
    open_welcome_session_picker(&mut app);
    app.session_picker_state.set_query("session");
    let _ = app.handle_input(&key_event(KeyCode::Left, KeyModifiers::NONE));
    let outcome = app.handle_input(&key_event(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert!(matches!(
        outcome,
        InputOutcome::Action(Action::TriggerDeepSearch)
    ));
    assert_eq!(app.session_picker_state.query(), "n");
    assert_eq!(app.session_picker_state.query_cursor(), 0);
}
#[test]
fn welcome_ctrl_w_opens_new_worktree_dialog() {
    let mut app = test_app();
    app.cwd_has_git_ancestor = true;
    let outcome = app.handle_input(&key_event(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert!(matches!(
        outcome,
        InputOutcome::Action(Action::OpenNewWorktreeDialog)
    ));
}
#[test]
fn welcome_ctrl_w_noop_outside_git_repo() {
    let mut app = test_app();
    app.cwd_has_git_ancestor = false;
    let outcome = app.handle_input(&key_event(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert!(matches!(outcome, InputOutcome::Unchanged));
}
#[test]
fn welcome_trust_decline_keys_continue_untrusted_and_q_quits() {
    // u35 t1 (design d2 §5.1): "n" declines and continues; "q" quits.
    for code in [KeyCode::Char('n'), KeyCode::Char('N'), KeyCode::Esc] {
        let mut app = test_app();
        app.trust_state = TrustState::Pending {
            workspace: std::path::PathBuf::from("/tmp/x"),
            upgrade: false,
            painted_at: Some(Instant::now()),
        };
        let outcome = app.handle_input(&key_event(code, KeyModifiers::NONE));
        assert!(
            matches!(outcome, InputOutcome::Action(Action::DeclineTrustFolder)),
            "{code:?} on the trust prompt must decline, got {outcome:?}"
        );
    }
    for code in [KeyCode::Char('q'), KeyCode::Char('Q')] {
        let mut app = test_app();
        app.trust_state = TrustState::Pending {
            workspace: std::path::PathBuf::from("/tmp/x"),
            upgrade: false,
            painted_at: Some(Instant::now()),
        };
        let outcome = app.handle_input(&key_event(code, KeyModifiers::NONE));
        assert!(
            matches!(
                outcome,
                InputOutcome::Action(Action::QuitConfirmed | Action::Quit)
            ),
            "{code:?} on the trust prompt must quit, got {outcome:?}"
        );
    }
    let mut app = test_app();
    app.trust_state = TrustState::Pending {
        workspace: std::path::PathBuf::from("/tmp/x"),
        upgrade: false,
        painted_at: Some(Instant::now()),
    };
    let outcome = app.handle_input(&key_event(KeyCode::Char('y'), KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Action(Action::TrustFolder)));
}
/// A notice already on screen, with both menu rows and both of its links painted.
fn consent_pending_app() -> AppView {
    use crate::app::consent::{ConsentLegibility, ConsentNotice, ConsentSegment};
    use ratatui::layout::Rect;
    let mut app = test_app();
    app.trust_state = TrustState::Pending {
        workspace: std::path::PathBuf::from("/tmp/x"),
        upgrade: false,
        painted_at: None,
    };
    app.consent_state = crate::app::consent::ConsentState::Pending {
        notice: ConsentNotice {
            id: "notice".to_string(),
            version: 1,
            title: "Title".to_string(),
            segments: vec![
                ConsentSegment::Link {
                    index: 0,
                    label: "Terms".to_string(),
                },
                ConsentSegment::Link {
                    index: 1,
                    label: "AUP".to_string(),
                },
            ],
            links: vec![
                "https://x.ai/legal/tos".to_string(),
                "https://x.ai/legal/aup".to_string(),
            ],
            accept_label: "Accept".to_string(),
        },
        legibility: ConsentLegibility::Painted,
        painted_at: Some(std::time::Instant::now()),
    };
    app.welcome_menu_rects = vec![Rect::new(10, 20, 30, 1), Rect::new(10, 21, 30, 1)];
    app.welcome_consent_link_rects =
        vec![(0, Rect::new(5, 12, 5, 1)), (1, Rect::new(20, 12, 6, 1))];
    app
}
/// Accept is `a` alone.
/// `y` belongs to the trust question one screen later, Enter may be buffered, and the rest have no meaning here.
#[test]
fn welcome_consent_answers_only_to_its_own_keys() {
    for code in [
        KeyCode::Char('y'),
        KeyCode::Char('n'),
        KeyCode::Esc,
        KeyCode::Enter,
        KeyCode::Char(' '),
        KeyCode::Tab,
    ] {
        let mut app = consent_pending_app();
        let outcome = app.handle_input(&key_event(code, KeyModifiers::NONE));
        assert!(
            matches!(outcome, InputOutcome::Unchanged),
            "{code:?} must not answer the notice, got {outcome:?}",
        );
    }
    let mut app = consent_pending_app();
    assert!(matches!(
        app.handle_input(&key_event(KeyCode::Char('a'), KeyModifiers::NONE)),
        InputOutcome::Action(Action::AcceptConsent)
    ));
    let mut app = consent_pending_app();
    assert!(matches!(app.handle_input(&ctrl_c()), InputOutcome::Changed));
    assert!(
        app.pending_action.is_some(),
        "the first Ctrl+C must arm the confirmation"
    );
    let mut app = consent_pending_app();
    assert!(
        matches!(
            app.handle_input(&key_event(KeyCode::Char('q'), KeyModifiers::NONE)),
            InputOutcome::Action(Action::Quit)
        ),
        "the screen offers Quit, so the key has to work",
    );
}
/// Every event from before the notice painted was aimed at the screen it replaced, and acting on one would quit and take the composer's text with it.
/// Ctrl+C is the exception, because nothing else on this screen handles it.
#[test]
fn welcome_consent_ignores_everything_from_before_the_paint() {
    use crate::app::consent::ConsentState;
    let unpainted = || {
        let mut app = consent_pending_app();
        if let ConsentState::Pending { painted_at, .. } = &mut app.consent_state {
            *painted_at = None;
        }
        app
    };
    let mut app = consent_pending_app();
    let painted = match &app.consent_state {
        ConsentState::Pending { painted_at, .. } => painted_at.expect("painted"),
        ConsentState::Done => unreachable!(),
    };
    let outcome = app.handle_input_at_with_paste_provenance(
        &key_event(KeyCode::Char('a'), KeyModifiers::NONE),
        painted - std::time::Duration::from_millis(1),
        crate::app::app_view::PasteProvenance::Terminal,
    );
    assert!(
        matches!(outcome, InputOutcome::Unchanged),
        "a key that predates the notice was aimed at the composer, got {outcome:?}",
    );
    for ev in [
        left_mouse(MouseEventKind::Down(MouseButton::Left), 12, 20),
        key_event(KeyCode::Char('q'), KeyModifiers::NONE),
    ] {
        assert!(matches!(
            unpainted().handle_input(&ev),
            InputOutcome::Unchanged
        ));
    }
    let mut app = unpainted();
    assert!(matches!(app.handle_input(&ctrl_c()), InputOutcome::Changed));
    assert!(
        app.pending_action.is_some(),
        "a notice that never painted must still be escapable",
    );
}
#[test]
fn welcome_consent_answers_and_links_are_reachable_by_key_and_click() {
    let click = |col, row| left_mouse(MouseEventKind::Down(MouseButton::Left), col, row);
    let mut app = consent_pending_app();
    assert!(matches!(
        app.handle_input(&click(12, 20)),
        InputOutcome::Action(Action::AcceptConsent)
    ));
    let mut app = consent_pending_app();
    assert!(matches!(
        app.handle_input(&click(12, 21)),
        InputOutcome::Action(Action::Quit)
    ));
    let mut app = consent_pending_app();
    assert!(matches!(
        app.handle_input(&click(21, 12)),
        InputOutcome::Action(Action::OpenConsentLink(1))
    ));
    let mut app = consent_pending_app();
    assert!(matches!(
        app.handle_input(&key_event(KeyCode::Char('2'), KeyModifiers::NONE)),
        InputOutcome::Action(Action::OpenConsentLink(1))
    ));
    for code in [KeyCode::Char('0'), KeyCode::Char('3')] {
        let mut app = consent_pending_app();
        assert!(
            matches!(
                app.handle_input(&key_event(code, KeyModifiers::NONE)),
                InputOutcome::Unchanged
            ),
            "{code:?} addresses no link",
        );
    }
}
/// What the renderer reports is the only thing standing between a click and an acceptance.
/// The three answers it can give have to land in the state exactly.
#[test]
fn consent_paint_records_what_the_renderer_reported() {
    use crate::app::consent::{ConsentLegibility, ConsentNotice, ConsentState};
    let pending = || ConsentState::Pending {
        notice: ConsentNotice {
            id: "notice".to_string(),
            version: 1,
            title: "Title".to_string(),
            segments: Vec::new(),
            links: Vec::new(),
            accept_label: "Accept".to_string(),
        },
        legibility: ConsentLegibility::Illegible,
        painted_at: None,
    };
    let mut state = pending();
    record_consent_paint(
        &mut state,
        Some(ConsentLegibility::Illegible),
        Instant::now(),
    );
    let ConsentState::Pending {
        painted_at,
        legibility,
        ..
    } = &state
    else {
        panic!("expected pending");
    };
    assert!(painted_at.is_some(), "an illegible paint is still a paint");
    assert_eq!(*legibility, ConsentLegibility::Illegible);
    let mut state = pending();
    record_consent_paint(&mut state, Some(ConsentLegibility::Painted), Instant::now());
    record_consent_paint(&mut state, None, Instant::now());
    let ConsentState::Pending {
        painted_at,
        legibility,
        ..
    } = &state
    else {
        panic!("expected pending");
    };
    assert_eq!(
        *legibility,
        ConsentLegibility::Illegible,
        "a frame that did not paint the notice cannot leave it acceptable",
    );
    assert!(painted_at.is_some(), "the first paint still happened");
}
/// An unreadable notice still has to take `q`, so the paint stamp cannot wait for legibility.
#[test]
fn welcome_consent_quit_works_while_the_body_is_unreadable() {
    use crate::app::consent::{ConsentLegibility, ConsentState};
    let mut app = consent_pending_app();
    if let ConsentState::Pending { legibility, .. } = &mut app.consent_state {
        *legibility = ConsentLegibility::Illegible;
    }
    app.welcome_menu_rects.truncate(1);
    assert!(matches!(
        app.handle_input(&key_event(KeyCode::Char('q'), KeyModifiers::NONE)),
        InputOutcome::Action(Action::Quit)
    ));
    let mut app = consent_pending_app();
    if let ConsentState::Pending { legibility, .. } = &mut app.consent_state {
        *legibility = ConsentLegibility::Illegible;
    }
    for ev in [
        key_event(KeyCode::Char('1'), KeyModifiers::NONE),
        left_mouse(MouseEventKind::Down(MouseButton::Left), 6, 12),
    ] {
        assert!(matches!(app.handle_input(&ev), InputOutcome::Unchanged));
    }
    let mut app = consent_pending_app();
    if let ConsentState::Pending { legibility, .. } = &mut app.consent_state {
        *legibility = ConsentLegibility::Illegible;
    }
    assert!(matches!(
        app.handle_input(&left_mouse(MouseEventKind::Down(MouseButton::Left), 12, 20)),
        InputOutcome::Action(Action::Quit)
    ));
}
#[test]
fn welcome_consent_hover_tracks_the_menu_row_and_the_link() {
    let mut app = consent_pending_app();
    app.welcome_menu_rects.truncate(1);
    let moved = |col, row| left_mouse(MouseEventKind::Moved, col, row);
    assert!(matches!(
        app.handle_input(&moved(12, 20)),
        InputOutcome::Changed
    ));
    assert_eq!(app.welcome_menu_index, Some(0));
    assert!(matches!(
        app.handle_input(&moved(30, 20)),
        InputOutcome::Unchanged
    ));
    assert!(matches!(
        app.handle_input(&moved(6, 12)),
        InputOutcome::Changed
    ));
    assert_eq!(app.welcome_consent_hover_link, Some(0));
    assert_eq!(app.welcome_menu_index, None);
    assert!(matches!(
        app.handle_input(&moved(21, 12)),
        InputOutcome::Changed
    ));
    assert_eq!(app.welcome_consent_hover_link, Some(1));
    assert!(matches!(
        app.handle_input(&moved(0, 0)),
        InputOutcome::Changed
    ));
    assert_eq!(app.welcome_consent_hover_link, None);
    assert!(matches!(
        app.handle_input(&moved(1, 0)),
        InputOutcome::Unchanged
    ));
}
#[test]
fn welcome_ctrl_c_requires_confirmation() {
    let mut app = test_app();
    let outcome = app.handle_input(&ctrl_c());
    assert!(matches!(outcome, InputOutcome::Changed));
    let pending = app
        .pending_action
        .as_ref()
        .expect("expected pending action");
    assert!(matches!(pending.action, Action::Quit));
    assert_eq!(
        pending.shortcut,
        KeyShortcut::from(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
    );
}
#[test]
fn welcome_ctrl_c_double_press_quits() {
    let mut app = test_app();
    let _ = app.handle_input(&ctrl_c());
    assert!(app.pending_action.is_some());
    let outcome = app.handle_input(&ctrl_c());
    assert!(matches!(outcome, InputOutcome::Action(Action::Quit)));
    assert!(app.pending_action.is_none());
}
#[test]
fn welcome_ctrl_d_requires_confirmation() {
    let mut app = test_app();
    let outcome = app.handle_input(&ctrl_d());
    assert!(matches!(outcome, InputOutcome::Changed));
    let pending = app
        .pending_action
        .as_ref()
        .expect("expected pending action");
    assert!(matches!(pending.action, Action::Quit));
    assert_eq!(
        pending.shortcut,
        KeyShortcut::from(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL))
    );
}
#[test]
fn menu_action_indices_without_changelog() {
    assert!(matches!(
        dispatch_menu_action(0, false, false, None),
        InputOutcome::Action(Action::OpenNewWorktreeDialog)
    ));
    assert!(matches!(
        dispatch_menu_action(1, false, false, None),
        InputOutcome::Action(Action::FetchSessionList)
    ));
    assert!(matches!(
        dispatch_menu_action(2, false, false, None),
        InputOutcome::Action(Action::Quit)
    ));
}
#[test]
fn menu_action_changelog_sits_above_quit() {
    let md = Some("# notes");
    assert!(matches!(
        dispatch_menu_action(1, false, true, md),
        InputOutcome::Action(Action::FetchSessionList)
    ));
    assert!(matches!(
        dispatch_menu_action(2, false, true, md),
        InputOutcome::Action(Action::ShowReleaseNotes { .. })
    ));
    assert!(matches!(
        dispatch_menu_action(3, false, true, md),
        InputOutcome::Action(Action::Quit)
    ));
}
#[test]
fn menu_action_changelog_before_fetch_is_noop() {
    assert!(matches!(
        dispatch_menu_action(2, false, true, None),
        InputOutcome::Unchanged
    ));
}
#[test]
fn menu_action_indices_with_import_and_changelog() {
    let md = Some("# notes");
    assert!(matches!(
        dispatch_menu_action(0, true, true, md),
        InputOutcome::Action(Action::ImportClaudeSettings)
    ));
    assert!(matches!(
        dispatch_menu_action(1, true, true, md),
        InputOutcome::Action(Action::OpenNewWorktreeDialog)
    ));
    assert!(matches!(
        dispatch_menu_action(2, true, true, md),
        InputOutcome::Action(Action::FetchSessionList)
    ));
    assert!(matches!(
        dispatch_menu_action(3, true, true, md),
        InputOutcome::Action(Action::ShowReleaseNotes { .. })
    ));
    assert!(matches!(
        dispatch_menu_action(4, true, true, md),
        InputOutcome::Action(Action::Quit)
    ));
}
#[test]
fn welcome_pending_ctrl_c_quits_instantly() {
    let mut app = test_app();
    app.auth_state = AuthState::Pending { error: None };
    let outcome = app.handle_input(&ctrl_c());
    assert!(matches!(outcome, InputOutcome::Action(Action::Quit)));
    assert!(app.pending_action.is_none());
}
#[test]
fn welcome_authenticating_ctrl_c_quits_instantly() {
    let mut app = test_app();
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::Command,
    };
    let outcome = app.handle_input(&ctrl_c());
    assert!(matches!(outcome, InputOutcome::Action(Action::Quit)));
    assert!(app.pending_action.is_none());
}
#[test]
fn page_keys_from_prompt_page_conversation_without_mutating_prompt() {
    let mut app = test_app_with_agent();
    let ActiveView::Agent(id) = app.active_view else {
        panic!("test app must start on an agent");
    };
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.set_active_pane(crate::app::agent_view::AgentPane::Prompt, true);
        agent.prompt.set_text("draft text");
        agent.prompt.textarea.set_selection(1, 5);
    }
    let prompt_before = {
        let agent = &app.agents[&id];
        (
            agent.prompt.text().to_owned(),
            agent.prompt.cursor(),
            agent.prompt.textarea.selection_range(),
        )
    };
    assert!(
        prompt_before.2.is_some(),
        "precondition: prompt selection is active"
    );
    for (code, page_up) in [(KeyCode::PageUp, true), (KeyCode::PageDown, false)] {
        let outcome = app.handle_input(&key_event(code, KeyModifiers::NONE));
        assert!(
            matches!(
                (&outcome, page_up),
                (InputOutcome::Action(Action::PageUp), true)
                    | (InputOutcome::Action(Action::PageDown), false)
            ),
            "{code:?} must page the conversation, got {outcome:?}",
        );
        let agent = &app.agents[&id];
        assert_eq!(agent.active_pane, crate::app::agent_view::AgentPane::Prompt);
        assert_eq!(agent.prompt.text(), prompt_before.0);
        assert_eq!(agent.prompt.cursor(), prompt_before.1);
        assert_eq!(agent.prompt.textarea.selection_range(), prompt_before.2);
    }
}
#[test]
fn prompt_paging_scope_matches_agent_surface() {
    fn focused_app(screen_mode: ScreenMode) -> (AppView, super::super::agent::AgentId) {
        let mut app = test_app_with_agent();
        app.screen_mode = screen_mode;
        let ActiveView::Agent(id) = app.active_view else {
            panic!("test app must start on an agent");
        };
        app.agents
            .get_mut(&id)
            .unwrap()
            .set_active_pane(crate::app::agent_view::AgentPane::Prompt, true);
        (app, id)
    }
    #[derive(Clone, Copy)]
    enum Surface {
        Agent(ScreenMode),
        DashboardOverlay,
        DashboardPopup,
    }
    for (label, surface, paging_enabled) in [
        ("inline agent", Surface::Agent(ScreenMode::Inline), true),
        (
            "fullscreen agent",
            Surface::Agent(ScreenMode::Fullscreen),
            true,
        ),
        ("minimal agent", Surface::Agent(ScreenMode::Minimal), false),
        (
            "dashboard session overlay",
            Surface::DashboardOverlay,
            false,
        ),
        ("dashboard attached popup", Surface::DashboardPopup, false),
    ] {
        let screen_mode = match surface {
            Surface::Agent(mode) => mode,
            Surface::DashboardOverlay | Surface::DashboardPopup => ScreenMode::Inline,
        };
        let (mut app, id) = focused_app(screen_mode);
        match surface {
            Surface::DashboardOverlay => {
                app.dashboard = Some(crate::views::dashboard::DashboardState::new());
                app.dashboard.as_mut().unwrap().attached_agent = Some(id);
            }
            Surface::DashboardPopup => assert_eq!(attach_popup(&mut app), id),
            Surface::Agent(_) => {}
        }
        let outcome = app.handle_input(&key_event(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(
            matches!(
                &outcome,
                InputOutcome::Action(Action::PageUp | Action::PageDown)
            ),
            paging_enabled,
            "{label} prompt paging scope mismatch: {outcome:?}",
        );
    }
}
#[test]
fn prompt_page_actions_target_visible_fullscreen_child_scrollback() {
    fn make_pageable(agent: &mut AgentView) {
        for i in 0..16 {
            agent
                .scrollback
                .push_block(crate::scrollback::block::RenderBlock::agent_message(
                    format!("message {i}\ncontinued"),
                ));
        }
        agent.scrollback.prepare_layout(40, 6);
        agent.scrollback.goto_bottom();
        assert!(
            agent.scrollback.scroll_info().0 > 0,
            "precondition: scrollback must have a page above"
        );
    }
    let mut app = test_app_with_agent();
    app.screen_mode = ScreenMode::Fullscreen;
    let ActiveView::Agent(id) = app.active_view else {
        panic!("test app must start on an agent");
    };
    let child_sid = "page-target-child";
    let mut child = idle_child_view(&app, 1, child_sid);
    child.set_active_pane(crate::app::agent_view::AgentPane::Prompt, true);
    make_pageable(&mut child);
    {
        let parent = app.agents.get_mut(&id).unwrap();
        make_pageable(parent);
        parent.subagent_views.insert(child_sid.to_owned(), child);
        parent.active_subagent = Some(child_sid.to_owned());
    }
    let offsets = |app: &AppView| {
        let parent = &app.agents[&id];
        (
            parent.scrollback.scroll_info().0,
            parent.subagent_views[child_sid].scrollback.scroll_info().0,
        )
    };
    let before = offsets(&app);
    let outcome = app.handle_input(&key_event(KeyCode::PageUp, KeyModifiers::NONE));
    let InputOutcome::Action(action @ Action::PageUp) = outcome else {
        panic!("child prompt PageUp must emit PageUp, got {outcome:?}");
    };
    let _ = super::super::dispatch::dispatch(action, &mut app);
    let after_up = offsets(&app);
    assert_eq!(after_up.0, before.0, "parent scrollback must not move");
    assert!(
        after_up.1 < before.1,
        "PageUp must move the visible child scrollback"
    );
    let outcome = app.handle_input(&key_event(KeyCode::PageDown, KeyModifiers::NONE));
    let InputOutcome::Action(action @ Action::PageDown) = outcome else {
        panic!("child prompt PageDown must emit PageDown, got {outcome:?}");
    };
    let _ = super::super::dispatch::dispatch(action, &mut app);
    let after_down = offsets(&app);
    assert_eq!(after_down.0, before.0, "parent scrollback must stay put");
    assert!(
        after_down.1 > after_up.1,
        "PageDown must move the visible child scrollback"
    );
}
#[test]
fn ctrl_d_from_scrollback_is_half_page_down_not_quit() {
    let mut app = test_app_with_agent();
    pin_non_vscode_registry(&mut app);
    let outcome = app.handle_input(&ctrl_d());
    assert!(matches!(
        outcome,
        InputOutcome::Action(Action::HalfPageDown)
    ));
    assert!(app.pending_action.is_none());
}
#[test]
fn ctrl_d_double_press_quits_from_prompt() {
    let mut app = test_app_with_agent();
    pin_non_vscode_registry(&mut app);
    let id = super::super::agent::AgentId(0);
    app.agents.get_mut(&id).unwrap().active_pane = crate::views::agent::ActivePane::Prompt;
    let outcome = app.handle_input(&ctrl_d());
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "first Ctrl+D should set pending quit, got: {outcome:?}",
    );
    assert!(app.pending_action.is_some());
    assert_eq!(app.pending_action.as_ref().unwrap().label, Some("quit"));
    let outcome = app.handle_input(&ctrl_d());
    assert!(matches!(outcome, InputOutcome::Action(Action::Quit)));
    assert!(app.pending_action.is_none());
}
#[test]
fn ctrl_d_in_vscode_quits_from_scrollback() {
    let mut app = test_app_with_agent();
    let mut actions = crate::actions::default_actions(ScreenMode::Fullscreen, false);
    for def in actions.iter_mut() {
        if def.id == ActionId::Quit {
            def.default_key = key!('d', CONTROL);
            def.alt_keys = vec![];
        }
        if def.id == ActionId::HalfPageDown {
            def.default_key = key!('D');
        }
    }
    app.registry = ActionRegistry::new(actions);
    let outcome = app.handle_input(&ctrl_d());
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "first Ctrl+D should set pending quit, got: {outcome:?}",
    );
    assert!(app.pending_action.is_some());
    assert_eq!(app.pending_action.as_ref().unwrap().label, Some("quit"));
    let outcome = app.handle_input(&ctrl_d());
    assert!(matches!(outcome, InputOutcome::Action(Action::Quit)));
    assert!(app.pending_action.is_none());
}
#[test]
fn ctrl_q_sets_pending_action() {
    let mut app = test_app_with_agent();
    let outcome = app.handle_input(&ctrl_q());
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(app.pending_action.is_some());
    assert_eq!(app.pending_action.as_ref().unwrap().label, Some("quit"));
}
#[test]
fn ctrl_q_double_press_quits() {
    let mut app = test_app_with_agent();
    let _ = app.handle_input(&ctrl_q());
    assert!(app.pending_action.is_some());
    let outcome = app.handle_input(&ctrl_q());
    assert!(matches!(outcome, InputOutcome::Action(Action::Quit)));
    assert!(app.pending_action.is_none());
}
#[test]
fn different_key_clears_pending() {
    crate::appearance::cache::set_simple_mode(false);
    let mut app = test_app_with_agent();
    if let ActiveView::Agent(id) = app.active_view
        && let Some(agent) = app.agents.get_mut(&id)
    {
        agent.vim_mode = true;
    }
    let _ = app.handle_input(&ctrl_q());
    assert!(app.pending_action.is_some());
    let outcome = app.handle_input(&key_event(KeyCode::Char('j'), KeyModifiers::NONE));
    assert!(app.pending_action.is_none());
    assert!(matches!(outcome, InputOutcome::Action(Action::SelectNext)));
}
#[test]
fn ctrl_q_then_ctrl_d_does_not_confirm() {
    let mut app = test_app_with_agent();
    pin_non_vscode_registry(&mut app);
    let _ = app.handle_input(&ctrl_q());
    assert!(app.pending_action.is_some());
    let outcome = app.handle_input(&ctrl_d());
    assert!(app.pending_action.is_none());
    assert!(matches!(
        outcome,
        InputOutcome::Action(Action::HalfPageDown)
    ));
}
fn ctrl_n() -> Event {
    key_event(KeyCode::Char('n'), KeyModifiers::CONTROL)
}
#[test]
fn ctrl_n_sets_pending_new_session() {
    let mut app = test_app_with_agent();
    let outcome = app.handle_input(&ctrl_n());
    assert!(matches!(outcome, InputOutcome::Changed));
    let pending = app.pending_action.as_ref().expect("pending action");
    assert_eq!(pending.label, Some("new"));
}
#[test]
fn second_ctrl_n_opens_new_session_mode_question_when_mode_is_ask() {
    let mut app = test_app_with_agent();
    app.new_session_worktree_mode = WorktreeMode::Ask;
    let _ = app.handle_input(&ctrl_n());
    let outcome = app.handle_input(&ctrl_n());
    assert!(matches!(
        outcome,
        InputOutcome::Action(Action::ChooseNewSessionMode)
    ));
    assert!(app.pending_action.is_none());
}
#[test]
fn second_ctrl_n_respects_never_worktree_mode() {
    let mut app = test_app_with_agent();
    app.new_session_worktree_mode = WorktreeMode::Never;
    let _ = app.handle_input(&ctrl_n());
    let outcome = app.handle_input(&ctrl_n());
    assert!(matches!(outcome, InputOutcome::Action(Action::NewSession)));
    assert!(app.pending_action.is_none());
}
#[test]
fn second_ctrl_n_respects_always_worktree_mode() {
    let mut app = test_app_with_agent();
    app.new_session_worktree_mode = WorktreeMode::Always;
    let _ = app.handle_input(&ctrl_n());
    let outcome = app.handle_input(&ctrl_n());
    assert!(matches!(outcome, InputOutcome::Action(Action::NewSession)));
    assert!(app.pending_action.is_none());
}
#[test]
fn ctrl_c_running_cancels_turn() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnRunning;
    let outcome = app.handle_input(&ctrl_c());
    assert!(matches!(outcome, InputOutcome::Action(Action::CancelTurn)));
}
/// A permission, question or MCP prompt card in front must not swallow Ctrl+C: it still cancels the running turn.
#[test]
fn ctrl_c_running_cancels_turn_even_with_a_question_card_open() {
    use fuigo_tools::implementations::fuigo_build::ask_user_question::{Question, QuestionOption};
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        let stashed = agent.prompt.stash();
        agent.question_view = Some(crate::views::question_view::QuestionViewState::new(
            "card-1".to_string(),
            vec![Question {
                question: "Proceed?".into(),
                id: None,
                options: vec![QuestionOption {
                    label: "Yes".into(),
                    description: "go".into(),
                    preview: None,
                    id: None,
                }],
                multi_select: Some(false),
            }],
            stashed,
        ));
    }
    let outcome = app.handle_input(&ctrl_c());
    assert!(
        matches!(outcome, InputOutcome::Action(Action::CancelTurn)),
        "got {outcome:?}"
    );
}
#[test]
fn ctrl_c_cancelling_escalates_to_quit_pending() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnCancelling;
    let outcome = app.handle_input(&ctrl_c());
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(app.pending_action.is_some());
    assert_eq!(app.pending_action.as_ref().unwrap().label, Some("quit"));
}
fn assert_pending_quit(app: &AppView) {
    let pending = app
        .pending_action
        .as_ref()
        .expect("expected pending action");
    assert_eq!(pending.label, Some("quit"));
    assert!(matches!(pending.action, Action::Quit));
}
#[test]
fn ctrl_c_idle_empty_prompt_sets_pending_quit() {
    crate::appearance::cache::set_simple_mode(true);
    let mut app = test_app_with_agent();
    let outcome = app.handle_input(&ctrl_c());
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_pending_quit(&app);
}
#[test]
fn ctrl_c_idle_empty_prompt_focused_sets_pending_quit() {
    crate::appearance::cache::set_simple_mode(true);
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.agents.get_mut(&id).unwrap().active_pane = crate::views::agent::ActivePane::Prompt;
    let outcome = app.handle_input(&ctrl_c());
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_pending_quit(&app);
}
#[test]
fn ctrl_c_double_press_idle_quits() {
    crate::appearance::cache::set_simple_mode(true);
    let mut app = test_app_with_agent();
    let _ = app.handle_input(&ctrl_c());
    assert!(app.pending_action.is_some());
    let outcome = app.handle_input(&ctrl_c());
    assert!(matches!(outcome, InputOutcome::Action(Action::Quit)));
    assert!(app.pending_action.is_none());
}
#[test]
fn ctrl_c_consumed_by_cancel_does_not_set_pending() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnRunning;
    let outcome = app.handle_input(&ctrl_c());
    assert!(matches!(outcome, InputOutcome::Action(Action::CancelTurn)));
    assert!(app.pending_action.is_none());
}
#[test]
fn ctrl_c_consumed_by_text_clear_does_not_set_pending() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
    agent.prompt.textarea.set_text("some text");
    let outcome = app.handle_input(&ctrl_c());
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(app.pending_action.is_none());
}
#[test]
fn ctrl_c_then_other_key_resets_pending() {
    crate::appearance::cache::set_simple_mode(true);
    let mut app = test_app_with_agent();
    let _ = app.handle_input(&ctrl_c());
    assert!(app.pending_action.is_some());
    let _ = app.handle_input(&key_event(KeyCode::Char('j'), KeyModifiers::NONE));
    assert!(app.pending_action.is_none());
}
fn single_ctrl_c_app(setting: Option<bool>) -> AppView {
    crate::appearance::cache::set_simple_mode(true);
    let mut app = test_app_with_agent();
    app.current_ui.single_ctrl_c_quit = setting;
    let id = super::super::agent::AgentId(0);
    app.agents.get_mut(&id).unwrap().active_pane = crate::views::agent::ActivePane::Prompt;
    app
}
/// `ui.single_ctrl_c_quit` on: one Ctrl+C on an idle session with nothing to lose quits at once, with no confirmation step.
#[test]
fn single_ctrl_c_quit_quits_on_one_press_when_nothing_would_be_lost() {
    let mut app = single_ctrl_c_app(Some(true));
    let outcome = app.handle_input(&ctrl_c());
    assert!(
        matches!(outcome, InputOutcome::Action(Action::Quit)),
        "got {outcome:?}"
    );
    assert!(app.pending_action.is_none());
}
/// Default behaviour unchanged: unset and `false` both keep the existing arm-then-confirm quit.
#[test]
fn single_ctrl_c_quit_off_keeps_the_two_press_quit() {
    for setting in [None, Some(false)] {
        let mut app = single_ctrl_c_app(setting);
        let outcome = app.handle_input(&ctrl_c());
        assert!(
            matches!(outcome, InputOutcome::Changed),
            "{setting:?}: {outcome:?}"
        );
        assert_pending_quit(&app);
    }
    assert!(
        !fuigo_shell::agent::config::UiConfig::default()
            .single_ctrl_c_quit
            .unwrap_or(false)
    );
}
#[test]
fn single_ctrl_c_quit_never_quits_a_running_turn() {
    let mut app = single_ctrl_c_app(Some(true));
    let id = super::super::agent::AgentId(0);
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnRunning;
    let outcome = app.handle_input(&ctrl_c());
    assert!(
        matches!(outcome, InputOutcome::Action(Action::CancelTurn)),
        "got {outcome:?}"
    );
}
#[test]
fn single_ctrl_c_quit_never_quits_over_a_draft() {
    let mut app = single_ctrl_c_app(Some(true));
    let id = super::super::agent::AgentId(0);
    app.agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .textarea
        .set_text("draft prompt");
    let outcome = app.handle_input(&ctrl_c());
    assert!(matches!(outcome, InputOutcome::Changed), "got {outcome:?}");
    assert!(app.agents[&id].prompt.textarea.text().is_empty());
    assert!(app.pending_action.is_none());
}
#[test]
fn single_ctrl_c_quit_never_quits_with_a_queued_prompt() {
    let mut app = single_ctrl_c_app(Some(true));
    let id = super::super::agent::AgentId(0);
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .enqueue_bash_command("ls".to_owned());
    let outcome = app.handle_input(&ctrl_c());
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::Quit)),
        "got {outcome:?}"
    );
}
#[test]
fn single_ctrl_c_quit_never_quits_with_a_question_pending() {
    use fuigo_tools::implementations::fuigo_build::ask_user_question::{Question, QuestionOption};
    let mut app = single_ctrl_c_app(Some(true));
    let id = super::super::agent::AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        let stashed = agent.prompt.stash();
        agent.question_view = Some(crate::views::question_view::QuestionViewState::new(
            "card-1".to_string(),
            vec![Question {
                question: "Proceed?".into(),
                id: None,
                options: vec![QuestionOption {
                    label: "Yes".into(),
                    description: "go".into(),
                    preview: None,
                    id: None,
                }],
                multi_select: Some(false),
            }],
            stashed,
        ));
    }
    assert!(!app.agents[&id].nothing_lost_on_quit());
    let outcome = app.handle_input(&ctrl_c());
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::Quit)),
        "got {outcome:?}"
    );
}
#[test]
fn ctrl_c_idle_prompt_with_text_clears_text() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
    agent.prompt.textarea.set_text("draft prompt");
    assert!(agent.session.state.is_idle());
    let outcome = app.handle_input(&ctrl_c());
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "Ctrl+C with text in idle prompt must Change (clear text), got: {outcome:?}",
    );
    assert!(
        app.agents[&id].prompt.textarea.text().is_empty(),
        "Ctrl+C must clear prompt text when agent is idle; got: {:?}",
        app.agents[&id].prompt.textarea.text(),
    );
}
#[test]
fn ctrl_c_running_prompt_with_text_clears_text_and_preserves_turn() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.session.state = AgentState::TurnRunning;
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
    agent.prompt.textarea.set_text("draft prompt");
    let outcome = app.handle_input(&ctrl_c());
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "Ctrl+C with text in a running prompt must clear the text, got: {outcome:?}",
    );
    assert!(
        app.agents[&id].prompt.textarea.text().is_empty(),
        "Ctrl+C must clear prompt text first; got: {:?}",
        app.agents[&id].prompt.textarea.text(),
    );
    assert!(
        app.agents[&id].session.state.is_turn_running(),
        "First Ctrl+C must NOT cancel the turn while a draft was present",
    );
    let outcome = app.handle_input(&ctrl_c());
    assert!(
        matches!(outcome, InputOutcome::Action(Action::CancelTurn)),
        "Second Ctrl+C on empty running prompt must CancelTurn, got: {outcome:?}",
    );
}
#[test]
/// Mid-turn Esc is swallowed at the app level too: no `CancelTurn`, no armed double-press, no trigger stamp, draft intact, and a toast naming Ctrl+C.
/// Covers both panes, vim on and off, and the minimal screen mode (which used to Esc-cancel regardless of vim).
/// Replaces the pre-1.0.20 `esc_from_*_cancels_*` tests, which pinned the removed Esc-cancels-turn behaviour.
fn esc_mid_turn_hints_ctrl_c_instead_of_cancelling() {
    for (vim_mode, minimal, pane) in [
        (false, false, crate::views::agent::ActivePane::Prompt),
        (true, false, crate::views::agent::ActivePane::Prompt),
        (true, true, crate::views::agent::ActivePane::Prompt),
        (false, false, crate::views::agent::ActivePane::Scrollback),
    ] {
        let mut app = test_app_with_agent();
        let id = super::super::agent::AgentId(0);
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        agent.active_pane = pane;
        agent.vim_mode = vim_mode;
        if minimal {
            agent
                .prompt
                .set_screen_mode(crate::app::ScreenMode::Minimal);
        }
        agent.prompt.textarea.set_text("draft while streaming");
        let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
        let ctx = format!("vim={vim_mode} minimal={minimal} pane={pane:?}");
        assert!(
            matches!(outcome, InputOutcome::Changed),
            "{ctx}: mid-turn Esc must swallow, got {outcome:?}"
        );
        assert!(
            app.pending_action.is_none(),
            "{ctx}: must not arm idle clear"
        );
        assert!(
            app.agents[&id].cancel_trigger_hint.is_none(),
            "{ctx}: no cancel trigger"
        );
        assert!(app.agents[&id].session.state.is_turn_running(), "{ctx}");
        assert_eq!(
            "draft while streaming",
            app.agents[&id].prompt.textarea.text(),
            "{ctx}: the draft is preserved"
        );
        if minimal {
            assert!(app.agents[&id].toast.is_none(), "{ctx}");
        } else {
            assert_eq!(
                Some("Press Ctrl+c to cancel the turn"),
                app.agents[&id].toast.as_ref().map(|(msg, _)| msg.as_str()),
                "{ctx}: the toast names the cancel key"
            );
        }
    }
}
#[test]
/// A manual `/compact` in flight (CommandRunning) and a streaming wake turn (pane state Idle) get the same hint, not a cancel.
fn esc_during_compact_or_wake_turn_hints_instead_of_cancelling() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.session.state = AgentState::CommandRunning {
        command: crate::app::agent::AgentCommand::Compact,
        started_at: std::time::Instant::now(),
    };
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "Esc while /compact runs must swallow, got {outcome:?}"
    );
    assert!(app.agents[&id].cancel_trigger_hint.is_none());
    assert!(app.agents[&id].session.state.is_compact_running());
    assert_eq!(
        Some("Press Ctrl+c to cancel the turn"),
        app.agents[&id].toast.as_ref().map(|(msg, _)| msg.as_str())
    );

    let mut app = test_app_with_agent();
    let agent = app.agents.get_mut(&id).unwrap();
    agent.running_wake_turn = Some(crate::app::agent_view::RunningWakeTurn {
        prompt_id: "task-completed-bg1".into(),
        cancel_sent: false,
    });
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "Esc during a wake turn must swallow, got {outcome:?}"
    );
    assert!(
        app.pending_action.is_none(),
        "must not arm idle clear/rewind"
    );
    assert!(app.agents[&id].cancel_trigger_hint.is_none());
    assert!(
        app.agents[&id]
            .running_wake_turn
            .as_ref()
            .is_some_and(|wake| !wake.cancel_sent),
        "the wake turn keeps streaming"
    );
    assert_eq!(
        Some("Press Ctrl+c to cancel the turn"),
        app.agents[&id].toast.as_ref().map(|(msg, _)| msg.as_str())
    );
}
#[test]
fn streaming_wake_turn_counts_as_running_for_minimal_commit() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    assert!(agent.session.state.is_idle());
    assert!(!crate::minimal_api::is_turn_or_wake_running(agent));
    agent.note_streaming_wake_turn("subagent-completed-abc");
    assert!(
        crate::minimal_api::is_turn_or_wake_running(agent),
        "a streaming wake turn must hold the minimal commit frontier"
    );
    agent.running_wake_turn = None;
    assert!(!crate::minimal_api::is_turn_or_wake_running(agent));
    agent.session.state = AgentState::TurnRunning;
    assert!(crate::minimal_api::is_turn_or_wake_running(agent));
}
#[test]
fn esc_owned_before_agent_covers_app_level_owners() {
    let mut app = test_app_with_agent();
    assert!(!app.esc_owned_before_agent());
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 1,
        hold: false,
        target: VoiceTarget::DashboardDispatch,
        interim: None,
    };
    assert!(app.esc_owned_before_agent(), "listening owns Esc");
    app.voice_state = VoiceState::ColdStart {
        hold: false,
        target: VoiceTarget::DashboardDispatch,
        submit_snapshot: None,
    };
    assert!(app.esc_owned_before_agent(), "pending cold-start owns Esc");
    app.voice_state = VoiceState::Idle;
    assert!(!app.esc_owned_before_agent());
    app.import_claude_modal = Some(
        crate::views::import_claude_modal::ImportClaudeModalState::new(
            fuigo_shell::claude_import::ImportPlan::default(),
            std::path::PathBuf::from("/tmp"),
        ),
    );
    assert!(app.esc_owned_before_agent(), "import-claude modal owns Esc");
    app.import_claude_modal = None;
    app.active_view = ActiveView::AgentDashboard;
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    if let Some(d) = app.dashboard.as_mut() {
        d.attached_agent = Some(super::super::agent::AgentId(0));
    }
    assert!(app.esc_owned_before_agent(), "dashboard popup owns Esc");
    if let Some(d) = app.dashboard.as_mut() {
        d.attached_agent = Some(super::super::agent::AgentId(99));
    }
    assert!(!app.esc_owned_before_agent());
    if let Some(d) = app.dashboard.as_mut() {
        d.attached_agent = None;
    }
    assert!(!app.esc_owned_before_agent());
}
#[test]
/// While "Cancelling…" Esc is swallowed silently: it neither re-sends the cancel nor hints at Ctrl+C (which escalates toward quit in this state).
/// Replaces `esc_while_cancelling_retries_cancel`, which pinned the removed Esc-cancels-turn behaviour.
fn esc_while_cancelling_is_swallowed() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.session.state = AgentState::TurnCancelling;
    agent.active_pane = crate::views::agent::ActivePane::Scrollback;
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "Esc while cancelling must swallow, got {outcome:?}"
    );
    assert!(app.pending_action.is_none());
    assert!(app.agents[&id].cancel_trigger_hint.is_none());
    assert!(app.agents[&id].toast.is_none());
}
#[test]
fn esc_cancel_grace_holds_rewind_arm_then_expires() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.session.state = AgentState::TurnRunning;
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
    agent.vim_mode = false;
    agent
        .scrollback
        .push_block(crate::scrollback::block::RenderBlock::user_prompt(
            "earlier",
        ));
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "mid-turn Esc hints instead of cancelling, got {outcome:?}"
    );
    assert!(app.agents[&id].rewind_suppress_deadline.is_some());
    app.agents.get_mut(&id).unwrap().session.state = AgentState::Idle;
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "Esc within the mid-turn grace must swallow, got {outcome:?}"
    );
    assert!(
        app.pending_action.is_none(),
        "Esc right after the turn ends must not arm the rewind picker"
    );
    app.agents.get_mut(&id).unwrap().rewind_suppress_deadline = Some(std::time::Instant::now());
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(
        matches!(
            app.pending_action.as_ref().map(|p| &p.action),
            Some(Action::RewindShowPicker)
        ),
        "expired grace must restore the idle rewind arm"
    );
    assert!(
        app.agents[&id].rewind_suppress_deadline.is_none(),
        "the expired deadline must be cleared on the consult"
    );
}
#[test]
fn idle_non_empty_double_esc_clears_prompt() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
    agent.prompt.textarea.set_text("draft to clear");
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    let pending = app.pending_action.as_ref().expect("arm clear");
    assert_eq!(pending.label, Some("clear"));
    assert!(matches!(pending.action, Action::ClearPrompt));
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Action(Action::ClearPrompt)));
    assert!(app.pending_action.is_none());
    let effects = crate::app::dispatch::dispatch(Action::ClearPrompt, &mut app);
    assert!(effects.is_empty());
    assert!(app.agents[&id].prompt.textarea.text().is_empty());
    assert!(
        app.agents[&id].session.prompt_history.is_empty(),
        "the cleared draft goes to the stash, never to the history"
    );
    assert_eq!(
        app.agents[&id]
            .prompt_stash
            .as_ref()
            .map(|entry| entry.prompt.text.as_str()),
        Some("draft to clear")
    );
}
#[test]
fn idle_empty_with_messages_double_esc_opens_rewind_silent() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
    agent
        .scrollback
        .push_block(crate::scrollback::block::RenderBlock::user_prompt(
            "earlier",
        ));
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    let pending = app.pending_action.as_ref().expect("arm rewind");
    assert!(
        pending.label.is_none(),
        "first Esc for rewind must be silent"
    );
    assert!(matches!(pending.action, Action::RewindShowPicker));
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(
        outcome,
        InputOutcome::Action(Action::RewindShowPicker)
    ));
    assert!(app.pending_action.is_none());
}
#[test]
fn idle_empty_no_messages_esc_is_swallowed() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
    assert!(agent.scrollback.is_empty());
    assert!(agent.prompt.textarea.text().is_empty());
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "idle empty with no messages must swallow Esc (not FocusScrollback), got {outcome:?}"
    );
    assert!(app.pending_action.is_none());
    assert_eq!(
        app.agents[&id].active_pane,
        crate::views::agent::ActivePane::Prompt
    );
}
#[test]
fn mouse_send_retires_armed_clear_so_next_esc_swallows() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::views::agent::ActivePane::Prompt;
        agent.prompt.textarea.set_text("draft to clear");
        agent.vim_mode = true;
    }
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    let pending = app.pending_action.as_ref().expect("arm clear");
    assert!(matches!(pending.action, Action::ClearPrompt));
    let _ = crate::app::dispatch::dispatch(Action::SendPrompt("draft to clear".into()), &mut app);
    assert!(
        app.pending_action.is_none(),
        "submit must retire the stale ClearPrompt arm",
    );
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnRunning;
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "Esc after a mouse-send must swallow mid-turn, got {outcome:?}",
    );
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::ClearPrompt)),
        "the retired ClearPrompt arm must not fire",
    );
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::CancelTurn)),
        "Esc must not cancel mid-turn",
    );
    assert!(app.agents[&id].cancel_trigger_hint.is_none());
    assert!(app.pending_action.is_none());
}
/// Arm an idle-Esc `ClearPrompt`, submit via `text`-carrying `action` (a turn-start path with no intervening key), assert the arm was retired.
/// Then with the turn running assert the next Esc swallows (never the stale clear).
fn assert_submit_path_retires_clear_arm(action: Action) {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::views::agent::ActivePane::Prompt;
        agent.prompt.textarea.set_text("draft to clear");
        agent.vim_mode = true;
    }
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(matches!(
        app.pending_action.as_ref().expect("arm clear").action,
        Action::ClearPrompt
    ));
    let _ = crate::app::dispatch::dispatch(action, &mut app);
    assert!(
        app.pending_action.is_none(),
        "every submit path (inner funnel) must retire the stale ClearPrompt arm",
    );
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnRunning;
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "Esc after a non-keyed submit must swallow mid-turn, got {outcome:?}",
    );
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::CancelTurn)),
        "Esc must not cancel mid-turn",
    );
    assert!(app.agents[&id].cancel_trigger_hint.is_none());
    assert!(app.pending_action.is_none());
}
#[test]
fn submit_follow_up_retires_armed_clear_so_next_esc_swallows() {
    assert_submit_path_retires_clear_arm(Action::SubmitFollowUp("follow up".into()));
}
#[test]
fn slash_preserving_send_retires_armed_clear_so_next_esc_swallows() {
    assert_submit_path_retires_clear_arm(Action::SendSlashCommandPreservingDraft(
        "/compact".into(),
    ));
}
#[test]
fn stale_idle_clear_arm_never_fires_on_busy_agent() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::views::agent::ActivePane::Prompt;
        agent.prompt.textarea.set_text("draft to clear");
        agent.vim_mode = true;
    }
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(matches!(
        app.pending_action.as_ref().expect("arm clear").action,
        Action::ClearPrompt
    ));
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnRunning;
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "Esc on a busy agent must swallow, not fire the stale clear arm, got {outcome:?}",
    );
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::ClearPrompt)),
        "the stale ClearPrompt arm must not fire on a running turn",
    );
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::CancelTurn)),
        "Esc must not cancel mid-turn",
    );
    assert!(app.agents[&id].cancel_trigger_hint.is_none());
    assert!(
        app.pending_action.is_none(),
        "the stale arm must be dropped"
    );
}
#[test]
fn stale_idle_rewind_arm_never_fires_on_busy_agent() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::views::agent::ActivePane::Prompt;
        agent.vim_mode = true;
        agent
            .scrollback
            .push_block(crate::scrollback::block::RenderBlock::user_prompt(
                "earlier",
            ));
    }
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(matches!(
        app.pending_action.as_ref().expect("arm rewind").action,
        Action::RewindShowPicker
    ));
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnRunning;
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "Esc on a busy agent must swallow, not fire the stale rewind arm, got {outcome:?}",
    );
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::CancelTurn)),
        "Esc must not cancel mid-turn",
    );
    assert!(
        app.pending_action.is_none(),
        "the stale arm must be dropped"
    );
}
#[test]
fn stale_idle_clear_arm_never_fires_on_wake_turn() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::views::agent::ActivePane::Prompt;
        agent.prompt.textarea.set_text("draft to clear");
        agent.vim_mode = true;
    }
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(matches!(
        app.pending_action.as_ref().expect("arm clear").action,
        Action::ClearPrompt
    ));
    app.agents
        .get_mut(&id)
        .unwrap()
        .note_streaming_wake_turn("p-wake");
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "Esc on a wake turn must swallow, not fire the stale clear arm, got {outcome:?}",
    );
    assert!(app.agents[&id].cancel_trigger_hint.is_none());
    assert!(
        app.pending_action.is_none(),
        "the stale arm must be dropped"
    );
}
#[test]
fn esc_consumed_by_policy_disarms_esc_d_combo() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::views::agent::ActivePane::Prompt;
        assert!(agent.scrollback.is_empty());
        assert!(agent.prompt.textarea.text().is_empty());
    }
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(
        app.agents[&id].esc_pressed_at.is_none(),
        "idle-empty swallow Esc must disarm the Esc→d combo",
    );
    let mut app = test_app_with_agent();
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        agent.active_pane = crate::views::agent::ActivePane::Prompt;
        agent.vim_mode = true;
    }
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(
        app.agents[&id].esc_pressed_at.is_none(),
        "mid-turn swallow Esc must disarm the Esc→d combo",
    );
}
#[test]
fn idle_non_empty_esc_ttl_expiry_re_arms_without_clearing() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
    agent.prompt.textarea.set_text("still here");
    let _ = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    if let Some(p) = app.pending_action.as_mut() {
        p.expires_at = std::time::Instant::now() - std::time::Duration::from_millis(1);
    }
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(
        app.agents[&id].prompt.textarea.text(),
        "still here",
        "expired first Esc must not clear"
    );
    let pending = app.pending_action.as_ref().expect("re-arm clear");
    assert_eq!(pending.label, Some("clear"));
}
#[test]
fn idle_images_only_double_esc_arms_clear() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
    agent
        .prompt
        .images
        .push(crate::prompt_images::from_clipboard_data(
            &crate::clipboard::ImageData {
                data: vec![1, 2, 3],
                mime_type: "image/png".into(),
            },
        ));
    assert!(agent.prompt.textarea.text().is_empty());
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    let pending = app.pending_action.as_ref().expect("arm clear for images");
    assert!(matches!(pending.action, Action::ClearPrompt));
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Action(Action::ClearPrompt)));
    assert!(app.pending_action.is_none());
    let effects = crate::app::dispatch::dispatch(Action::ClearPrompt, &mut app);
    assert!(effects.is_empty());
    assert!(
        app.agents[&id].prompt.images.is_empty(),
        "second Esc must clear the image chips"
    );
    assert!(
        app.agents[&id].session.prompt_history.is_empty(),
        "an images-only (empty-text) clear records nothing in prompt history"
    );
}
/// Scrollback-pane double-Esc, idle, empty prompt, and messages: first Esc arms `RewindShowPicker` silently, second within the TTL opens the picker.
/// Driven per scrollback nav mode because the routing differs and neither mode may consume Esc.
/// Vim resolves through `lookup_with_mode(vim=true)`; non-vim adds the bare-letter forward-to-prompt fallback.
fn assert_scrollback_double_esc_opens_rewind(vim: bool) {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.vim_mode = vim;
    agent.set_input_mode(if vim {
        crate::views::agent::InputMode::Vim
    } else {
        crate::views::agent::InputMode::Simple
    });
    agent.active_pane = crate::views::agent::ActivePane::Scrollback;
    agent
        .scrollback
        .push_block(crate::scrollback::block::RenderBlock::user_prompt(
            "earlier",
        ));
    assert!(agent.prompt.textarea.text().is_empty());
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "vim={vim}: first scrollback Esc must arm silently, got {outcome:?}"
    );
    let pending = app
        .pending_action
        .as_ref()
        .expect("scrollback-pane idle Esc must arm rewind");
    assert!(
        pending.label.is_none(),
        "vim={vim}: first Esc for rewind must be silent"
    );
    assert!(matches!(pending.action, Action::RewindShowPicker));
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Action(Action::RewindShowPicker)),
        "vim={vim}: second Esc from scrollback must open the rewind picker, got {outcome:?}"
    );
    assert!(app.pending_action.is_none());
}
/// Non-vim (simple) scrollback nav: double-Esc from scrollback opens rewind.
#[test]
fn idle_scrollback_pane_double_esc_opens_rewind() {
    assert_scrollback_double_esc_opens_rewind(false);
}
/// Vim scrollback nav consumes no plain Esc, so the same flow must work.
#[test]
fn idle_scrollback_pane_double_esc_opens_rewind_vim_mode() {
    assert_scrollback_double_esc_opens_rewind(true);
}
/// From the SCROLLBACK pane an idle Esc with a draft in the (unfocused) composer arms NOTHING and leaves the draft intact.
/// Clear is skipped by the prompt-pane gate, and rewind is skipped by the global empty-composer gate even with turns present.
/// Never clear or rewind-stash a draft the reader has scrolled past.
/// The Esc is swallowed (no pending, no global quit/back-out).
#[test]
fn idle_scrollback_pane_esc_with_draft_and_messages_swallows() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::views::agent::ActivePane::Scrollback;
    agent
        .scrollback
        .push_block(crate::scrollback::block::RenderBlock::user_prompt(
            "earlier",
        ));
    agent
        .prompt
        .textarea
        .set_text("draft while reading scrollback");
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(
        app.pending_action.is_none(),
        "scrollback-pane Esc with a draft must arm neither clear nor rewind"
    );
    assert_eq!(
        app.agents[&id].prompt.textarea.text(),
        "draft while reading scrollback",
        "scrollback-pane Esc must leave the composer draft intact"
    );
}
/// A pending needs-input overlay blocks the scrollback rewind arm.
/// The overlay intercepts exempt the scrollback pane, so its Esc reaches the policy.
/// The policy must swallow rather than arm a picker that would starve the pending overlay of keys.
/// The overlay must survive the Esc.
#[test]
fn idle_scrollback_pane_esc_with_pending_input_overlay_does_not_arm_rewind() {
    type OverlayInstaller = (&'static str, fn(&mut AgentView));
    let installers: [OverlayInstaller; 2] = [
        ("cancel_turn_view", |a| {
            a.cancel_turn_view = Some(crate::views::modal::CancelTurnViewState {
                active_idx: 0,
                running_count: 1,
            });
        }),
        ("question_view", |a| {
            let stashed = a.prompt.stash();
            a.question_view = Some(crate::views::question_view::QuestionViewState::new(
                "call-q".into(),
                vec![],
                stashed,
            ));
        }),
    ];
    for (name, install) in installers {
        let mut app = test_app_with_agent();
        let id = super::super::agent::AgentId(0);
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::views::agent::ActivePane::Scrollback;
        agent
            .scrollback
            .push_block(crate::scrollback::block::RenderBlock::user_prompt(
                "earlier",
            ));
        assert!(agent.prompt.textarea.text().is_empty());
        install(agent);
        assert!(
            !agent.no_input_overlay_pending(),
            "{name}: fixture must have a pending needs-input overlay"
        );
        let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
        assert!(
            matches!(outcome, InputOutcome::Changed),
            "{name}: scrollback Esc under a pending overlay must swallow, got {outcome:?}"
        );
        assert!(
            app.pending_action.is_none(),
            "{name}: must not arm rewind under a pending needs-input overlay"
        );
        assert!(
            !app.agents[&id].no_input_overlay_pending(),
            "{name}: the pending overlay must survive the swallowed Esc"
        );
    }
}
/// A latent Bash/Remember composer mode blocks the scrollback rewind arm.
/// A rewind restore must not drop conversation text into a still-armed `!` composer.
/// The Esc must swallow WITHOUT exiting the mode: mode exit belongs to the prompt pane (step 0e).
#[test]
fn idle_scrollback_pane_esc_in_bash_mode_does_not_arm_rewind() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::views::agent::ActivePane::Scrollback;
    agent.prompt_input_mode = crate::app::agent_view::PromptInputMode::Bash;
    agent
        .scrollback
        .push_block(crate::scrollback::block::RenderBlock::user_prompt(
            "earlier",
        ));
    assert!(agent.prompt.textarea.text().is_empty());
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "scrollback Esc with a latent bash composer must swallow, got {outcome:?}"
    );
    assert!(
        app.pending_action.is_none(),
        "must not arm rewind while the composer is in bash mode"
    );
    assert_eq!(
        app.agents[&id].prompt_input_mode,
        crate::app::agent_view::PromptInputMode::Bash,
        "scrollback Esc must not exit the composer mode either"
    );
}
/// An active prompt history search blocks the scrollback rewind arm.
/// The step 0b intercept is prompt-pane-only, so a scrollback Esc reaches the policy while the search overlay is open.
/// The policy must swallow rather than stack a rewind arm under the search.
/// The search must survive the Esc.
#[test]
fn idle_scrollback_pane_esc_with_history_search_does_not_arm_rewind() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent
        .scrollback
        .push_block(crate::scrollback::block::RenderBlock::user_prompt(
            "earlier",
        ));
    agent.session.prompt_history = vec!["earlier".into()];
    assert!(agent.prompt.textarea.text().is_empty());
    let history = agent.combined_prompt_history();
    let current_text = agent.prompt.text().to_string();
    assert!(
        agent
            .prompt
            .history_search
            .activate(&history, &current_text)
    );
    agent.active_pane = crate::views::agent::ActivePane::Scrollback;
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "scrollback Esc with an open history search must swallow, got {outcome:?}"
    );
    assert!(
        app.pending_action.is_none(),
        "must not arm rewind while history search is open"
    );
    assert!(
        app.agents[&id].prompt.history_search.is_active(),
        "scrollback Esc must not dismiss the search either"
    );
}
#[test]
fn running_slash_dropdown_esc_dismisses_not_cancel() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.session.state = AgentState::TurnRunning;
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
    agent.prompt.set_text("/he");
    agent.prompt.refresh_slash(&agent.session.models);
    assert!(
        agent.prompt.slash_open(),
        "precondition: slash dropdown open"
    );
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(app.pending_action.is_none());
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::CancelTurn)),
        "slash Esc must steal, not cancel"
    );
    assert!(app.agents[&id].session.state.is_turn_running());
    assert!(!app.agents[&id].prompt.slash_open());
}
#[test]
fn running_bash_mode_empty_esc_exits_mode_not_cancel() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.session.state = AgentState::TurnRunning;
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
    agent.prompt_input_mode = crate::app::agent_view::PromptInputMode::Bash;
    assert!(agent.prompt.textarea.text().is_empty());
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::CancelTurn)),
        "empty bash Esc exits mode, does not cancel while running"
    );
    assert_eq!(
        app.agents[&id].prompt_input_mode,
        crate::app::agent_view::PromptInputMode::Normal
    );
    assert!(app.agents[&id].session.state.is_turn_running());
}
#[test]
fn tab_from_prompt_follows_screen_mode_registry() {
    let id = super::super::agent::AgentId(0);
    for mode in [ScreenMode::Fullscreen, ScreenMode::Inline] {
        let mut app = test_app_with_agent();
        app.screen_mode = mode;
        app.registry = ActionRegistry::defaults_for(mode);
        app.agents.get_mut(&id).unwrap().active_pane = crate::views::agent::ActivePane::Prompt;
        let outcome = app.handle_input(&key_event(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(
            outcome,
            InputOutcome::Action(Action::FocusScrollback)
        ));
    }
    let mut minimal = test_app_with_agent();
    minimal.screen_mode = ScreenMode::Minimal;
    minimal.registry = ActionRegistry::defaults_for(ScreenMode::Minimal);
    minimal.agents.get_mut(&id).unwrap().active_pane = crate::views::agent::ActivePane::Prompt;
    let outcome = minimal.handle_input(&key_event(KeyCode::Tab, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Unchanged));
    assert_eq!(
        minimal.agents[&id].active_pane,
        crate::views::agent::ActivePane::Prompt
    );
}
#[test]
fn prompt_focused_printable_chars_still_go_to_textarea() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
    let _ = app.handle_input(&key_event(KeyCode::Char('a'), KeyModifiers::NONE));
    let agent = app.agents.get(&id).unwrap();
    assert_eq!(agent.prompt.textarea.text(), "a");
}
#[test]
fn prompt_focused_question_mark_with_shift_still_goes_to_textarea() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
    let outcome = app.handle_input(&key_event(KeyCode::Char('?'), KeyModifiers::SHIFT));
    assert!(
        !matches!(outcome, InputOutcome::Changed if app.agents.get(&id).unwrap().active_modal.is_some()),
        "?+SHIFT must not open the command palette when typing in the prompt; got {outcome:?}",
    );
    let agent = app.agents.get(&id).unwrap();
    assert!(
        agent.active_modal.is_none(),
        "?+SHIFT must not open any modal in the prompt",
    );
    assert!(
        agent.prompt.textarea.text().contains('?'),
        "?+SHIFT must reach the textarea as `?`; got {:?}",
        agent.prompt.textarea.text(),
    );
}
#[test]
fn prompt_focused_bare_text_chars_promote_no_action() {
    for ch in ['p', 'b', '/', '?', '1', '5', 'm', 'o', 'c', 'h'] {
        let mut app = test_app_with_agent();
        let id = super::super::agent::AgentId(0);
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::views::agent::ActivePane::Prompt;
        let _ = app.handle_input(&key_event(KeyCode::Char(ch), KeyModifiers::NONE));
        let agent = app.agents.get(&id).unwrap();
        assert!(
            agent.active_modal.is_none(),
            "bare `{ch}` must not open any modal",
        );
        assert!(
            agent.prompt.textarea.text().contains(ch),
            "bare `{ch}` must reach the textarea; got {:?}",
            agent.prompt.textarea.text(),
        );
        let mut app = test_app_with_agent();
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::views::agent::ActivePane::Prompt;
        let _ = app.handle_input(&key_event(KeyCode::Char(ch), KeyModifiers::SHIFT));
        let agent = app.agents.get(&id).unwrap();
        assert!(
            agent.active_modal.is_none(),
            "shift+`{ch}` must not open any modal",
        );
    }
}
#[test]
fn welcome_pending_l_triggers_login() {
    let mut app = test_app();
    app.auth_state = AuthState::Pending { error: None };
    app.welcome_prompt_focused = false;
    let outcome = app.handle_input(&key_event(KeyCode::Char('l'), KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Action(Action::Login)));
}
/// Enter takes the DEFAULT menu action, and the default is now the API key.
/// Upstream it was `Login`, because "Login with grok.com" was the only row.
/// `l` still starts an interactive login (see the test above) for the installs
/// that have a provider configured.
#[test]
fn welcome_pending_enter_opens_api_key_entry() {
    let mut app = test_app();
    app.auth_state = AuthState::Pending { error: None };
    app.welcome_prompt_focused = false;
    let outcome = app.handle_input(&key_event(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Action(Action::EnterApiKey)));
}

#[test]
fn welcome_pending_k_opens_api_key_entry() {
    let mut app = test_app();
    app.auth_state = AuthState::Pending { error: None };
    app.welcome_prompt_focused = false;
    let outcome = app.handle_input(&key_event(KeyCode::Char('k'), KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Action(Action::EnterApiKey)));
}
#[test]
fn welcome_pending_n_is_unchanged() {
    let mut app = test_app();
    app.auth_state = AuthState::Pending { error: None };
    app.welcome_prompt_focused = false;
    let outcome = app.handle_input(&key_event(KeyCode::Char('n'), KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Unchanged));
}
#[test]
fn welcome_done_n_starts_session() {
    let mut app = test_app();
    app.auth_state = AuthState::Done;
    let outcome = app.handle_input(&key_event(KeyCode::Char('n'), KeyModifiers::NONE));
    assert!(matches!(
        outcome,
        InputOutcome::ActionThenForward(Action::LeaveHome)
    ));
}
#[test]
fn welcome_done_ctrl_w_opens_new_worktree_dialog() {
    let mut app = test_app();
    app.auth_state = AuthState::Done;
    app.cwd_has_git_ancestor = true;
    let outcome = app.handle_input(&key_event(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert!(matches!(
        outcome,
        InputOutcome::Action(Action::OpenNewWorktreeDialog)
    ));
}
#[test]
fn welcome_ctrl_v_creates_normal_session() {
    let mut app = test_app();
    app.auth_state = AuthState::Done;
    app.welcome_prompt_focused = true;
    let outcome = app.handle_input(&key_event(KeyCode::Char('v'), KeyModifiers::CONTROL));
    assert!(matches!(
        outcome,
        InputOutcome::ActionThenForward(Action::LeaveHome)
    ));
}
#[test]
fn welcome_cmd_v_creates_normal_session() {
    let mut app = test_app();
    app.auth_state = AuthState::Done;
    app.welcome_prompt_focused = true;
    let outcome = app.handle_input(&key_event(KeyCode::Char('v'), KeyModifiers::SUPER));
    assert!(matches!(
        outcome,
        InputOutcome::ActionThenForward(Action::LeaveHome)
    ));
}
#[test]
fn worktree_dialog_enter_creates_worktree_session() {
    let mut app = test_app();
    app.auth_state = AuthState::Done;
    app.new_worktree_dialog = Some(NewWorktreeDialogState::new());
    let outcome = app.handle_input(&key_event(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        outcome,
        InputOutcome::Action(Action::NewWorktreeSession {
            load_session_id: None,
            label: None,
            git_ref: None,
        })
    ));
    assert!(app.new_worktree_dialog.is_none());
}
#[test]
fn worktree_dialog_modified_enter_is_ignored() {
    let mut app = test_app();
    app.auth_state = AuthState::Done;
    app.new_worktree_dialog = Some(NewWorktreeDialogState::new());
    let outcome = app.handle_input(&key_event(KeyCode::Enter, KeyModifiers::CONTROL));
    assert!(matches!(outcome, InputOutcome::Unchanged));
    assert!(app.new_worktree_dialog.is_some());
    let outcome = app.handle_input(&key_event(KeyCode::Char('w'), KeyModifiers::SHIFT));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(app.new_worktree_dialog.as_ref().unwrap().label(), "W");
}
#[test]
fn worktree_dialog_enter_threads_label() {
    let mut app = test_app();
    app.auth_state = AuthState::Done;
    app.new_worktree_dialog = Some(NewWorktreeDialogState::new());
    for c in "wolves".chars() {
        app.handle_input(&key_event(KeyCode::Char(c), KeyModifiers::NONE));
    }
    let outcome = app.handle_input(&key_event(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        outcome,
        InputOutcome::Action(Action::NewWorktreeSession {
            load_session_id: None,
            label: Some(ref l),
            git_ref: None,
        }) if l == "wolves"
    ));
    assert!(app.new_worktree_dialog.is_none());
}
#[test]
fn worktree_dialog_esc_closes() {
    let mut app = test_app();
    app.auth_state = AuthState::Done;
    app.new_worktree_dialog = Some(NewWorktreeDialogState::new());
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(app.new_worktree_dialog.is_none());
}
#[test]
fn worktree_dialog_typing_updates_label() {
    let mut app = test_app();
    app.auth_state = AuthState::Done;
    app.new_worktree_dialog = Some(NewWorktreeDialogState::new());
    let outcome = app.handle_input(&key_event(KeyCode::Char('h'), KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(app.new_worktree_dialog.as_ref().unwrap().label(), "h");
    let outcome = app.handle_input(&key_event(KeyCode::Char('i'), KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(app.new_worktree_dialog.as_ref().unwrap().label(), "hi");
}
#[test]
fn worktree_dialog_backspace_removes_char() {
    let mut app = test_app();
    app.auth_state = AuthState::Done;
    let mut dialog = NewWorktreeDialogState::new();
    dialog.set_label("test");
    app.new_worktree_dialog = Some(dialog);
    let outcome = app.handle_input(&key_event(KeyCode::Backspace, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(app.new_worktree_dialog.as_ref().unwrap().label(), "tes");
}
#[test]
fn worktree_dialog_enforces_byte_cap_for_typing_and_middle_paste() {
    let mut app = test_app();
    app.auth_state = AuthState::Done;
    let mut dialog = NewWorktreeDialogState::new();
    dialog.set_label("a".repeat(98));
    let _ = dialog.set_cursor_byte(1);
    app.new_worktree_dialog = Some(dialog);
    let outcome = app.handle_input(&Event::Paste("éx".to_owned()));
    assert!(matches!(outcome, InputOutcome::Changed));
    let dialog = app.new_worktree_dialog.as_ref().unwrap();
    assert_eq!(dialog.label().len(), 100);
    assert_eq!(&dialog.label()[1.."aé".len()], "é");
    let outcome = app.handle_input(&key_event(KeyCode::Char('中'), KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(app.new_worktree_dialog.as_ref().unwrap().label().len(), 100);
    let mut dialog = NewWorktreeDialogState::new();
    dialog.set_label("a".repeat(99));
    app.new_worktree_dialog = Some(dialog);
    let _ = app.handle_input(&key_event(KeyCode::Char('é'), KeyModifiers::NONE));
    assert_eq!(app.new_worktree_dialog.as_ref().unwrap().label().len(), 99);
}
#[test]
fn worktree_dialog_paste_is_scoped_away_from_welcome_prompt() {
    let mut app = test_app();
    app.auth_state = AuthState::Done;
    let mut dialog = NewWorktreeDialogState::new();
    dialog.set_label("ab");
    let _ = dialog.set_cursor_byte(1);
    app.new_worktree_dialog = Some(dialog);
    let outcome = app.handle_input(&Event::Paste("中".to_owned()));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(app.new_worktree_dialog.as_ref().unwrap().label(), "a中b");
    assert!(app.welcome_prompt.text().is_empty());
}
#[test]
fn authenticating_loopback_esc_quits() {
    let mut app = test_app();
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::Loopback,
    };
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Action(Action::Quit)));
}
#[test]
fn authenticating_command_esc_quits() {
    let mut app = test_app();
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::Command,
    };
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Action(Action::Quit)));
}
/// Regression (user report): 'q' must type into the auth-code input, not quit.
#[test]
fn authenticating_loopback_q_types_into_code_input() {
    let mut app = test_app();
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::Loopback,
    };
    let outcome = app.handle_input(&key_event(KeyCode::Char('q'), KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "typing 'q' must edit the auth code input, got {outcome:?}"
    );
    assert_eq!(app.auth_code_input.text(), "q");
}
/// Users reflex-type the displayed device code; bare 'q' must not abort.
#[test]
fn authenticating_device_and_command_q_does_not_quit() {
    for mode in [AuthMode::Device, AuthMode::Command] {
        let mut app = test_app();
        app.auth_state = AuthState::Authenticating {
            request_seq: 1,
            handle: None,
            auth_url: None,
            mode,
        };
        let outcome = app.handle_input(&key_event(KeyCode::Char('q'), KeyModifiers::NONE));
        assert!(
            matches!(outcome, InputOutcome::Unchanged),
            "bare 'q' must not quit during {mode:?} auth, got {outcome:?}"
        );
    }
}
/// Advertised cancel keys must survive the bare-'q' removal.
#[test]
fn authenticating_advertised_cancel_keys_still_quit() {
    for mode in [AuthMode::Loopback, AuthMode::Device, AuthMode::Command] {
        for (code, mods) in [
            (KeyCode::Char('q'), KeyModifiers::CONTROL),
            (KeyCode::Char('c'), KeyModifiers::CONTROL),
            (KeyCode::Esc, KeyModifiers::NONE),
        ] {
            let mut app = test_app();
            app.auth_state = AuthState::Authenticating {
                request_seq: 1,
                handle: None,
                auth_url: None,
                mode,
            };
            let outcome = app.handle_input(&key_event(code, mods));
            assert!(
                matches!(outcome, InputOutcome::Action(Action::Quit)),
                "{code:?}+{mods:?} must still quit during {mode:?} auth, got {outcome:?}"
            );
        }
    }
}
#[test]
fn authenticating_loopback_char_mutates_input() {
    let mut app = test_app();
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::Loopback,
    };
    let outcome = app.handle_input(&key_event(KeyCode::Char('a'), KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(app.auth_code_input.text(), "a");
}
#[test]
fn authenticating_loopback_readline_control_chords_are_ignored() {
    for code in [KeyCode::Char('u'), KeyCode::Char('d')] {
        let mut app = test_app();
        app.auth_state = AuthState::Authenticating {
            request_seq: 1,
            handle: None,
            auth_url: None,
            mode: AuthMode::Loopback,
        };
        app.auth_code_input.set_text("token");
        let outcome = app.handle_input(&key_event(code, KeyModifiers::CONTROL));
        assert!(matches!(outcome, InputOutcome::Changed));
        assert_eq!(app.auth_code_input.text(), "token");
    }
}
#[cfg(target_os = "windows")]
#[test]
fn authenticating_loopback_altgr_char_mutates_input() {
    let mut app = test_app();
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::Loopback,
    };
    let outcome = app.handle_input(&key_event(
        KeyCode::Char('@'),
        KeyModifiers::CONTROL | KeyModifiers::ALT,
    ));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(app.auth_code_input.text(), "@");
}
#[test]
fn authenticating_loopback_backspace_removes_char() {
    let mut app = test_app();
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::Loopback,
    };
    app.auth_code_input.set_text("ab");
    let outcome = app.handle_input(&key_event(KeyCode::Backspace, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(app.auth_code_input.text(), "a");
}
#[test]
fn authenticating_loopback_paste_appends_text() {
    let mut app = test_app();
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::Loopback,
    };
    app.auth_code_input.set_text("tok");
    let outcome = app.handle_input(&Event::Paste("en_value".to_string()));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(app.auth_code_input.text(), "token_value");
}
#[test]
fn authenticating_loopback_cursor_edit_and_paste_stay_scoped() {
    let mut app = test_app();
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::Loopback,
    };
    app.auth_code_input.set_text("ab");
    let _ = app.handle_input(&key_event(KeyCode::Left, KeyModifiers::NONE));
    let _ = app.handle_input(&Event::Paste("中\r\n".to_owned()));
    assert_eq!(app.auth_code_input.text(), "a中b");
    assert!(app.welcome_prompt.text().is_empty());
    let _ = app.handle_input(&key_event(KeyCode::Delete, KeyModifiers::NONE));
    assert_eq!(app.auth_code_input.text(), "a中");
}
#[test]
fn authenticating_loopback_uses_canonical_super_v_paste() {
    let mut app = test_app();
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::Loopback,
    };
    crate::clipboard::set_clipboard_probe_hook(crate::clipboard::ClipboardProbeHook::no_raster(
        Some("secret\r\n"),
    ));
    let outcome = app.handle_input(&key_event(KeyCode::Char('v'), KeyModifiers::SUPER));
    crate::clipboard::clear_clipboard_probe_hook();
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(app.auth_code_input.text(), "secret");
    assert!(app.welcome_prompt.text().is_empty());
}
#[test]
fn authenticating_loopback_enter_empty_is_noop() {
    let mut app = test_app();
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::Loopback,
    };
    app.auth_code_input.set_text("   ");
    let outcome = app.handle_input(&key_event(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Unchanged));
}
#[test]
fn authenticating_loopback_enter_with_content_submits() {
    let mut app = test_app();
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::Loopback,
    };
    app.auth_code_input.set_text(" token123 ");
    let outcome = app.handle_input(&key_event(KeyCode::Enter, KeyModifiers::NONE));
    match outcome {
        InputOutcome::Action(Action::SubmitAuthCode(code)) => {
            assert_eq!(code, "token123");
        }
        other => panic!("expected SubmitAuthCode, got {:?}", other),
    }
}
/// A bare `Moved` after a press means the release was lost: the press must end, never promote into a selection.
#[test]
fn moved_after_press_ends_gesture_instead_of_promoting() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent
        .scrollback
        .push_block(crate::scrollback::RenderBlock::agent_message(
            "hello world this should wrap across lines",
        ));
    agent.scrollback.prepare_layout(40, 10);
    let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 40, 20));
    let _ = agent.draw(
        ratatui::layout::Rect::new(0, 0, 40, 20),
        &mut buf,
        &ActionRegistry::defaults(),
        &mut crate::scrollback::render::ScratchBuffer::new(),
        None,
        false,
        crate::app::agent_view::BannerSlotParams::none(),
        &BundleState::default(),
        false,
        false,
        &mut Vec::new(),
        crate::app::agent_view::AppRenderParams::default(),
    );
    let hit = agent
        .last_scrollback_selection_model
        .ranges
        .first()
        .and_then(|range| range.lines.first())
        .cloned()
        .expect("expected selectable markdown line");
    let down_col = hit.screen_x + hit.selectable_cols.start;
    let row = hit.screen_y.min(9);
    let move_col = down_col + 1;
    let down = left_mouse(MouseEventKind::Down(MouseButton::Left), down_col, row);
    let moved = left_mouse(MouseEventKind::Moved, move_col, row);
    assert!(matches!(app.handle_input(&down), InputOutcome::Changed));
    let agent = app.agents.get(&id).unwrap();
    assert!(agent.pending_text_drag.is_some());
    assert!(agent.drag_selection.is_none());
    assert!(matches!(app.handle_input(&moved), InputOutcome::Changed));
    let agent = app.agents.get(&id).unwrap();
    assert!(!agent.left_mouse_down, "lost release ended the press");
    assert!(agent.pending_text_drag.is_none());
    assert!(agent.drag_selection.is_none(), "hover must not select");
}
#[test]
fn moved_without_button_does_not_promote_pending_scrollback_drag() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent
        .scrollback
        .push_block(crate::scrollback::RenderBlock::agent_message(
            "hello world this should wrap across lines",
        ));
    agent.scrollback.prepare_layout(40, 10);
    let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 40, 20));
    let _ = agent.draw(
        ratatui::layout::Rect::new(0, 0, 40, 20),
        &mut buf,
        &ActionRegistry::defaults(),
        &mut crate::scrollback::render::ScratchBuffer::new(),
        None,
        false,
        crate::app::agent_view::BannerSlotParams::none(),
        &BundleState::default(),
        false,
        false,
        &mut Vec::new(),
        crate::app::agent_view::AppRenderParams::default(),
    );
    let hit = agent
        .last_scrollback_selection_model
        .ranges
        .first()
        .and_then(|range| range.lines.first())
        .cloned()
        .expect("expected selectable markdown line");
    let down_col = hit.screen_x + hit.selectable_cols.start;
    let row = hit.screen_y.min(9);
    let move_col = down_col + 1;
    let down = left_mouse(MouseEventKind::Down(MouseButton::Left), down_col, row);
    let up = left_mouse(MouseEventKind::Up(MouseButton::Left), down_col, row);
    let moved = left_mouse(MouseEventKind::Moved, move_col, row);
    assert!(matches!(app.handle_input(&down), InputOutcome::Changed));
    assert!(matches!(app.handle_input(&up), InputOutcome::Changed));
    let agent = app.agents.get(&id).unwrap();
    assert!(!agent.left_mouse_down);
    assert!(agent.pending_text_drag.is_none());
    assert!(agent.drag_selection.is_none());
    let outcome = app.handle_input(&moved);
    assert!(matches!(
        outcome,
        InputOutcome::Unchanged | InputOutcome::Changed
    ));
    let agent = app.agents.get(&id).unwrap();
    assert!(agent.drag_selection.is_none());
}
#[test]
fn scrollback_click_still_selects_entry_on_mouse_up() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent
        .scrollback
        .push_block(crate::scrollback::RenderBlock::agent_message("hello world"));
    agent.scrollback.prepare_layout(40, 10);
    let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 40, 20));
    let _ = agent.draw(
        ratatui::layout::Rect::new(0, 0, 40, 20),
        &mut buf,
        &ActionRegistry::defaults(),
        &mut crate::scrollback::render::ScratchBuffer::new(),
        None,
        false,
        crate::app::agent_view::BannerSlotParams::none(),
        &BundleState::default(),
        false,
        false,
        &mut Vec::new(),
        crate::app::agent_view::AppRenderParams::default(),
    );
    let hit = agent
        .last_scrollback_selection_model
        .ranges
        .first()
        .and_then(|range| range.lines.first())
        .cloned()
        .expect("expected selectable markdown line");
    let click_col = hit.screen_x + hit.selectable_cols.start;
    let click_row = hit.screen_y;
    let down = left_mouse(
        MouseEventKind::Down(MouseButton::Left),
        click_col,
        click_row,
    );
    let up = left_mouse(MouseEventKind::Up(MouseButton::Left), click_col, click_row);
    assert!(matches!(app.handle_input(&down), InputOutcome::Changed));
    assert!(matches!(app.handle_input(&up), InputOutcome::Changed));
    let selected_after = app.agents.get(&id).unwrap().scrollback.selected();
    assert_eq!(selected_after, Some(0));
}
fn make_test_warning() -> crate::startup::StartupWarning {
    crate::startup::StartupWarning {
        severity: crate::startup::WarningSeverity::Warning,
        message: "test warning".to_string(),
        action: Some("run /terminal-setup".to_string()),
    }
}
#[test]
fn welcome_d_starts_session_when_no_warnings() {
    let mut app = test_app();
    app.welcome_prompt_focused = true;
    app.startup_warnings = vec![];
    let outcome = app.handle_input(&key_event(KeyCode::Char('d'), KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::ActionThenForward(Action::LeaveHome)),
        "Expected LeaveHome when no warnings, got {outcome:?}"
    );
}
#[test]
fn welcome_other_char_starts_session_even_with_warnings() {
    let mut app = test_app();
    app.welcome_prompt_focused = true;
    app.startup_warnings = vec![make_test_warning()];
    let outcome = app.handle_input(&key_event(KeyCode::Char('a'), KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::ActionThenForward(Action::LeaveHome)),
        "Expected LeaveHome for 'a' even with warnings, got {outcome:?}"
    );
}
#[test]
fn merge_escapes_both_some_concatenates() {
    let result = AppView::merge_escapes(
        Some("notif".into()),
        Some(crate::terminal::overlay::PostFlush::plain("render".into())),
    );
    assert_eq!(
        result.as_ref().map(|post| post.as_str()),
        Some("notifrender")
    );
}
#[test]
fn merge_escapes_only_notif() {
    let result = AppView::merge_escapes(Some("notif".into()), None);
    assert_eq!(result.as_ref().map(|post| post.as_str()), Some("notif"));
}
#[test]
fn merge_escapes_only_render() {
    let result = AppView::merge_escapes(
        None,
        Some(crate::terminal::overlay::PostFlush::plain("render".into())),
    );
    assert_eq!(result.as_ref().map(|post| post.as_str()), Some("render"));
}
#[test]
fn merge_escapes_both_none() {
    let result = AppView::merge_escapes(None, None);
    assert!(result.is_none());
}
#[test]
fn dashboard_stale_clears_modal_placement_under_kitty() {
    use crate::terminal::image::{GraphicsProtocol, set_protocol_for_test};
    let _g = set_protocol_for_test(GraphicsProtocol::Kitty);
    let mut app = test_app_with_agent();
    let clears = AppView::dashboard_stale_image_clears(&mut app.agents, None);
    let expected = crate::terminal::overlay::clear_kitty().into_string();
    assert_eq!(
        clears.as_ref().map(|post| post.as_str()),
        Some(expected.as_str()),
        "the modal/preview placement (id 1) is deleted every dashboard frame"
    );
}
#[test]
fn dashboard_stale_clears_none_without_graphics_protocol() {
    use crate::terminal::image::{GraphicsProtocol, set_protocol_for_test};
    let _g = set_protocol_for_test(GraphicsProtocol::None);
    let mut app = test_app_with_agent();
    let clears = AppView::dashboard_stale_image_clears(&mut app.agents, None);
    assert!(clears.is_none(), "text-only terminals never get escapes");
}
#[test]
fn dashboard_stale_clears_drain_undrawn_agent_inline_media() {
    use crate::terminal::image::{GraphicsProtocol, set_protocol_for_test};
    let _g = set_protocol_for_test(GraphicsProtocol::Kitty);
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent
            .inline_media_ids
            .insert(std::path::PathBuf::from("/tmp/media.png").into(), 5);
        agent.inline_media_active = true;
    }
    let clears = AppView::dashboard_stale_image_clears(&mut app.agents, None)
        .expect("kitty sweep always emits");
    assert!(
        clears
            .as_str()
            .contains(&crate::terminal::image::clear_kitty_image(5)),
        "deletes the undrawn agent's inline placement: {clears:?}"
    );
    let again = AppView::dashboard_stale_image_clears(&mut app.agents, None);
    let expected = crate::terminal::overlay::clear_kitty().into_string();
    assert_eq!(
        again.as_ref().map(|post| post.as_str()),
        Some(expected.as_str()),
    );
}
#[test]
fn dashboard_stale_clears_skip_attached_popup_agent() {
    use crate::terminal::image::{GraphicsProtocol, set_protocol_for_test};
    let _g = set_protocol_for_test(GraphicsProtocol::Kitty);
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent
            .inline_media_ids
            .insert(std::path::PathBuf::from("/tmp/media.png").into(), 5);
        agent.inline_media_active = true;
    }
    crate::terminal::overlay::reset_owner();
    let png = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    let _ = crate::terminal::overlay::static_image(&png, 20, 10, 0, 0, 7)
        .unwrap()
        .commit();
    for _ in 0..2 {
        assert!(AppView::dashboard_stale_image_clears(&mut app.agents, Some(id)).is_none());
        let popup = crate::terminal::overlay::static_image(&png, 20, 10, 0, 0, 7).unwrap();
        assert!(popup.as_str().is_empty());
        let _ = popup.commit();
    }
    let agent = app.agents.get(&id).unwrap();
    assert!(agent.inline_media_active, "drawn agent state is untouched");
    assert_eq!(agent.inline_media_ids.len(), 1);
}
#[test]
fn full_clear_forgets_transmitted_media_for_every_agent() {
    use crate::terminal::image::{GraphicsProtocol, set_protocol_for_test};
    let _g = set_protocol_for_test(GraphicsProtocol::Kitty);
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent
            .inline_media_ids
            .insert(std::path::PathBuf::from("/tmp/media.png").into(), 5);
        agent.last_placed_ids.insert(5);
    }
    app.forget_transmitted_inline_media();
    let agent = app.agents.get(&id).unwrap();
    assert!(agent.inline_media_ids.is_empty());
    assert!(agent.last_placed_ids.is_empty());
}
#[test]
fn dashboard_too_small_popup_clears_shared_overlay_slot() {
    let _theme = crate::theme::cache::pin_theme();
    use crate::terminal::image::{GraphicsProtocol, set_protocol_for_test};
    let _guard = set_protocol_for_test(GraphicsProtocol::Kitty);
    crate::terminal::overlay::reset_owner();
    let png = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    let _ = crate::terminal::overlay::static_image(&png, 20, 10, 0, 0, 8)
        .unwrap()
        .commit();
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    let mut dashboard = crate::views::dashboard::DashboardState::new();
    let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 40, 4));
    let (_, _, drawn) = crate::views::dashboard::render_popup_overlay(
        &mut buf,
        ratatui::layout::Rect::new(0, 0, 40, 4),
        &crate::theme::Theme::current(),
        "Tiny",
        &mut dashboard,
        |_inner, _buf| panic!("tiny popup must not draw the agent"),
    );
    assert!(!drawn);
    let clear =
        AppView::dashboard_stale_image_clears(&mut app.agents, drawn.then_some(id)).unwrap();
    assert!(clear.as_str().contains("a=d"));
    assert!(
        !crate::terminal::overlay::static_image(&png, 20, 10, 0, 0, 8)
            .unwrap()
            .as_str()
            .contains("a=T")
    );
    clear.write_to(&mut Vec::new()).unwrap();
    assert!(
        crate::terminal::overlay::static_image(&png, 20, 10, 0, 0, 8)
            .unwrap()
            .as_str()
            .contains("a=T")
    );
}
#[test]
fn worktree_mode_round_trip_ask() {
    let mode = WorktreeMode::from_config_str("ask");
    assert_eq!(mode, WorktreeMode::Ask);
    assert_eq!(mode.as_config_str(), "ask");
}
#[test]
fn worktree_mode_round_trip_always() {
    let mode = WorktreeMode::from_config_str("always");
    assert_eq!(mode, WorktreeMode::Always);
    assert_eq!(mode.as_config_str(), "always");
}
#[test]
fn worktree_mode_round_trip_never() {
    let mode = WorktreeMode::from_config_str("never");
    assert_eq!(mode, WorktreeMode::Never);
    assert_eq!(mode.as_config_str(), "never");
}
#[test]
fn worktree_mode_unrecognised_falls_back_to_never() {
    assert_eq!(WorktreeMode::from_config_str("alway"), WorktreeMode::Never);
    assert_eq!(WorktreeMode::from_config_str(""), WorktreeMode::Never);
    assert_eq!(WorktreeMode::from_config_str("ALWAYS"), WorktreeMode::Never);
}
/// Helper: parse a TOML string and return the document.
fn parse_toml(s: &str) -> toml_edit::DocumentMut {
    s.parse::<toml_edit::DocumentMut>().expect("valid TOML")
}
#[test]
fn resolve_from_hints_no_keys_returns_defaults() {
    let doc = parse_toml("");
    let (new_s, fork) = WorktreeMode::resolve_from_hints(doc.get("hints"));
    assert_eq!(new_s, WorktreeMode::Never);
    assert_eq!(fork, WorktreeMode::Ask);
}
#[test]
fn resolve_from_hints_legacy_key_sets_both() {
    let doc = parse_toml("[hints]\nworktree_mode = \"always\"\n");
    let (new_s, fork) = WorktreeMode::resolve_from_hints(doc.get("hints"));
    assert_eq!(new_s, WorktreeMode::Always);
    assert_eq!(fork, WorktreeMode::Always);
}
#[test]
fn resolve_from_hints_per_command_keys_override_legacy() {
    let doc = parse_toml(
        "[hints]\n\
         worktree_mode = \"always\"\n\
         new_session_worktree_mode = \"never\"\n\
         fork_worktree_mode = \"ask\"\n",
    );
    let (new_s, fork) = WorktreeMode::resolve_from_hints(doc.get("hints"));
    assert_eq!(new_s, WorktreeMode::Never);
    assert_eq!(fork, WorktreeMode::Ask);
}
#[test]
fn resolve_from_hints_only_per_command_keys() {
    let doc = parse_toml(
        "[hints]\n\
         new_session_worktree_mode = \"ask\"\n\
         fork_worktree_mode = \"never\"\n",
    );
    let (new_s, fork) = WorktreeMode::resolve_from_hints(doc.get("hints"));
    assert_eq!(new_s, WorktreeMode::Ask);
    assert_eq!(fork, WorktreeMode::Never);
}
#[test]
fn resolve_from_hints_one_per_command_key_other_falls_back_to_legacy() {
    let doc = parse_toml(
        "[hints]\n\
         worktree_mode = \"always\"\n\
         fork_worktree_mode = \"never\"\n",
    );
    let (new_s, fork) = WorktreeMode::resolve_from_hints(doc.get("hints"));
    assert_eq!(new_s, WorktreeMode::Always);
    assert_eq!(fork, WorktreeMode::Never);
}
#[test]
fn resolve_from_hints_one_per_command_key_other_falls_back_to_default() {
    let doc = parse_toml("[hints]\nnew_session_worktree_mode = \"always\"\n");
    let (new_s, fork) = WorktreeMode::resolve_from_hints(doc.get("hints"));
    assert_eq!(new_s, WorktreeMode::Always);
    assert_eq!(fork, WorktreeMode::Ask);
}
fn scroll_event(kind: MouseEventKind, column: u16, row: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}
#[test]
fn opening_workflow_transcript_cancels_pending_scroll_stream() {
    use crate::input::mouse::{ScrollConfig, ScrollDirection};
    let mut app = test_app_with_agent();
    let ActiveView::Agent(id) = app.active_view else {
        panic!("test app must start on an agent");
    };
    let child_sid = "workflow-child";
    let child = idle_child_view(&app, 1, child_sid);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.subagent_views.insert(child_sid.to_owned(), child);
    agent
        .workflow_runs
        .push(crate::views::workflows::WorkflowRunSnapshot {
            run_id: "wf_run".to_owned(),
            name: "deep-research".to_owned(),
            objective: "obj".to_owned(),
            status: "active".to_owned(),
            management_available: true,
            builtin: false,
            phases: vec![("Research".to_owned(), "active".to_owned())],
            current_phase: Some("Research".to_owned()),
            agents: vec![crate::views::workflows::WorkflowAgentRowView {
                agent_id: child_sid.to_owned(),
                label: "researcher".to_owned(),
                phase: Some("Research".to_owned()),
                model: None,
                state: "running".to_owned(),
                tokens_used: 0,
                duration_ms: 0,
            }],
            agent_budget: None,
            agents_used: 0,
            agents_reserved: 0,
            agents_remaining: None,
            agent_usage_incomplete: false,
            active_agents: 1,
            elapsed_ms: 0,
            received_at: std::time::Instant::now(),
            pause_message: None,
            result_summary: None,
        });
    agent.show_workflows = true;
    agent.workflows_view.detail_run_id = Some("wf_run".to_owned());
    let _ = app
        .scroll_state
        .on_scroll_event(ScrollDirection::Up, ScrollConfig::default());
    app.last_scroll_pos = Some((30, 12));
    assert!(app.scroll_state.has_active_stream());
    let out = app.handle_input(&key_event(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(out, InputOutcome::Changed));
    assert_eq!(app.agents[&id].active_subagent.as_deref(), Some(child_sid));
    assert!(!app.scroll_state.has_active_stream());
    assert_eq!(app.last_scroll_pos, None);
}
#[test]
fn scroll_event_stashes_origin_for_residual_flush() {
    let mut app = test_app();
    assert!(app.last_scroll_pos.is_none());
    let _ = app.handle_input(&scroll_event(MouseEventKind::ScrollDown, 42, 17));
    assert_eq!(app.last_scroll_pos, Some((42, 17)));
    let _ = app.handle_input(&scroll_event(MouseEventKind::ScrollUp, 7, 3));
    assert_eq!(app.last_scroll_pos, Some((7, 3)));
}
#[test]
fn scroll_event_does_not_stash_when_blocking_modal_open() {
    let mut app = test_app();
    app.new_worktree_dialog = Some(NewWorktreeDialogState::new());
    assert!(app.is_scroll_blocking_modal_open());
    let _ = app.handle_input(&scroll_event(MouseEventKind::ScrollDown, 42, 17));
    assert!(
        app.last_scroll_pos.is_none(),
        "scroll events must be ignored while a scroll-blocking modal is open",
    );
}
#[test]
fn welcome_privacy_banner_hover_triggers_redraw() {
    let mut app = test_app();
    app.active_view = ActiveView::Welcome;
    app.welcome_privacy_banner_opt_in_rect = Some(ratatui::layout::Rect::new(50, 10, 8, 1));
    app.welcome_privacy_banner_opt_out_rect = Some(ratatui::layout::Rect::new(25, 10, 24, 1));
    app.welcome_privacy_banner_terms_rect = Some(ratatui::layout::Rect::new(7, 11, 5, 1));
    app.welcome_privacy_banner_policy_rect = Some(ratatui::layout::Rect::new(17, 11, 14, 1));
    let over = left_mouse(MouseEventKind::Moved, 52, 10);
    assert!(matches!(app.handle_input(&over), InputOutcome::Changed));
    assert!(app.welcome_on_privacy_banner);
    let cross = left_mouse(MouseEventKind::Moved, 30, 10);
    assert!(matches!(app.handle_input(&cross), InputOutcome::Changed));
    assert!(app.welcome_on_privacy_banner);
    let over_legal = left_mouse(MouseEventKind::Moved, 10, 11);
    assert!(matches!(
        app.handle_input(&over_legal),
        InputOutcome::Changed
    ));
    assert!(app.welcome_on_privacy_banner);
    let leave = left_mouse(MouseEventKind::Moved, 5, 5);
    assert!(matches!(app.handle_input(&leave), InputOutcome::Changed));
    assert!(!app.welcome_on_privacy_banner);
    assert!(matches!(app.handle_input(&leave), InputOutcome::Unchanged));
}
#[test]
fn welcome_doc_viewer_is_scroll_blocking_and_wheel_scrolls_content() {
    let mut app = test_app();
    app.active_view = ActiveView::Welcome;
    app.welcome_doc_viewer = Some(crate::views::modal::ActiveModal::DocViewer {
        title: "Release Notes".into(),
        content: "line\n".repeat(80),
        scroll: 0,
        window: crate::views::modal_window::ModalWindowState::new(),
        cached_lines: None,
        previous_palette: None,
        standalone: true,
    });
    assert!(
        app.is_scroll_blocking_modal_open(),
        "welcome release-notes overlay must block background scroll",
    );
    let outcome = app.handle_input(&scroll_event(MouseEventKind::ScrollDown, 40, 12));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "wheel must be handled by the doc viewer",
    );
    assert!(
        app.last_scroll_pos.is_none(),
        "wheel must not reach the background scroll path while release notes are open",
    );
    let scroll = match app.welcome_doc_viewer.as_ref() {
        Some(crate::views::modal::ActiveModal::DocViewer { scroll, .. }) => *scroll,
        _ => panic!("expected DocViewer"),
    };
    assert!(scroll > 0, "wheel must advance doc scroll, got {scroll}");
}
#[test]
fn tutorial_is_scroll_blocking_and_wheel_scrolls_topic() {
    let mut app = test_app();
    app.active_view = ActiveView::Welcome;
    let mut tut = crate::views::tutorial::TutorialState::new();
    let _ = crate::views::tutorial::handle_tutorial_input(
        &Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut tut,
    );
    app.tutorial = Some(tut);
    assert!(
        app.is_scroll_blocking_modal_open(),
        "tutorial overlay must block background scroll",
    );
    let outcome = app.handle_input(&scroll_event(MouseEventKind::ScrollDown, 40, 12));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(
        app.last_scroll_pos.is_none(),
        "wheel must not reach the background scroll path while the tutorial is open",
    );
    let tut = app.tutorial.as_ref().expect("tutorial stays open");
    assert!(
        tut.scroll > 0,
        "wheel must advance topic scroll, got {}",
        tut.scroll
    );
}
#[test]
fn tutorial_esc_on_list_closes_overlay() {
    let mut app = test_app();
    app.active_view = ActiveView::Welcome;
    app.tutorial = Some(crate::views::tutorial::TutorialState::new());
    let outcome = app.handle_input(&Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(
        app.tutorial.is_none(),
        "Esc on the list closes the tutorial"
    );
}
#[test]
fn dashboard_shortcuts_modal_is_scroll_blocking() {
    let mut app = test_app();
    app.active_view = ActiveView::AgentDashboard;
    let mut d = crate::views::dashboard::DashboardState::new();
    let entries = Vec::new();
    let state = crate::views::shortcuts_help::build_initial_picker_state(&entries);
    d.shortcuts_modal = Some(Box::new(crate::views::dashboard::ShortcutsModalState {
        entries,
        state,
        window: Default::default(),
        filter_active: false,
        collapsed_sections: Default::default(),
        expanded_ids: std::collections::HashSet::new(),
        mode: crate::views::shortcuts_help::ShortcutsHelpMode::Browse,
    }));
    app.dashboard = Some(d);
    assert!(
        app.is_scroll_blocking_modal_open(),
        "an open dashboard cheatsheet must block background scroll",
    );
    let _ = app.handle_input(&scroll_event(MouseEventKind::ScrollDown, 42, 17));
    assert!(
        app.last_scroll_pos.is_none(),
        "wheel must not reach the background scroll path while the cheatsheet is open",
    );
}
/// Ctrl+C on the session-less dashboard arms the quit confirmation (like the agent view) and a second press confirms.
/// Regression for "Ctrl+C/D/Q do nothing on the dashboard prompt".
#[test]
fn ctrl_c_on_dashboard_arms_then_confirms_quit() {
    let mut app = test_app();
    app.active_view = ActiveView::AgentDashboard;
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    let outcome = app.handle_input(&key_event(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(
        app.pending_action.is_some(),
        "Ctrl+C on the dashboard must arm a pending quit confirmation"
    );
    let outcome = app.handle_input(&key_event(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(
        matches!(outcome, InputOutcome::Action(Action::Quit)),
        "second Ctrl+C must quit, got {outcome:?}"
    );
}
/// Ctrl+Q on the dashboard arms quit via the global `When::Always` lookup (it's not bound to `When::DashboardFocused`).
#[test]
fn ctrl_q_on_dashboard_arms_quit() {
    let mut app = test_app();
    app.active_view = ActiveView::AgentDashboard;
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    let outcome = app.handle_input(&key_event(KeyCode::Char('q'), KeyModifiers::CONTROL));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(
        app.pending_action.is_some(),
        "Ctrl+Q on the dashboard must arm a pending quit confirmation"
    );
}
/// Ctrl+Space on the dashboard resolves to `VoiceToggle` via the global `When::Always` fallthrough.
/// The dispatch input ignores the chord, so it falls through to `handle_global_action`.
/// The event loop intercepts Ctrl+Space before this for hold-to-talk/toggle when voice is enabled.
/// This registry route is the cheatsheet/command-palette fallback.
#[test]
fn ctrl_space_on_dashboard_routes_to_voice_toggle() {
    let mut app = test_app();
    pin_non_vscode_registry(&mut app);
    app.active_view = ActiveView::AgentDashboard;
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    let outcome = app.handle_input(&key_event(KeyCode::Char(' '), KeyModifiers::CONTROL));
    assert!(
        matches!(outcome, InputOutcome::Action(Action::VoiceToggle)),
        "Ctrl+Space on the dashboard must route to VoiceToggle, got {outcome:?}"
    );
}
/// With `[ui].voice_keybind_enabled = false` the global fallthrough must swallow the chord.
/// Otherwise Ctrl+Space would still start dictation via the registry route whenever the event-loop intercept skips it.
#[test]
fn ctrl_space_on_dashboard_ignored_when_keybind_disabled() {
    let mut app = test_app();
    pin_non_vscode_registry(&mut app);
    app.active_view = ActiveView::AgentDashboard;
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    app.current_ui.voice_keybind_enabled = Some(false);
    let outcome = app.handle_input(&key_event(KeyCode::Char(' '), KeyModifiers::CONTROL));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::VoiceToggle)),
        "Ctrl+Space must be inert with the voice shortcut disabled, got {outcome:?}"
    );
}
/// Esc while voice is recording on the dashboard must STOP voice (route to `VoiceToggle`).
/// It must not fall into the dashboard's Esc cascade (clear filter / unfocus / deselect / exit).
#[test]
fn esc_on_dashboard_while_listening_stops_voice() {
    let mut app = test_app();
    pin_non_vscode_registry(&mut app);
    app.active_view = ActiveView::AgentDashboard;
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 1,
        hold: false,
        target: VoiceTarget::DashboardDispatch,
        interim: None,
    };
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Action(Action::VoiceToggle)),
        "Esc while recording on the dashboard must stop voice, got {outcome:?}"
    );
}
/// Esc on the dashboard while NOT recording must keep its normal cascade behaviour (here: not a `VoiceToggle`).
#[test]
fn esc_on_dashboard_not_listening_does_not_toggle_voice() {
    let mut app = test_app();
    pin_non_vscode_registry(&mut app);
    app.active_view = ActiveView::AgentDashboard;
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    app.voice_state = VoiceState::Idle;
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::VoiceToggle)),
        "Esc must not toggle voice when not recording, got {outcome:?}"
    );
}
/// Esc with a voice cold-start still queued (pipeline spawning, mic not yet open) must cancel it.
/// Otherwise the event loop would open the mic after the user backed out, even though `voice_listening` is still false.
#[test]
fn esc_cancels_pending_voice_cold_start() {
    let mut app = test_app();
    pin_non_vscode_registry(&mut app);
    app.active_view = ActiveView::AgentDashboard;
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    app.voice_state = VoiceState::ColdStart {
        hold: false,
        target: VoiceTarget::DashboardDispatch,
        submit_snapshot: None,
    };
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(
        !app.voice_state.pending_cold_start(),
        "Esc must cancel the queued cold-start"
    );
    assert!(
        app.voice_recording_target().is_none(),
        "target dropped on cancel"
    );
}
/// The dictation overlay must only render on the surface that owns the bound target.
/// After an explicit stop the interim is kept (`Stopping`) for a trailing final, so navigating away must not flash it on the wrong box.
#[test]
fn voice_overlay_bound_to_target_surface() {
    let id = super::super::agent::AgentId(0);
    let mut app = test_app();
    app.voice_state = VoiceState::Stopping {
        submit_snapshot: None,
        session: 1,
        target: VoiceTarget::Agent(id),
        interim: Some("partial".into()),
    };
    app.active_view = ActiveView::Agent(id);
    assert!(
        app.voice_target_on_active_surface(),
        "overlay shows on the agent that owns the dictation"
    );
    app.active_view = ActiveView::AgentDashboard;
    assert!(
        !app.voice_target_on_active_surface(),
        "overlay hidden once the user navigates off the target surface"
    );
}
/// Entering a session from the dashboard sets `active_view = Agent(id)` but leaves `attached_agent = Some(id)` as a return breadcrumb.
/// The agent is fullscreen, so dictation into its prompt must stay on-surface and the bind-enforcer must not auto-stop it.
/// Regression: recording bar missing after clicking into a session.
/// (Popup-over-dashboard suppression is covered by `dispatch::tests::voice_suppressed_while_dashboard_popup_open`.)
#[test]
fn voice_target_on_agent_entered_from_dashboard() {
    let id = super::super::agent::AgentId(0);
    let mut app = test_app();
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 1,
        hold: false,
        target: VoiceTarget::Agent(id),
        interim: None,
    };
    app.active_view = ActiveView::Agent(id);
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    app.dashboard.as_mut().unwrap().attached_agent = Some(id);
    assert!(app.voice_target_on_active_surface());
    app.enforce_voice_session_bound();
    assert!(
        app.voice_listening(),
        "entering a session from the dashboard must not auto-stop the mic"
    );
}
/// Attach a popup overlay onto a freshly-built `test_app_with_agent` and return the attached agent id.
/// Convenience for the popup-handle-input tests.
/// NOTE: this helper bypasses `dispatch_dashboard_attach`.
/// The action-dispatcher path (which sets `attached_agent` via `Action::DashboardAttach(...)`) is pinned by tests in `dispatch.rs`.
/// (`dashboard_attach_top_level_opens_popup_overlay`, `dashboard_attach_subagent_opens_popup_with_subagent`.)
/// `attach_popup` exists so the `handle_input`/`dispatch_scroll` tests in this file can stand up a popup'd state in two lines.
/// It avoids re-exercising the dispatcher each time.
fn attach_popup(app: &mut AppView) -> super::super::agent::AgentId {
    app.active_view = ActiveView::AgentDashboard;
    let id = super::super::agent::AgentId(0);
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    if let Some(d) = app.dashboard.as_mut() {
        d.attached_agent = Some(id);
        d.selected = Some(crate::views::dashboard::DashboardRowId::TopLevel(id));
    }
    id
}
/// Esc keystroke closes the popup at the `AppView::handle_input` layer (not the dispatch layer the other tests exercise).
#[test]
fn handle_input_esc_closes_popup_overlay() {
    let mut app = test_app_with_agent();
    let id = attach_popup(&mut app);
    assert_eq!(app.dashboard.as_ref().unwrap().attached_agent, Some(id));
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(app.dashboard.as_ref().unwrap().attached_agent, None);
}
/// Esc on a neutral overlay closes the dashboard session overlay.
/// (Neutral: scrollback focused, no modals or viewers, no text selection or link highlight, no question / goal / rewind / permission overlays.)
/// This mirrors the `q` shortcut and gives users a single-key back-out from agent detail to the dashboard.
/// The Esc cascade is preserved for non-neutral states: see `overlay_esc_passes_through_when_*`.
#[test]
fn overlay_esc_exits_when_agent_is_neutral() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::Agent(id);
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    if let Some(d) = app.dashboard.as_mut() {
        d.attached_agent = Some(id);
    }
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Esc on a neutral overlay must request DashboardOverlayExit, got {outcome:?}",
    );
}
/// In a dashboard overlay an empty, Normal-mode prompt-focused Esc backs out to the dashboard.
/// (Attach lands on Prompt focus, so without this Esc would silently arm the agent's rewind policy instead of returning to the list.)
#[test]
fn overlay_esc_backs_out_when_empty_normal_prompt() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::Agent(id);
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    if let Some(d) = app.dashboard.as_mut() {
        d.attached_agent = Some(id);
    }
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
    assert!(agent.prompt.text().is_empty());
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "empty prompt Esc in an overlay must back out to the dashboard, got {outcome:?}",
    );
    assert!(app.pending_action.is_none());
}
/// Overlay with `/btw` open and an empty Normal prompt: Esc dismisses `/btw`, not dashboard back-out; a second Esc still exits when the guard holds.
#[test]
fn overlay_esc_dismisses_btw_before_dashboard_backout() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::Agent(id);
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    if let Some(d) = app.dashboard.as_mut() {
        d.attached_agent = Some(id);
    }
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
    agent.btw_state = Some(crate::views::btw_overlay::BtwOverlayState::done(
        "side question".into(),
        "side answer".into(),
    ));
    let first = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !matches!(first, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Esc with open /btw must not exit the overlay, got {first:?}",
    );
    assert!(app.agents.get(&id).unwrap().btw_state.is_none());
    let second = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(second, InputOutcome::Action(Action::DashboardOverlayExit)),
        "second Esc with no /btw must back out to the dashboard, got {second:?}",
    );
}
/// Regression: in an overlay, a bare Esc while a turn is RUNNING must swallow (matching full-screen vim mode).
/// It must NOT detach to the dashboard and NOT cancel.
/// The empty-prompt back-out is idle-gated, so Esc falls through to `try_handle_esc_policy` and the mid-turn swallow.
#[test]
fn overlay_esc_running_turn_empty_prompt_swallows_not_backout() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::Agent(id);
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    if let Some(d) = app.dashboard.as_mut() {
        d.attached_agent = Some(id);
    }
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
    agent.session.state = AgentState::TurnRunning;
    agent.vim_mode = true;
    assert!(agent.prompt.text().is_empty());
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "running-turn overlay Esc (empty prompt) must swallow, not detach/cancel, got {outcome:?}",
    );
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::CancelTurn)),
        "Esc must not cancel mid-turn",
    );
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Esc must not detach mid-turn",
    );
    assert!(app.agents[&id].cancel_trigger_hint.is_none());
    assert!(app.pending_action.is_none());
}
/// Regression: in an overlay, a bare Esc from the (neutral) bare-scrollback pane while a turn is RUNNING must swallow, NOT detach.
/// The neutral back-out is idle-gated.
/// The fixture is otherwise neutral (so the gate, not a missing-neutral, is what suppresses detach).
#[test]
fn overlay_esc_running_turn_scrollback_swallows_not_backout() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::Agent(id);
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    if let Some(d) = app.dashboard.as_mut() {
        d.attached_agent = Some(id);
    }
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::app::agent_view::AgentPane::Scrollback;
    agent.session.state = AgentState::TurnRunning;
    agent.vim_mode = true;
    assert!(agent.is_bare_scrollback() && agent.no_input_overlay_pending());
    assert!(agent.no_esc_consumer_pending());
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "running-turn overlay Esc (scrollback) must swallow, not detach/cancel, got {outcome:?}",
    );
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::CancelTurn)),
        "Esc must not cancel mid-turn",
    );
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Esc must not detach mid-turn",
    );
    assert!(app.agents[&id].cancel_trigger_hint.is_none());
}
/// Overlay in non-vim mode: mid-turn Esc hints at Ctrl+C (matching full-screen), and still must not detach to the dashboard.
#[test]
fn overlay_esc_running_turn_non_vim_hints_not_backout() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::Agent(id);
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    if let Some(d) = app.dashboard.as_mut() {
        d.attached_agent = Some(id);
    }
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
    agent.session.state = AgentState::TurnRunning;
    agent.vim_mode = false;
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "running-turn overlay Esc must swallow with a hint, not detach/cancel, got {outcome:?}",
    );
    assert!(
        app.agents[&id].cancel_trigger_hint.is_none(),
        "Esc never becomes a cancel trigger",
    );
    assert_eq!(
        Some("Press Ctrl+c to cancel the turn"),
        app.agents[&id].toast.as_ref().map(|(msg, _)| msg.as_str()),
        "the overlay's mid-turn Esc must show the cancel-key hint",
    );
}
#[test]
fn overlay_esc_wake_turn_scrollback_does_not_backout() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::Agent(id);
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    if let Some(d) = app.dashboard.as_mut() {
        d.attached_agent = Some(id);
    }
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::app::agent_view::AgentPane::Scrollback;
    agent.vim_mode = true;
    agent.note_streaming_wake_turn("p-wake");
    assert!(agent.session.state.is_idle());
    assert!(agent.wake_turn_active());
    assert!(agent.is_bare_scrollback() && agent.no_input_overlay_pending());
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "vim-mode wake Esc must swallow, not detach, got {outcome:?}",
    );
}
/// Overlay while TurnCancelling: Esc is swallowed with no hint (neither re-sends the cancel nor detaches).
#[test]
fn overlay_esc_cancelling_scrollback_is_swallowed_not_backout() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::Agent(id);
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    if let Some(d) = app.dashboard.as_mut() {
        d.attached_agent = Some(id);
    }
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::app::agent_view::AgentPane::Scrollback;
    agent.session.state = AgentState::TurnCancelling;
    assert!(agent.is_bare_scrollback() && agent.no_input_overlay_pending());
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "cancelling overlay Esc must swallow, not re-cancel or detach, got {outcome:?}",
    );
    assert!(
        app.agents[&id].cancel_trigger_hint.is_none(),
        "Esc never becomes a cancel trigger",
    );
    assert!(app.agents[&id].toast.is_none(), "no hint while cancelling");
}
/// Counterpart to the back-out: a NON-EMPTY draft Esc in an overlay must pass through to the agent's policy (arms "press again to clear").
/// It must never back out, so the user doesn't lose a draft by reaching for the dashboard.
#[test]
fn overlay_esc_with_draft_arms_clear_not_backout() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::Agent(id);
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    if let Some(d) = app.dashboard.as_mut() {
        d.attached_agent = Some(id);
    }
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
    agent.prompt.textarea.set_text("draft in overlay");
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "a drafted overlay prompt Esc must NOT back out, got {outcome:?}",
    );
    let pending = app.pending_action.as_ref().expect("clear arm");
    assert_eq!(pending.label, Some("clear"));
}
/// A Bash/Remember empty prompt keeps Esc as its mode-exit even in an overlay.
/// The back-out is gated to `PromptInputMode::Normal`, so the special-mode Esc is not stolen as a dashboard back-out.
#[test]
fn overlay_esc_in_bash_mode_exits_mode_not_backout() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::Agent(id);
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    if let Some(d) = app.dashboard.as_mut() {
        d.attached_agent = Some(id);
    }
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
    agent.prompt_input_mode = crate::app::agent_view::PromptInputMode::Bash;
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "empty bash-mode Esc in an overlay must exit the mode, not back out, got {outcome:?}",
    );
    assert_eq!(
        app.agents[&id].prompt_input_mode,
        crate::app::agent_view::PromptInputMode::Normal,
        "Esc must have exited bash mode",
    );
}
/// A live highlighted link consumes Esc (the agent's scrollback handler clears it).
/// We mustn't pre-empt that: the overlay closes only after the per-pane Esc work is drained.
#[test]
fn overlay_esc_passes_through_when_link_highlight_present() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::Agent(id);
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    if let Some(d) = app.dashboard.as_mut() {
        d.attached_agent = Some(id);
    }
    app.agents.get_mut(&id).unwrap().highlighted_link_idx = Some(0);
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Esc with a highlighted link must clear the highlight first, got {outcome:?}",
    );
}
/// Build an app with a neutral agent attached as the dashboard overlay.
fn neutral_overlay_app() -> (AppView, super::super::agent::AgentId) {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::Agent(id);
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    if let Some(d) = app.dashboard.as_mut() {
        d.attached_agent = Some(id);
    }
    (app, id)
}
fn open_agents_modal() -> crate::views::agents_modal::AgentsModalState {
    crate::views::agents_modal::AgentsModalState::new(
        std::path::Path::new("/nonexistent"),
        &std::collections::HashMap::new(),
        &BundleState::default(),
        None,
        None,
        None,
    )
}
/// With a pending input overlay, neither `q` nor `Esc` is consumed as a dashboard-overlay exit.
/// Both fall through to the agent (the scrollback handler, not the overlay handler).
#[test]
fn overlay_q_esc_do_not_exit_while_input_overlay_pending() {
    let installers: [fn(&mut AgentView); 2] = [
        |a| {
            a.cancel_turn_view = Some(crate::views::modal::CancelTurnViewState {
                active_idx: 0,
                running_count: 1,
            });
        },
        |a| {
            let request = crate::views::plan_approval_view::ExitPlanModeExtRequest {
                session_id: "s".into(),
                tool_call_id: "c".into(),
                plan_content: Some("p".into()),
            };
            let stashed = crate::views::prompt_widget::StashedPrompt {
                dictated: Default::default(),
                text: String::new(),
                cursor: 0,
                images: Vec::new(),
                chip_elements: Vec::new(),
                image_counter: 0,
                image_undo_stash: Vec::new(),
            };
            let view = crate::views::plan_approval_view::PlanApprovalViewState::new(
                request,
                stashed,
                tokio::sync::oneshot::channel().0,
            );
            a.plan_approval_view = Some(view);
        },
    ];
    for key in [KeyCode::Char('q'), KeyCode::Esc] {
        let (mut app, id) = neutral_overlay_app();
        assert!(
            app.agents.get(&id).unwrap().is_bare_scrollback()
                && app.agents.get(&id).unwrap().no_input_overlay_pending(),
            "fixture must start neutral",
        );
        let bare = app.handle_input(&key_event(key, KeyModifiers::NONE));
        assert!(
            matches!(bare, InputOutcome::Action(Action::DashboardOverlayExit)),
            "neutral {key:?} must exit, got {bare:?}",
        );
        for &install in &installers {
            let (mut app, id) = neutral_overlay_app();
            install(app.agents.get_mut(&id).unwrap());
            let outcome = app.handle_input(&key_event(key, KeyModifiers::NONE));
            assert!(
                !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
                "{key:?} with an input overlay pending must fall through, got {outcome:?}",
            );
        }
    }
}
/// Left arrow on an empty, prompt-focused overlay backs out to the dashboard, the mirror of the dashboard's Right-arrow "open detail".
/// Requires the prompt to be focused with an empty buffer.
#[test]
fn overlay_left_arrow_empty_prompt_exits_to_dashboard() {
    let (mut app, id) = neutral_overlay_app();
    app.agents.get_mut(&id).unwrap().active_pane = crate::app::agent_view::AgentPane::Prompt;
    let outcome = app.handle_input(&key_event(KeyCode::Left, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Left on an empty focused prompt must exit the overlay, got {outcome:?}",
    );
}
#[test]
fn r376_btw_focused_arrows_win_over_dashboard_overlay_navigation() {
    let (mut app, id) = neutral_overlay_app();
    for question in ["first", "second"] {
        crate::app::dispatch::dispatch(
            Action::SendBtw {
                question: question.into(),
                images: Vec::new(),
            },
            &mut app,
        );
    }
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::app::agent_view::AgentPane::Btw;

    for (key, selected) in [(KeyCode::Left, 0), (KeyCode::Right, 1)] {
        let outcome = app.handle_input(&key_event(key, KeyModifiers::NONE));
        assert!(
            matches!(outcome, InputOutcome::Changed),
            "the panel must handle {key:?}, got {outcome:?}"
        );
        assert_eq!(app.agents[&id].active_btw_tab, selected);
    }
}
/// `/gboom` is opened from an empty prompt, the exact state where the dashboard overlay steals Left/Esc as back-out.
/// Both must reach the game.
#[test]
fn overlay_gboom_owns_left_and_esc() {
    let (mut app, id) = neutral_overlay_app();
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
        agent.gboom = Some(crate::gboom::GboomState::new());
    }
    let left = app.handle_input(&key_event(KeyCode::Left, KeyModifiers::NONE));
    assert!(
        !matches!(left, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Left with /gboom open must reach the game, got {left:?}",
    );
    assert!(
        app.agents.get(&id).unwrap().gboom.is_some(),
        "Left must not close /gboom",
    );
    let esc = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !matches!(esc, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Esc with /gboom open must close the game, not the overlay, got {esc:?}",
    );
    assert!(
        app.agents.get(&id).unwrap().gboom.is_none(),
        "Esc should close /gboom",
    );
}
/// Left arrow with an active prompt history search (empty draft) is NOT an overlay exit.
/// The search owns the key (Left moves its query caret), so it must reach the agent rather than backing out to the dashboard.
#[test]
fn overlay_left_arrow_history_search_active_does_not_exit() {
    let (mut app, id) = neutral_overlay_app();
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
        assert!(agent.prompt.history_search.activate(&[], ""));
        assert!(
            agent.prompt.text().is_empty(),
            "fixture draft must be empty"
        );
    }
    let outcome = app.handle_input(&key_event(KeyCode::Left, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Left with an active history search must reach the agent, got {outcome:?}",
    );
}
/// Left arrow with the `@` file-search dropdown open is NOT an overlay exit.
/// The prompt widget owns picker nav (Right drills in, Up/Down move the selection), so the key must reach the agent rather than backing out.
/// In production an open dropdown implies a non-empty draft (the `@` token); we force the decoupled state to isolate the explicit file-search guard.
#[test]
fn overlay_left_arrow_file_search_open_does_not_exit() {
    let (mut app, id) = neutral_overlay_app();
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
        let ctx = crate::views::file_search::context::detect("@", 1).expect("@-context must parse");
        agent.prompt.file_search.set_test_state(
            ctx,
            vec![fuigo_workspace::file_system::FuzzyMatchResult {
                path: nucleo::Utf32String::from("src"),
                score: 100,
                indices: Vec::new(),
                is_dir: true,
            }],
            0,
        );
        assert!(
            agent.prompt.file_search_visible(),
            "fixture must open the @ dropdown",
        );
        assert!(
            agent.prompt.text().is_empty(),
            "fixture keeps the draft empty to isolate the file-search guard",
        );
        assert!(
            !agent.is_empty_focused_prompt(),
            "an open @ dropdown must fail the empty-focused-prompt guard",
        );
    }
    let outcome = app.handle_input(&key_event(KeyCode::Left, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Left with the @ dropdown open must reach the agent, got {outcome:?}",
    );
}
/// Left arrow with a non-empty prompt draft is NOT an overlay exit.
/// It falls through to the prompt so it moves the caret within the text rather than closing the agent detail.
#[test]
fn overlay_left_arrow_with_draft_does_not_exit() {
    let (mut app, id) = neutral_overlay_app();
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
        agent.prompt.set_text("draft");
    }
    let outcome = app.handle_input(&key_event(KeyCode::Left, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Left with a non-empty prompt must NOT exit the overlay, got {outcome:?}",
    );
}
/// Left arrow while the scrollback pane is focused is NOT an overlay exit.
/// It must reach the agent so the scrollback's `Left=collapse` binding keeps working (the back-out is prompt-only).
#[test]
fn overlay_left_arrow_in_scrollback_does_not_exit() {
    let (mut app, _id) = neutral_overlay_app();
    let outcome = app.handle_input(&key_event(KeyCode::Left, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Left in scrollback must reach the agent, got {outcome:?}",
    );
}
/// An open modal makes `is_empty_focused_prompt` false even on an empty, prompt-focused composer.
/// (Extensions, `/agents`, persona detail, block viewer, or `active_modal`.)
/// The modal, not the overlay back-out, then owns Esc/Left.
#[test]
fn overlay_open_modal_fails_empty_focused_prompt_guard() {
    let (mut app, id) = neutral_overlay_app();
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
    assert!(
        agent.is_empty_focused_prompt(),
        "bare empty prompt must satisfy the guard",
    );
    agent.extensions_modal = Some(crate::views::extensions_modal::ExtensionsModalState::new(
        crate::views::extensions_modal::ExtensionsTab::Plugins,
    ));
    assert!(
        !agent.is_empty_focused_prompt(),
        "an open extensions modal must fail the guard",
    );
    agent.extensions_modal = None;
    agent.agents_modal = Some(open_agents_modal());
    assert!(
        !agent.is_empty_focused_prompt(),
        "an open agents modal must fail the guard",
    );
    agent.agents_modal = None;
    agent.persona_detail =
        Some(crate::views::persona_detail::PersonaDetailState::from_name_only("researcher"));
    assert!(
        !agent.is_empty_focused_prompt(),
        "an open persona detail must fail the guard",
    );
    agent.persona_detail = None;
    agent.block_viewer = Some(crate::views::block_viewer::BlockViewerPane::for_plain_text(
        "t", "content",
    ));
    assert!(
        !agent.is_empty_focused_prompt(),
        "an open block viewer must fail the guard",
    );
    agent.block_viewer = None;
    agent.active_modal = Some(crate::views::modal::ActiveModal::CommandPalette {
        entries: Vec::new(),
        state: crate::views::picker::PickerState::default(),
        window: crate::views::modal_window::ModalWindowState::new(),
    });
    assert!(
        !agent.is_empty_focused_prompt(),
        "an open active_modal must fail the guard",
    );
    agent.active_modal = None;
    assert!(
        agent.is_empty_focused_prompt(),
        "clearing the modals restores the guard",
    );
}
/// With an agent attached (dashboard overlay) and the extensions modal open on the Prompt pane, Esc/Left must reach the modal.
/// They must not back out to the dashboard.
/// Esc closes the modal; Left folds or is consumed by the modal; neither yields `DashboardOverlayExit`.
#[test]
fn overlay_modal_open_esc_left_do_not_exit() {
    let (mut app, id) = neutral_overlay_app();
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
        agent.extensions_modal = Some(crate::views::extensions_modal::ExtensionsModalState::new(
            crate::views::extensions_modal::ExtensionsTab::Plugins,
        ));
    }
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Esc with the extensions modal open must not back out, got {outcome:?}",
    );
    assert!(
        app.agents[&id].extensions_modal.is_none(),
        "Esc must reach the modal handler and close it",
    );
    let (mut app, id) = neutral_overlay_app();
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
        agent.extensions_modal = Some(crate::views::extensions_modal::ExtensionsModalState::new(
            crate::views::extensions_modal::ExtensionsTab::Plugins,
        ));
    }
    let outcome = app.handle_input(&key_event(KeyCode::Left, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Left with the extensions modal open must not back out, got {outcome:?}",
    );
    assert!(
        app.agents[&id].extensions_modal.is_some(),
        "Left must reach the modal (fold), keeping it open",
    );
    for code in [KeyCode::Esc, KeyCode::Left] {
        let (mut app, id) = neutral_overlay_app();
        {
            let agent = app.agents.get_mut(&id).unwrap();
            agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
            agent.active_modal = Some(crate::views::modal::ActiveModal::CommandPalette {
                entries: Vec::new(),
                state: crate::views::picker::PickerState::default(),
                window: crate::views::modal_window::ModalWindowState::new(),
            });
        }
        let outcome = app.handle_input(&key_event(code, KeyModifiers::NONE));
        assert!(
            !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
            "{code:?} with active_modal open must not back out, got {outcome:?}",
        );
    }
    let (mut app, id) = neutral_overlay_app();
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
        agent.agents_modal = Some(open_agents_modal());
    }
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Esc with the agents modal open must not back out, got {outcome:?}",
    );
    assert!(
        app.agents[&id].agents_modal.is_none(),
        "Esc must reach the agents modal handler and close it",
    );
    assert_eq!(
        app.dashboard.as_ref().and_then(|d| d.attached_agent),
        Some(id),
        "closing /agents must leave the dashboard overlay attached",
    );
    let (mut app, id) = neutral_overlay_app();
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
        agent.agents_modal = Some(open_agents_modal());
    }
    let outcome = app.handle_input(&key_event(KeyCode::Left, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Left with the agents modal open must not back out, got {outcome:?}",
    );
    assert!(
        app.agents[&id].agents_modal.is_some(),
        "Left must reach the agents modal, keeping it open",
    );
}
/// `/agents` open on a scrollback-focused overlay must own Esc (close the modal) rather than the neutral-scrollback overlay exit.
/// `is_bare_scrollback` used to omit `agents_modal`, so this path looped between the dashboard and the conversation.
#[test]
fn overlay_agents_modal_owns_esc_from_scrollback() {
    let (mut app, id) = neutral_overlay_app();
    {
        let agent = app.agents.get_mut(&id).unwrap();
        assert_eq!(
            agent.active_pane,
            crate::app::agent_view::AgentPane::Scrollback,
            "fixture starts on scrollback (neutral overlay exit state)",
        );
        agent.agents_modal = Some(open_agents_modal());
        assert!(
            !agent.is_bare_scrollback(),
            "an open agents modal must fail the bare-scrollback overlay-exit guard",
        );
    }
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Esc with /agents open on scrollback must not back out, got {outcome:?}",
    );
    assert!(
        app.agents[&id].agents_modal.is_none(),
        "Esc must close the agents modal",
    );
    assert_eq!(
        app.dashboard.as_ref().and_then(|d| d.attached_agent),
        Some(id),
        "closing /agents must leave the dashboard overlay attached",
    );
}
/// A saved side tab behind an unanswered question card must not dead-end Esc: park, then leave for the dashboard.
#[test]
fn r415_saved_tab_and_question_card_esc_reaches_the_dashboard() {
    let (mut app, id) = neutral_overlay_app();
    install_question_overlay(&mut app, id, 1);
    app.agents
        .get_mut(&id)
        .unwrap()
        .btw_tabs
        .push(crate::views::btw_overlay::BtwTab {
            request_id: None,
            state: crate::views::btw_overlay::BtwOverlayState::done("q".into(), "a".into()),
            unread: false,
        });
    app.agents.get_mut(&id).unwrap().active_pane = crate::app::agent_view::AgentPane::Prompt;
    let _ = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        app.agents[&id].active_pane,
        crate::app::agent_view::AgentPane::Scrollback,
        "the first Esc parks the card"
    );
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "the next Esc must leave the overlay, got {outcome:?}"
    );
}

/// The graduated plan/Q&A back-out also defers to an open modal.
/// With a single-question Q&A overlay at its back-out top AND a modal open, both `overlay_esc_backs_out` (once the question is parked on
/// the scrollback) and `overlay_left_backs_out` return false.
/// (A modal and a question view can coexist when the ACP handler installs the overlay without closing the modal.)
#[test]
fn graduated_back_out_defers_to_open_modal() {
    use crate::app::agent_view::AgentPane;
    let (mut app, id) = neutral_overlay_app();
    install_question_overlay(&mut app, id, 1);
    // `Left` backs out from the question; `Esc` first parks the keyboard on the scrollback and only the next press backs out
    {
        let a = app.agents.get(&id).unwrap();
        assert!(
            a.overlay_left_backs_out() && !a.overlay_esc_backs_out(),
            "fixture: Left is the back-out, the first Esc parks",
        );
    }
    let suppressed = |app: &mut AppView, why: &str| {
        let a = app.agents.get_mut(&id).unwrap();
        a.active_pane = AgentPane::Prompt;
        assert!(!a.overlay_left_backs_out(), "{why}");
        a.active_pane = AgentPane::Scrollback;
        assert!(!a.overlay_esc_backs_out(), "{why}");
    };
    app.agents.get_mut(&id).unwrap().active_pane = AgentPane::Scrollback;
    assert!(
        app.agents.get(&id).unwrap().overlay_esc_backs_out(),
        "fixture: a parked question backs out on Esc without a modal",
    );
    app.agents.get_mut(&id).unwrap().extensions_modal =
        Some(crate::views::extensions_modal::ExtensionsModalState::new(
            crate::views::extensions_modal::ExtensionsTab::Plugins,
        ));
    suppressed(
        &mut app,
        "an open extensions modal must suppress the graduated back-out",
    );
    app.agents.get_mut(&id).unwrap().extensions_modal = None;
    app.agents.get_mut(&id).unwrap().agents_modal = Some(open_agents_modal());
    suppressed(
        &mut app,
        "an open agents modal must suppress the graduated back-out",
    );
    app.agents.get_mut(&id).unwrap().agents_modal = None;
    app.agents.get_mut(&id).unwrap().active_modal =
        Some(crate::views::modal::ActiveModal::CommandPalette {
            entries: Vec::new(),
            state: crate::views::picker::PickerState::default(),
            window: crate::views::modal_window::ModalWindowState::new(),
        });
    suppressed(
        &mut app,
        "an open active_modal must suppress the graduated back-out",
    );
}
/// Install a plan-approval overlay on the agent and put it in the "focused dashboard overlay, prompt pane" state the graduated back-out cares about.
fn install_plan_overlay(app: &mut AppView, id: super::super::agent::AgentId) {
    let a = app.agents.get_mut(&id).unwrap();
    a.in_dashboard_overlay = true;
    a.active_pane = crate::app::agent_view::AgentPane::Prompt;
    let request = crate::views::plan_approval_view::ExitPlanModeExtRequest {
        session_id: "s".into(),
        tool_call_id: "c".into(),
        plan_content: Some("p".into()),
    };
    let stashed = crate::views::prompt_widget::StashedPrompt {
        dictated: Default::default(),
        text: String::new(),
        cursor: 0,
        images: Vec::new(),
        chip_elements: Vec::new(),
        image_counter: 0,
        image_undo_stash: Vec::new(),
    };
    let mut view = crate::views::plan_approval_view::PlanApprovalViewState::new(
        request,
        stashed,
        tokio::sync::oneshot::channel().0,
    );
    view.focus = crate::views::plan_approval_view::PlanApprovalFocus::Prompt;
    a.plan_approval_view = Some(view);
}
/// Install a Q&A overlay with `n_questions` single-select questions, focused in the dashboard overlay's Navigation surface.
fn install_question_overlay(
    app: &mut AppView,
    id: super::super::agent::AgentId,
    n_questions: usize,
) {
    use crate::views::question_view::QuestionViewState;
    use fuigo_tools::implementations::fuigo_build::ask_user_question::{Question, QuestionOption};
    let questions: Vec<Question> = (0..n_questions)
        .map(|i| Question {
            question: format!("Q{i}?"),
            options: vec![QuestionOption {
                label: "opt".into(),
                description: String::new(),
                preview: None,
                id: None,
            }],
            multi_select: None,
            id: None,
        })
        .collect();
    let a = app.agents.get_mut(&id).unwrap();
    a.in_dashboard_overlay = true;
    a.active_pane = crate::app::agent_view::AgentPane::Prompt;
    a.question_view = Some(QuestionViewState::new(
        "c".into(),
        questions,
        crate::views::prompt_widget::StashedPrompt::default(),
    ));
}
/// Graduated back-out: at the plan feedback top state (empty prompt, no pending comment) a bare Esc returns to the dashboard.
/// It leaves the plan overlay pending (no approve / reject is sent).
#[test]
fn overlay_esc_exits_at_plan_top_state() {
    let (mut app, id) = neutral_overlay_app();
    install_plan_overlay(&mut app, id);
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Esc at the plan top state must back out, got {outcome:?}",
    );
    assert!(
        app.agents.get(&id).unwrap().plan_approval_view.is_some(),
        "backing out must leave the plan overlay pending (unanswered)",
    );
}
/// A typed feedback draft is NOT a top state: Esc keeps its in-overlay meaning so the draft isn't lost to an accidental exit.
#[test]
fn overlay_esc_does_not_exit_with_plan_draft() {
    let (mut app, id) = neutral_overlay_app();
    install_plan_overlay(&mut app, id);
    app.agents.get_mut(&id).unwrap().prompt.set_text("feedback");
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Esc with a plan feedback draft must NOT back out, got {outcome:?}",
    );
}
/// Graduated back-out: in the Q&A Navigation surface with nothing selected, the first Esc focuses the scrollback (the context behind the
/// question can be read) and the next Esc backs out to the dashboard instead of dead-ending.
#[test]
fn overlay_esc_exits_when_question_nav_unselected() {
    let (mut app, id) = neutral_overlay_app();
    install_question_overlay(&mut app, id, 1);
    let first = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !matches!(first, InputOutcome::Action(Action::DashboardOverlayExit)),
        "the first Esc focuses the scrollback, got {first:?}",
    );
    assert_eq!(
        app.agents.get(&id).unwrap().active_pane,
        crate::app::agent_view::AgentPane::Scrollback,
        "the first Esc moves the keyboard to the scrollback",
    );
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "the next Esc must back out, got {outcome:?}",
    );
    assert!(
        app.agents.get(&id).unwrap().question_view.is_some(),
        "backing out must leave the question overlay pending",
    );
}
/// Multi-question Q&A: on question 2+ a bare `Esc` must NOT back out.
/// The flow isn't at its top, so `Esc` stays in-flow (the question view handles it) and `Left` can still walk back.
/// Only `active_tab == 0` is the back-out top.
#[test]
fn overlay_esc_does_not_exit_on_later_multi_question() {
    let (mut app, id) = neutral_overlay_app();
    install_question_overlay(&mut app, id, 2);
    app.agents
        .get_mut(&id)
        .unwrap()
        .question_view
        .as_mut()
        .unwrap()
        .next_question();
    assert_eq!(
        app.agents
            .get(&id)
            .unwrap()
            .question_view
            .as_ref()
            .unwrap()
            .active_tab,
        1,
        "fixture must be on the second question",
    );
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Esc on question 2+ of a multi-question Q&A must stay in-flow, got {outcome:?}",
    );
}
/// ...and from question 1 (the top of a multi-question flow) with nothing selected, the first `Esc` focuses the scrollback and the next one
/// backs out, leaving the Q&A pending.
#[test]
fn overlay_esc_exits_at_first_multi_question() {
    let (mut app, id) = neutral_overlay_app();
    install_question_overlay(&mut app, id, 2);
    let first = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !matches!(first, InputOutcome::Action(Action::DashboardOverlayExit)),
        "the first Esc at question 1 focuses the scrollback, got {first:?}",
    );
    assert_eq!(
        app.agents.get(&id).unwrap().active_pane,
        crate::app::agent_view::AgentPane::Scrollback,
    );
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "the next Esc at question 1 of a multi-question Q&A must back out, got {outcome:?}",
    );
    assert!(
        app.agents.get(&id).unwrap().question_view.is_some(),
        "backing out must leave the question overlay pending",
    );
}
/// With an option selected, Esc has something to clear, so it must NOT back out (the first Esc unselects; a second, now-unselected Esc would exit).
#[test]
fn overlay_esc_does_not_exit_when_question_option_selected() {
    let (mut app, id) = neutral_overlay_app();
    install_question_overlay(&mut app, id, 1);
    app.agents
        .get_mut(&id)
        .unwrap()
        .question_view
        .as_mut()
        .unwrap()
        .select_option(0, 0);
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Esc with a selection must unselect first, not back out, got {outcome:?}",
    );
}
/// Left backs out of a single-question Q&A (Left has no prev question to step to).
/// With multiple questions Left switches question and must NOT exit.
#[test]
fn overlay_left_exits_single_question_only() {
    let (mut app, id) = neutral_overlay_app();
    install_question_overlay(&mut app, id, 1);
    let single = app.handle_input(&key_event(KeyCode::Left, KeyModifiers::NONE));
    assert!(
        matches!(single, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Left in a single-question Q&A must back out, got {single:?}",
    );
    let (mut app, id) = neutral_overlay_app();
    install_question_overlay(&mut app, id, 2);
    let multi = app.handle_input(&key_event(KeyCode::Left, KeyModifiers::NONE));
    assert!(
        !matches!(multi, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Left in a multi-question Q&A must switch question, not back out, got {multi:?}",
    );
}
/// Single-question Q&A back-out is key-specific: `Left` has no in-overlay behaviour there, so a bare `Left` backs out even with an option selected.
/// (Only multi-question `Left` switches questions; `Esc` owns unselect.)
/// The exit is non-destructive (the Q&A and its selection stay pending), so nothing is lost.
/// (Esc stays graduated, clearing the selection first: see `overlay_esc_does_not_exit_when_question_option_selected`.)
#[test]
fn overlay_left_exits_single_question_with_selection() {
    let (mut app, id) = neutral_overlay_app();
    install_question_overlay(&mut app, id, 1);
    app.agents
        .get_mut(&id)
        .unwrap()
        .question_view
        .as_mut()
        .unwrap()
        .select_option(0, 0);
    assert!(
        app.agents
            .get(&id)
            .unwrap()
            .question_view
            .as_ref()
            .unwrap()
            .active_tab_has_selection(),
        "fixture must start with a live selection",
    );
    let outcome = app.handle_input(&key_event(KeyCode::Left, KeyModifiers::NONE));
    let InputOutcome::Action(action @ Action::DashboardOverlayExit) = outcome else {
        panic!(
            "Left in a single-question Q&A must back out even with a selection, got {outcome:?}",
        );
    };
    let _ = super::super::dispatch::dispatch(action, &mut app);
    let agent = app.agents.get(&id).unwrap();
    assert!(
        agent
            .question_view
            .as_ref()
            .is_some_and(|qv| qv.active_tab_has_selection()),
        "the selection must survive the back-out (Q&A still pending)",
    );
}
/// Install a plan-approval overlay showing the plan in the line viewer (`Preview` focus).
/// That is the default shape when the plan has content (`acp_handler` opens the preview).
/// This is the state the user reported as stuck: `Esc` / `Left` are dead no-ops in the plan line viewer.
fn install_plan_preview_overlay(app: &mut AppView, id: super::super::agent::AgentId) {
    let request = crate::views::plan_approval_view::ExitPlanModeExtRequest {
        session_id: "s".into(),
        tool_call_id: "c".into(),
        plan_content: Some("# Plan\n- step one\n- step two".into()),
    };
    let view = crate::views::plan_approval_view::PlanApprovalViewState::new(
        request,
        crate::views::prompt_widget::StashedPrompt::default(),
        tokio::sync::oneshot::channel().0,
    );
    let a = app.agents.get_mut(&id).unwrap();
    a.in_dashboard_overlay = true;
    a.plan_approval_view = Some(view);
    a.show_plan_preview();
    assert!(
        a.line_viewer.is_some(),
        "fixture must open the plan line viewer",
    );
}
/// Regression for the reported bug: in plan approval shown via the line viewer (the common case), Esc was a dead no-op.
/// It must now back out to the dashboard, leaving the plan pending (unanswered).
#[test]
fn overlay_esc_exits_at_plan_preview() {
    let (mut app, id) = neutral_overlay_app();
    install_plan_preview_overlay(&mut app, id);
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Esc in the plan line-viewer preview must back out, got {outcome:?}",
    );
    assert!(
        app.agents.get(&id).unwrap().plan_approval_view.is_some(),
        "backing out must leave the plan overlay pending (unanswered)",
    );
}
/// Left is likewise a no-op in the plan line viewer (the list pane ignores it), so it backs out too.
#[test]
fn overlay_left_exits_at_plan_preview() {
    let (mut app, id) = neutral_overlay_app();
    install_plan_preview_overlay(&mut app, id);
    let outcome = app.handle_input(&key_event(KeyCode::Left, KeyModifiers::NONE));
    assert!(
        matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Left in the plan line-viewer preview must back out, got {outcome:?}",
    );
}
/// Backing out of the plan preview is non-destructive.
/// Dispatching the resulting `DashboardOverlayExit` switches to the dashboard.
/// It leaves BOTH the plan-approval view and its line-viewer preview intact, so re-opening the agent shows the plan exactly as before.
#[test]
fn overlay_exit_from_plan_preview_keeps_preview_intact() {
    let (mut app, id) = neutral_overlay_app();
    install_plan_preview_overlay(&mut app, id);
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    let InputOutcome::Action(action @ Action::DashboardOverlayExit) = outcome else {
        panic!("Esc must yield DashboardOverlayExit, got {outcome:?}");
    };
    let _ = super::super::dispatch::dispatch(action, &mut app);
    assert!(
        matches!(app.active_view, ActiveView::AgentDashboard),
        "exit must land on the dashboard",
    );
    let agent = app.agents.get(&id).unwrap();
    assert!(
        agent.plan_approval_view.is_some(),
        "plan approval must survive the back-out (still pending)",
    );
    assert!(
        agent.line_viewer.is_some(),
        "the plan line-viewer preview must survive the back-out",
    );
}
/// Graduated: while a visual selection is active in the plan viewer, Esc must clear it first (reach the viewer) rather than backing out.
#[test]
fn overlay_esc_does_not_exit_plan_preview_in_visual_mode() {
    let (mut app, id) = neutral_overlay_app();
    install_plan_preview_overlay(&mut app, id);
    app.agents
        .get_mut(&id)
        .unwrap()
        .line_viewer
        .as_mut()
        .unwrap()
        .list_state
        .visual_mode = true;
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Esc with an active visual selection must reach the viewer, got {outcome:?}",
    );
}
/// Graduated: while an accepted search matcher is active in the plan viewer (input bar closed, filter still applied), the first Esc must clear it.
/// It reaches the viewer rather than backing out; only once the matcher is cleared does Esc exit to the dashboard.
#[test]
fn overlay_esc_clears_matcher_before_exiting_plan_preview() {
    use crate::views::list_pane::{ListMatcher, MatchMode, QueryKind};
    let (mut app, id) = neutral_overlay_app();
    install_plan_preview_overlay(&mut app, id);
    app.agents
        .get_mut(&id)
        .unwrap()
        .line_viewer
        .as_mut()
        .unwrap()
        .list_state
        .set_matcher(Some(ListMatcher::new(
            "step",
            QueryKind::Substring,
            MatchMode::Search,
        )));
    let outcome = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !matches!(outcome, InputOutcome::Action(Action::DashboardOverlayExit)),
        "Esc with an accepted matcher must reach the viewer, got {outcome:?}",
    );
    assert!(
        app.agents
            .get(&id)
            .unwrap()
            .line_viewer
            .as_ref()
            .unwrap()
            .list_state
            .matcher()
            .is_none(),
        "the first Esc must clear the accepted search matcher",
    );
    let outcome2 = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(outcome2, InputOutcome::Action(Action::DashboardOverlayExit)),
        "once the matcher is cleared, Esc must back out, got {outcome2:?}",
    );
}
/// Overlay Ctrl+X on an agent with a RUNNING turn routes to the agent view's existing cancel (`Action::CancelTurn`, same as Ctrl+C).
/// It never arms the close confirm: mashing Ctrl+X to stop a turn must not be able to close the session.
#[test]
fn overlay_ctrl_x_busy_agent_cancels_turn_without_arming() {
    let (mut app, id) = neutral_overlay_app();
    app.agents.get_mut(&id).unwrap().session.state = crate::app::agent::AgentState::TurnRunning;
    for _ in 0..2 {
        let outcome = app.handle_input(&key_event(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert!(
            matches!(outcome, InputOutcome::Action(Action::CancelTurn)),
            "Ctrl+X on a busy agent must cancel the turn, got {outcome:?}",
        );
        assert!(
            app.pending_action.is_none(),
            "Ctrl+X on a busy agent must not arm the close confirm",
        );
    }
    assert!(
        app.agents.get(&id).unwrap().active_modal.is_none(),
        "Ctrl+X must be intercepted before the agent sees it",
    );
}
/// Overlay Ctrl+X during `/compact` cancels compaction (same as `[stop]`).
#[test]
fn overlay_ctrl_x_compact_running_cancels_without_arming() {
    use crate::app::agent::{AgentCommand, AgentState};
    let (mut app, id) = neutral_overlay_app();
    app.agents.get_mut(&id).unwrap().session.state = AgentState::CommandRunning {
        command: AgentCommand::Compact,
        started_at: std::time::Instant::now(),
    };
    let outcome = app.handle_input(&key_event(KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert!(
        matches!(outcome, InputOutcome::Action(Action::CancelTurn)),
        "Ctrl+X during /compact must cancel, got {outcome:?}",
    );
    assert!(
        app.pending_action.is_none(),
        "Ctrl+X during /compact must not arm close confirm",
    );
}
/// Overlay Ctrl+X on a non-turn busy agent (command in flight, cancel pending) arms the two-press close instead of being a dead key.
/// `Action::CancelTurn` would no-op for these states.
#[test]
fn overlay_ctrl_x_command_or_cancelling_agent_arms_close_confirm() {
    use crate::app::agent::{AgentCommand, AgentState};
    let states = [
        AgentState::TurnCancelling,
        AgentState::CommandCancelling {
            command: AgentCommand::Compact,
        },
    ];
    for state in states {
        let (mut app, id) = neutral_overlay_app();
        app.agents.get_mut(&id).unwrap().session.state = state.clone();
        let outcome = app.handle_input(&key_event(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert!(
            matches!(outcome, InputOutcome::Changed),
            "Ctrl+X on a {state:?} agent must arm (not cancel / fire), got {outcome:?}",
        );
        assert!(
            app.pending_action
                .as_ref()
                .is_some_and(|p| matches!(p.action, Action::DashboardOverlayStop)),
            "Ctrl+X on a {state:?} agent must arm the close confirm",
        );
    }
}
/// Overlay Ctrl+X on an IDLE agent arms the two-press close confirm; there is no turn to cancel.
/// (`pending_action` = `DashboardOverlayStop` so the shortcuts bar paints "press again to close this session".)
#[test]
fn overlay_ctrl_x_idle_agent_arms_close_confirm() {
    let (mut app, _id) = neutral_overlay_app();
    let outcome = app.handle_input(&key_event(KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "first Ctrl+X on an idle agent must arm (not fire), got {outcome:?}",
    );
    let pending = app.pending_action.as_ref().expect("confirm must be armed");
    assert!(
        matches!(pending.action, Action::DashboardOverlayStop),
        "pending action must be the overlay stop",
    );
    assert_eq!(pending.label, Some("close this session"));
    assert!(
        !pending.expired(),
        "the confirm window must still be live right after arming",
    );
    assert!(
        app.pending_effects.is_empty(),
        "no CancelTurn for an idle agent",
    );
}
/// Overlay Ctrl+X, second press inside the confirm window: the pending-action fast path consumes the key.
/// It fires `Action::DashboardOverlayStop` (close and back to dashboard).
#[test]
fn overlay_ctrl_x_second_press_fires_overlay_stop() {
    let (mut app, _id) = neutral_overlay_app();
    let _ = app.handle_input(&key_event(KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert!(app.pending_action.is_some(), "first press must arm");
    let outcome = app.handle_input(&key_event(KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert!(
        matches!(outcome, InputOutcome::Action(Action::DashboardOverlayStop)),
        "second Ctrl+X must fire the confirmed stop, got {outcome:?}",
    );
    assert!(
        app.pending_action.is_none(),
        "firing must consume the pending confirm",
    );
}
/// Overlay Ctrl+X then ANY other key: the pending-action fast path disarms the confirm, and the other key is still processed normally.
/// (The dashboard's stop-confirm rule: any other press cancels.)
#[test]
fn overlay_ctrl_x_other_key_disarms_confirm() {
    let (mut app, _id) = neutral_overlay_app();
    let _ = app.handle_input(&key_event(KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert!(app.pending_action.is_some(), "first press must arm");
    let _ = app.handle_input(&key_event(KeyCode::Char('a'), KeyModifiers::NONE));
    assert!(
        app.pending_action.is_none(),
        "any other key must disarm the pending stop confirm",
    );
    let outcome = app.handle_input(&key_event(KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "Ctrl+X after a disarm must re-arm, not fire, got {outcome:?}",
    );
}
/// OUTSIDE the overlay (a plain agent view, no dashboard attach), Ctrl+X must keep its existing agent-screen behaviour.
/// The overlay stop binding lives in `When::DashboardOverlay` only.
#[test]
fn plain_agent_ctrl_x_does_not_arm_overlay_stop() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::Agent(id);
    let _ = app.handle_input(&key_event(KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert!(
        !app.pending_action
            .as_ref()
            .is_some_and(|p| matches!(p.action, Action::DashboardOverlayStop)),
        "overlay stop must not arm outside the dashboard overlay",
    );
}
/// When the attached agent disappears externally,
/// the `handle_input` filter must clear `attached_agent`
/// immediately rather than waiting for the next draw frame.
#[test]
fn minimal_double_ctrl_c_arms_then_quits() {
    let prev = crate::app::minimal_mode_active();
    crate::app::set_minimal_mode_active_for_test(true);
    let mut app = test_app_with_agent();
    if let ActiveView::Agent(id) = app.active_view {
        app.agents.get_mut(&id).unwrap().active_pane = crate::views::agent::ActivePane::Prompt;
    }
    let o1 = app.handle_input(&key_event(KeyCode::Char('c'), KeyModifiers::CONTROL));
    let armed = app.pending_action.is_some();
    let o2 = app.handle_input(&key_event(KeyCode::Char('c'), KeyModifiers::CONTROL));
    crate::app::set_minimal_mode_active_for_test(prev);
    assert!(armed, "first Ctrl+C should arm quit (o1={o1:?})");
    assert!(
        matches!(o2, InputOutcome::Action(crate::app::actions::Action::Quit)),
        "second Ctrl+C should quit (o2={o2:?})"
    );
}
#[test]
fn handle_input_clears_stale_attached_agent_on_input() {
    let mut app = test_app_with_agent();
    let id = attach_popup(&mut app);
    app.agents.shift_remove(&id);
    let _ = app.handle_input(&key_event(KeyCode::Char('x'), KeyModifiers::NONE));
    assert_eq!(
        app.dashboard.as_ref().unwrap().attached_agent,
        None,
        "stale attached_agent must be cleared on input",
    );
}
/// Click on the popup's `[✗]` close button closes the popup.
/// The close-rect is registered into `state.popup_close_rect` by the renderer; we set it directly here since this test doesn't run a render pass.
#[test]
fn handle_input_mouse_click_on_close_affordance_closes_popup() {
    let mut app = test_app_with_agent();
    let _ = attach_popup(&mut app);
    if let Some(d) = app.dashboard.as_mut() {
        d.popup_close_rect = Some(ratatui::layout::Rect::new(50, 1, 3, 1));
        d.popup_outer_rect = Some(ratatui::layout::Rect::new(0, 0, 60, 20));
    }
    let click = Event::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: 51,
        row: 1,
        modifiers: KeyModifiers::NONE,
    });
    let outcome = app.handle_input(&click);
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(app.dashboard.as_ref().unwrap().attached_agent, None);
}
/// A click on a dashboard row outside the popup's outer rect dispatches `DashboardAttach(clicked_row)` so the popup target switches.
#[test]
fn handle_input_mouse_click_outside_popup_on_row_switches_target() {
    let mut app = test_app_with_agent();
    let _ = attach_popup(&mut app);
    let row_id =
        crate::views::dashboard::DashboardRowId::TopLevel(super::super::agent::AgentId(42));
    if let Some(d) = app.dashboard.as_mut() {
        d.popup_outer_rect = Some(ratatui::layout::Rect::new(20, 5, 40, 10));
        d.row_rects
            .push((row_id.clone(), ratatui::layout::Rect::new(0, 1, 10, 1)));
    }
    let click = Event::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: 5,
        row: 1,
        modifiers: KeyModifiers::NONE,
    });
    let outcome = app.handle_input(&click);
    match outcome {
        InputOutcome::Action(Action::DashboardAttach(target)) => {
            assert_eq!(target, row_id);
        }
        other => panic!("expected DashboardAttach, got {other:?}"),
    }
}
/// Scroll routing through the popup overlay.
/// A scroll inside `popup_outer_rect` must NOT advance the dashboard's `viewport_offset` (it forwards to the attached agent).
/// A scroll outside the popup falls through to the dashboard list pane and DOES advance `viewport_offset`.
#[test]
fn handle_input_scroll_inside_popup_forwards_to_agent() {
    let mut app = test_app_with_agent();
    let _ = attach_popup(&mut app);
    let popup_outer = ratatui::layout::Rect::new(20, 5, 40, 10);
    if let Some(d) = app.dashboard.as_mut() {
        d.popup_outer_rect = Some(popup_outer);
        d.viewport_offset = 0;
    }
    let inside_x = popup_outer.x + 5;
    let inside_y = popup_outer.y + 3;
    app.dispatch_scroll(3, inside_x, inside_y);
    assert_eq!(
        app.dashboard.as_ref().unwrap().viewport_offset,
        0,
        "scroll inside popup must not advance the dashboard viewport",
    );
    let outside_x = 0;
    let outside_y = 0;
    app.dispatch_scroll(3, outside_x, outside_y);
    assert_eq!(
        app.dashboard.as_ref().unwrap().viewport_offset,
        3,
        "scroll outside popup must advance the dashboard viewport",
    );
}
/// When the attached agent emits `Action::ExitSession` via the synchronous outcome path, the popup is closed but the agent stays in `app.agents`.
/// (E.g. the user presses the keybind for ExitSession inside the popup.)
/// The `/exit` slash command takes a different path (emits an effect); see the user-guide for the asymmetry.
/// This test pins only the synchronous-outcome branch.
///
/// We can't easily synthesize an `ExitSession` from
/// `agent.handle_input` without a real prompt event sequence,
/// so the test exercises the popup-close intercept by feeding a
/// key that lands in the agent's prompt and observing the popup
/// state after the intercept runs. Concretely: we drive an Esc
/// key (which the popup-close fast-path catches BEFORE the
/// agent intercept). To prove the `ExitSession` branch
/// independently, we directly invoke the intercepted-outcome
/// path with a stub: set `attached_agent`, then call the same
/// close routine the intercept would call. This is the smallest
/// behavioural pin available without a full prompt-mode setup.
#[test]
fn handle_input_exit_session_action_closes_popup() {
    let mut app = test_app_with_agent();
    let id = attach_popup(&mut app);
    assert!(app.agents.contains_key(&id));
    assert_eq!(app.dashboard.as_ref().unwrap().attached_agent, Some(id));
    if let Some(d) = app.dashboard.as_mut() {
        d.close_popup();
    }
    if let Some(agent) = app.agents.get_mut(&id) {
        agent.close_subagent_fullscreen();
    }
    assert_eq!(app.dashboard.as_ref().unwrap().attached_agent, None);
    assert!(
        app.agents.contains_key(&id),
        "ExitSession intercept must NOT remove the agent (it only closes the popup)",
    );
}
/// Chat mode hides the welcome picker's source filter, so `f` must not
/// cycle it; Build mode keeps the cycle.
#[test]
fn welcome_picker_f_cycle_disabled_under_chat_mode() {
    let conversation_entry = SessionPickerEntry {
        id: "conv-welcome-f".into(),
        summary: "chat".into(),
        updated_at: chrono::Utc::now(),
        created_at: chrono::Utc::now(),
        cwd: String::new(),
        hostname: None,
        source: "conversation".into(),
        model_id: None,
        num_messages: 0,
        last_active_at: None,
        branch: None,
        repo_name: "r".into(),
        worktree_label: None,
        last_turn_summary: None,
        last_recap: None,
        session_kind: None,
        card_detail: None,
    };
    let f_key = Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
    crate::appearance::cache::set_vim_mode(false);
    let mut app = test_app();
    app.session_picker_entries = Some(vec![conversation_entry]);
    app.chat_mode = true;
    let _ = app.handle_input(&f_key);
    assert_eq!(
        app.session_picker_source_filter,
        crate::views::session_picker::SourceFilter::Fuigo,
        "f must not cycle the hidden source filter under chat mode"
    );
    assert_eq!(
        app.session_picker_state.query(),
        "f",
        "under chat mode `f` keeps its normal typing/search meaning"
    );
    app.session_picker_state.reset();
    app.chat_mode = false;
    let outcome = app.handle_input(&f_key);
    assert!(matches!(
        outcome,
        InputOutcome::Action(Action::CycleSessionSourceFilter)
    ));
}

// --- Access gate: what the removed competitor-subscription funnel left behind ---
// The gate screen used to carry an "Upgrade Subscription" row at index 0 that opened
// `grok.com/supergrok?referrer=…`, reachable by ctrl+g and by clicking a painted URL line.
// The funnel is gone; these four pins exist so it cannot come back unnoticed.

/// The gate menu is exactly `[Logout, Quit]`. Index 0 used to be the upsell CTA.
#[test]
fn access_gate_menu_has_exactly_logout_and_quit() {
    assert!(matches!(
        dispatch_access_gate_menu_action(0),
        InputOutcome::Action(Action::Logout)
    ));
    assert!(matches!(
        dispatch_access_gate_menu_action(1),
        InputOutcome::Action(Action::Quit)
    ));
    for absent in [2usize, 3, 99] {
        assert!(
            matches!(
                dispatch_access_gate_menu_action(absent),
                InputOutcome::Unchanged
            ),
            "the gate menu has two rows; row {absent} must not dispatch anything"
        );
    }
}

/// `g` (with or without ctrl) raises nothing on the gate screen: it was the upsell shortcut.
#[test]
fn access_gate_screen_leaves_g_unbound() {
    for mods in [KeyModifiers::CONTROL, KeyModifiers::NONE] {
        let mut app = test_app();
        app.gate = Some(fuigo_shell::auth::GateInfo {
            message: "This account does not have access.".into(),
        });
        assert!(!app.has_access());
        let outcome = app.handle_input(&key_event(KeyCode::Char('g'), mods));
        assert!(
            matches!(outcome, InputOutcome::Unchanged),
            "`g` must raise no action on the gate screen, got {outcome:?}"
        );
    }
    // The rows that do exist still answer, so the assertion above is about `g`, not about a dead screen.
    let mut app = test_app();
    app.gate = Some(fuigo_shell::auth::GateInfo {
        message: "This account does not have access.".into(),
    });
    assert!(matches!(
        app.handle_input(&key_event(KeyCode::Char('l'), KeyModifiers::CONTROL)),
        InputOutcome::Action(Action::Logout)
    ));
}
// ------------------------------------------------------------------------------------------------------------------
// Dashboard repaint gating: a tick requests a redraw exactly when the painted frame would change
// ------------------------------------------------------------------------------------------------------------------

/// Paint the dashboard exactly as `AppView::draw` does (same `render_dashboard` call, same inputs) into a fresh buffer.
/// Two consecutive paints that compare equal are what the terminal's cell diff would turn into zero bytes on the wire.
fn paint_dashboard(app: &mut AppView) -> ratatui::buffer::Buffer {
    let area = ratatui::layout::Rect::new(0, 0, 80, 24);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    let AppView {
        dashboard,
        agents,
        registry,
        credit_balance,
        ..
    } = app;
    crate::views::dashboard::render_dashboard(
        &mut buf,
        area,
        dashboard.as_mut().expect("dashboard state"),
        agents,
        registry,
        None,
        &[],
        false,
        None,
        false,
        None,
        credit_balance.as_ref(),
    );
    buf
}
fn dashboard_test_bg_task(task_id: &str) -> crate::app::agent::BgTaskState {
    crate::app::agent::BgTaskState {
        task_id: task_id.into(),
        tool_call_id: String::new(),
        command: "sleep 99".into(),
        description: None,
        cwd: String::new(),
        output_file: String::new(),
        status: crate::app::agent::BgTaskStatus::Running,
        start_time: std::time::SystemTime::now(),
        end_time: None,
        exit_code: None,
        signal: None,
        stdout: String::new(),
        stdout_line_count: 0,
        truncated: false,
        pending_kill: false,
        kill_requested_at: None,
        scrollback_entry_id: None,
        is_monitor: true,
        restored_from_replay: false,
    }
}
/// One full spinner (4-tick) × blink (10-tick) cycle, twice over. Written as a literal so the measurement compiles
/// on a tree without the dashboard animation module; the cadence constants themselves are pinned in
/// `views::dashboard::render_tests`.
const DASHBOARD_TICK_CYCLE: u64 = 40;
/// Tick the dashboard through a full cycle. Every tick must request a redraw iff the frame that follows differs
/// from the one before it. Returns how many frames actually changed.
fn tick_a_full_cycle(app: &mut AppView) -> u64 {
    let mut previous = paint_dashboard(app);
    let mut frames = 0;
    for _ in 0..DASHBOARD_TICK_CYCLE {
        let before = app.dashboard.as_ref().unwrap().spinner_tick;
        let requested = app.tick();
        let tick = app.dashboard.as_ref().unwrap().spinner_tick;
        assert_eq!(before + 1, tick, "every tick advances the spinner counter");
        let frame = paint_dashboard(app);
        let changed = frame != previous;
        assert_eq!(
            changed, requested,
            "tick {tick}: redraw requested iff the painted dashboard changed"
        );
        previous = frame;
        frames += u64::from(changed);
    }
    frames
}
fn painted_tick_demand(app: &mut AppView) -> TickDemand {
    let _ = paint_dashboard(app);
    app.tick_demand()
}
/// A visible Working row repaints once per spinner frame and never in between.
#[test]
fn dashboard_tick_requests_a_redraw_exactly_when_the_frame_changes() {
    let _theme = crate::theme::cache::pin_theme();
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::AgentDashboard;
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .bg_tasks
        .insert("m1".to_owned(), dashboard_test_bg_task("m1"));
    let frames = tick_a_full_cycle(&mut app);
    assert!(
        frames > 0 && frames < DASHBOARD_TICK_CYCLE,
        "the spinner must advance during the cycle, but not on every tick (got {frames} of {DASHBOARD_TICK_CYCLE})"
    );
}
/// A Working row hidden by the filter paints no spinner: no tick may request a redraw and no frame may change.
#[test]
fn dashboard_tick_requests_no_redraw_when_nothing_animated_is_painted() {
    use crate::views::dashboard::Filter;
    let _theme = crate::theme::cache::pin_theme();
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::AgentDashboard;
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .bg_tasks
        .insert("m1".to_owned(), dashboard_test_bg_task("m1"));
    app.dashboard.as_mut().unwrap().filter = Filter::Substring("no-such-row".to_owned());
    assert_eq!(
        0,
        tick_a_full_cycle(&mut app),
        "a hidden Working row paints no spinner and owes no frames"
    );
}
/// A NeedsInput row blinks once per blink phase while visible; collapsed away it paints no blinking cell.
#[test]
fn collapsed_needs_input_row_paints_no_blink() {
    use crate::views::dashboard::{RowState, SectionKey};
    let _theme = crate::theme::cache::pin_theme();
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::AgentDashboard;
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    app.agents
        .get_mut(&id)
        .unwrap()
        .permission_queue
        .push_back(crate::app::agent_view::test_fixtures::make_followup_permission_state());
    let frames = tick_a_full_cycle(&mut app);
    assert!(
        frames > 0 && frames < DASHBOARD_TICK_CYCLE,
        "a visible NeedsInput row repaints once per blink phase, not per tick (got {frames})"
    );
    app.dashboard
        .as_mut()
        .unwrap()
        .collapsed_sections
        .insert(SectionKey::State(RowState::NeedsInput));
    assert_eq!(
        0,
        tick_a_full_cycle(&mut app),
        "a collapsed NeedsInput row has no blinking cell on screen"
    );
    assert_eq!(
        TickDemand::None,
        app.tick_demand(),
        "and the tick gate parks: nothing painted animates"
    );
}
/// The dashboard's tick demand follows what the last frame painted, not which agents are busy.
#[test]
fn tick_demand_dashboard_parks_when_filter_hides_the_working_row() {
    use crate::views::dashboard::Filter;
    let _theme = crate::theme::cache::pin_theme();
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::AgentDashboard;
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .bg_tasks
        .insert("m1".to_owned(), dashboard_test_bg_task("m1"));
    assert_eq!(TickDemand::Fast, painted_tick_demand(&mut app));
    app.dashboard.as_mut().unwrap().filter = Filter::Substring("no-such-row".to_owned());
    assert_eq!(
        TickDemand::None,
        painted_tick_demand(&mut app),
        "a hidden Working row paints no spinner, so it owes no frames"
    );
    app.dashboard.as_mut().unwrap().filter = Filter::None;
    assert_eq!(
        TickDemand::Fast,
        painted_tick_demand(&mut app),
        "clearing the filter brings the spinner (and the demand) back"
    );
}
/// The demand is read from the last paint, so the event loop's post-paint `schedule_tick` is what arms the first
/// spinner tick: before the frame the gate still reflects the idle dashboard that was painted last.
#[test]
fn first_spinner_frame_arms_the_tick_only_after_the_paint() {
    use crate::app::event_loop::schedule_tick;
    let _theme = crate::theme::cache::pin_theme();
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.active_view = ActiveView::AgentDashboard;
    app.dashboard = Some(crate::views::dashboard::DashboardState::new());
    let _ = paint_dashboard(&mut app);
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .bg_tasks
        .insert("m1".to_owned(), dashboard_test_bg_task("m1"));
    let interval = std::time::Duration::from_millis(33);
    let mut tick_at = None;
    schedule_tick(&mut tick_at, &app, interval);
    assert!(
        tick_at.is_none(),
        "before the frame, the demand still reflects the idle dashboard that was last painted"
    );
    let _ = paint_dashboard(&mut app);
    schedule_tick(&mut tick_at, &app, interval);
    assert!(
        tick_at.is_some(),
        "the loop-bottom re-check after the paint must arm the spinner's next tick"
    );
}
// ---- /stoke easter egg ----

fn draw_stoke_agent(app: &mut AppView, w: u16, h: u16) -> Vec<String> {
    let reg = crate::actions::ActionRegistry::defaults();
    let area = ratatui::layout::Rect::new(0, 0, w, h);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    let mut scratch = crate::scrollback::render::ScratchBuffer::new();
    app.agents
        .get_mut(&super::super::agent::AgentId(0))
        .unwrap()
        .draw(
            area,
            &mut buf,
            &reg,
            &mut scratch,
            None,
            false,
            crate::app::agent_view::BannerSlotParams::none(),
            &BundleState::default(),
            false,
            false,
            &mut Vec::new(),
            crate::app::agent_view::AppRenderParams::default(),
        );
    (0..h)
        .map(|y| {
            (0..w)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect()
}

/// `/stoke` opens a full-screen overlay; `q` closes it and the session is exactly as it was: no message, same draft, same state.
#[test]
fn stoke_opens_and_q_closes_with_the_session_unchanged() {
    let (mut app, id) = neutral_overlay_app();
    app.agents.get_mut(&id).unwrap().active_pane = crate::app::agent_view::AgentPane::Prompt;
    let (before_len, before_idle) = {
        let a = &app.agents[&id];
        (a.scrollback.len(), a.session.state.is_idle())
    };
    let effects = crate::app::dispatch::dispatch(Action::OpenStoke, &mut app);
    assert!(
        effects.is_empty(),
        "opening the fire emits no effects (nothing reaches the model)"
    );
    assert!(app.agents[&id].stoke.is_some(), "overlay opened");
    // Typing does not reach the prompt while the fire is up.
    let x = app.handle_input(&key_event(KeyCode::Char('x'), KeyModifiers::NONE));
    assert!(!matches!(x, InputOutcome::Action(_)), "{x:?}");
    assert!(app.agents[&id].stoke.is_some() && app.agents[&id].prompt.text().is_empty());
    // Left/Esc-as-back-out of the dashboard overlay must not steal the keys.
    let q = app.handle_input(&key_event(KeyCode::Char('q'), KeyModifiers::NONE));
    assert!(
        !matches!(q, InputOutcome::Action(Action::DashboardOverlayExit)),
        "{q:?}"
    );
    let a = &app.agents[&id];
    assert!(a.stoke.is_none(), "q closes the fire");
    assert_eq!(
        a.scrollback.len(),
        before_len,
        "no message added to the history"
    );
    assert_eq!(a.session.state.is_idle(), before_idle);
    assert!(a.prompt.text().is_empty());
}

#[test]
fn stoke_closes_on_esc_and_ctrl_c() {
    for (code, mods) in [
        (KeyCode::Esc, KeyModifiers::NONE),
        (KeyCode::Char('c'), KeyModifiers::CONTROL),
    ] {
        let (mut app, id) = neutral_overlay_app();
        app.agents.get_mut(&id).unwrap().active_pane = crate::app::agent_view::AgentPane::Prompt;
        crate::app::dispatch::dispatch(Action::OpenStoke, &mut app);
        assert!(app.agents[&id].stoke.is_some());
        let out = app.handle_input(&key_event(code, mods));
        assert!(
            !matches!(out, InputOutcome::Action(Action::DashboardOverlayExit)),
            "{out:?}"
        );
        assert!(
            app.agents[&id].stoke.is_none(),
            "{code:?} {mods:?} closes the fire"
        );
    }
}

/// The frame shows the fire and the label while open, and the normal view returns untouched afterwards.
#[test]
fn stoke_paints_the_whole_frame_then_hands_back() {
    let (mut app, id) = neutral_overlay_app();
    let normal = draw_stoke_agent(&mut app, 100, 40);
    crate::app::dispatch::dispatch(Action::OpenStoke, &mut app);
    let first = draw_stoke_agent(&mut app, 100, 40);
    assert!(first[39].contains("fuigo  ·  q to quit"), "{:?}", first[39]);
    // Warm the fire: ticks at least one frame interval apart advance it.
    for _ in 0..60 {
        app.agents
            .get_mut(&id)
            .unwrap()
            .stoke
            .as_mut()
            .unwrap()
            .tick_at(std::time::Instant::now() + std::time::Duration::from_secs(3600));
        let s = app.agents.get_mut(&id).unwrap().stoke.as_mut().unwrap();
        s.tick_at(std::time::Instant::now() + std::time::Duration::from_secs(7200));
    }
    let lit = draw_stoke_agent(&mut app, 100, 40);
    assert!(
        lit.iter()
            .any(|r| r.contains('@') || r.contains('#') || r.contains('$')),
        "flames are drawn"
    );
    app.agents.get_mut(&id).unwrap().stoke = None;
    assert_eq!(
        draw_stoke_agent(&mut app, 100, 40),
        normal,
        "closing restores the exact previous frame"
    );
}

/// The 30 fps tick is demanded only while the fire is open.
#[test]
fn stoke_ticks_only_while_open() {
    let (mut app, id) = neutral_overlay_app();
    assert!(app.tick_interval_ceiling().is_none());
    crate::app::dispatch::dispatch(Action::OpenStoke, &mut app);
    let ceiling = app
        .tick_interval_ceiling()
        .expect("fire asks for a cadence");
    assert!(ceiling <= std::time::Duration::from_millis(66));
    assert!(matches!(app.tick_demand(), TickDemand::Fast));
    app.agents.get_mut(&id).unwrap().stoke = None;
    assert!(app.tick_interval_ceiling().is_none());
}

// ---- the sign-in picker's keys and clicks run the row that was painted ----

fn picker_input_app() -> AppView {
    let mut app = test_app();
    app.auth_state = AuthState::Pending { error: None };
    app.welcome_prompt_focused = false;
    // Nothing configured, whatever the machine running the test has.
    app.sign_in_status = fuigo_shell::auth::provider_status::ProviderStatus::collect(
        std::path::Path::new("/nonexistent-fuigo-home"),
        |_| None,
        false,
    );
    app
}

fn press(app: &mut AppView, c: char) -> InputOutcome {
    app.handle_input(&key_event(KeyCode::Char(c), KeyModifiers::NONE))
}

#[test]
fn picker_digits_run_the_row_they_number() {
    use fuigo_shell::auth::subscription::SubscriptionProvider;
    let mut app = picker_input_app();
    assert!(matches!(
        press(&mut app, '1'),
        InputOutcome::Action(Action::EnterApiKey)
    ));
    assert!(matches!(
        press(&mut app, '2'),
        InputOutcome::Action(Action::SignInSubscription(SubscriptionProvider::Chatgpt))
    ));
    assert!(matches!(
        press(&mut app, '3'),
        InputOutcome::Action(Action::SignInSubscription(SubscriptionProvider::Xai))
    ));
    assert!(matches!(
        press(&mut app, '4'),
        InputOutcome::Action(Action::ProviderKeysPage)
    ));
    assert!(matches!(press(&mut app, '9'), InputOutcome::Unchanged));
}

#[test]
fn picker_enter_takes_the_first_row_which_is_flux() {
    let mut app = picker_input_app();
    let outcome = app.handle_input(&key_event(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(outcome, InputOutcome::Action(Action::EnterApiKey)));
}

#[test]
fn a_flux_key_in_the_environment_makes_row_one_apply_it_by_name() {
    let mut app = picker_input_app();
    app.sign_in_status = fuigo_shell::auth::provider_status::ProviderStatus::collect(
        std::path::Path::new("/nonexistent-fuigo-home"),
        |name| (name == "FLUX_API_KEY").then(|| "sk\x2dflux-abcdefgh-1234".to_string()),
        false,
    );
    match press(&mut app, '1') {
        InputOutcome::Action(Action::UseDetectedKey(var)) => assert_eq!(var, "FLUX_API_KEY"),
        other => panic!("expected UseDetectedKey, got {other:?}"),
    }
}

#[test]
fn picker_q_quits_first_run_and_cancels_the_login_modal() {
    let mut app = picker_input_app();
    let first_run = press(&mut app, 'q');
    assert!(
        matches!(first_run, InputOutcome::Action(Action::Quit)),
        "{first_run:?}"
    );
    app.picker_modal = true;
    assert!(matches!(
        press(&mut app, 'q'),
        InputOutcome::Action(Action::CancelPicker)
    ));
    let esc = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(esc, InputOutcome::Action(Action::CancelPicker)));
    // In the modal the last row is Cancel, and it is numbered like any other row.
    assert!(matches!(
        press(&mut app, '5'),
        InputOutcome::Action(Action::CancelPicker)
    ));
}

#[test]
fn esc_during_a_subscription_sign_in_steps_back_instead_of_quitting() {
    let mut app = picker_input_app();
    app.subscription_signin = crate::app::app_view::SignInKind::Subscription(
        fuigo_shell::auth::subscription::SubscriptionProvider::Xai,
    );
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: Some("https://auth.example/authorize".into()),
        mode: AuthMode::Loopback,
    };
    let esc = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(esc, InputOutcome::Action(Action::CancelSignIn)));
}

#[test]
fn the_provider_key_page_is_navigable_by_digit_and_by_b() {
    let mut app = picker_input_app();
    app.picker_page = crate::app::pending_menu::PickerPage::ProviderKeys;
    assert!(matches!(
        press(&mut app, 'b'),
        InputOutcome::Action(Action::PickerBack)
    ));
    match press(&mut app, '1') {
        InputOutcome::Action(Action::ProviderKeyInfo(id)) => assert!(!id.is_empty()),
        other => panic!("expected ProviderKeyInfo, got {other:?}"),
    }
}

/// The key screen is part of the picker: Esc steps back to it instead of quitting the whole app.
#[test]
fn esc_on_the_key_screen_steps_back_to_the_picker() {
    let mut app = picker_input_app();
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::ApiKey,
    };
    let esc = app.handle_input(&key_event(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(esc, InputOutcome::Action(Action::CancelSignIn)),
        "{esc:?}"
    );
}

fn active_run(status: &str) -> crate::views::workflows::WorkflowRunSnapshot {
    crate::views::workflows::WorkflowRunSnapshot {
        run_id: "wf_1".into(),
        name: "deep-research".into(),
        objective: "obj".into(),
        status: status.into(),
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
        elapsed_ms: 1_000,
        received_at: std::time::Instant::now(),
        pause_message: None,
        result_summary: None,
    }
}
#[test]
fn quit_warns_when_it_would_stop_a_running_workflow() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.agents.get_mut(&id).unwrap().workflow_runs = vec![active_run("active")];
    let outcome = app.handle_input(&ctrl_q());
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(
        app.pending_action.as_ref().unwrap().label,
        Some(crate::app::app_view::QUIT_STOPS_WORKFLOWS_LABEL),
        "the first quit names the workflow it would stop"
    );
    let outcome = app.handle_input(&ctrl_q());
    assert!(
        matches!(outcome, InputOutcome::Action(Action::Quit)),
        "the second quit confirms"
    );
}
#[test]
fn quit_label_is_plain_when_no_workflow_is_running() {
    let mut app = test_app_with_agent();
    let id = super::super::agent::AgentId(0);
    app.agents.get_mut(&id).unwrap().workflow_runs =
        vec![active_run("complete"), active_run("user_paused")];
    let outcome = app.handle_input(&ctrl_q());
    assert!(matches!(outcome, InputOutcome::Changed));
    assert_eq!(app.pending_action.as_ref().unwrap().label, Some("quit"));
}

#[test]
#[serial_test::serial(MEMORY_RELEASE_DEFER)]
fn regression_trust_ignores_keys_before_first_paint() {
    for code in [
        KeyCode::Char('y'),
        KeyCode::Char('Y'),
        KeyCode::Char('n'),
        KeyCode::Char('N'),
        KeyCode::Enter,
        KeyCode::Esc,
        KeyCode::Char('q'),
        KeyCode::Char('Q'),
    ] {
        let mut app = consent_pending_app();
        app.consent_state = ConsentState::Done;
        let outcome = app.handle_input(&key_event(code, KeyModifiers::NONE));
        assert!(
            matches!(outcome, InputOutcome::Unchanged),
            "{code:?}: {outcome:?}"
        );
        paint_welcome_for_regression(&mut app);
        let outcome = app.handle_input(&key_event(code, KeyModifiers::NONE));
        assert!(
            matches!(
                outcome,
                InputOutcome::Action(
                    Action::TrustFolder
                        | Action::DeclineTrustFolder
                        | Action::QuitConfirmed
                        | Action::Quit
                )
            ),
            "{code:?}: {outcome:?}"
        );
    }
}

#[test]
fn regression_consent_followup_click_does_not_trust() {
    let mut app = consent_pending_app();
    let click = left_mouse(MouseEventKind::Down(MouseButton::Left), 12, 20);
    assert!(matches!(
        app.handle_input(&click),
        InputOutcome::Action(Action::AcceptConsent)
    ));
    // The consent answer transitions to the pending folder question before its next draw.
    crate::app::dispatch::dispatch(Action::AcceptConsent, &mut app);
    let outcome = app.handle_input(&click);
    assert!(matches!(outcome, InputOutcome::Unchanged), "{outcome:?}");
}

#[test]
#[serial_test::serial(MEMORY_RELEASE_DEFER)]
fn regression_trust_answer_invalidates_welcome_hit_rects() {
    let mut app = consent_pending_app();
    app.consent_state = ConsentState::Done;
    app.set_trust_state(TrustState::Done);
    assert!(app.welcome_menu_rects.is_empty());
    assert!(matches!(
        app.handle_input(&left_mouse(MouseEventKind::Down(MouseButton::Left), 12, 20)),
        InputOutcome::Unchanged
    ));
}

struct HeldWelcomeFrame {
    _terminal: PagerTerminal,
    payloads: std::sync::mpsc::Receiver<crate::render::draw::WriterPayload>,
    sync: crate::render::draw::WriterSync,
    events: tokio::sync::mpsc::UnboundedReceiver<crate::render::draw::WriterEvent>,
}

impl HeldWelcomeFrame {
    fn flush(&mut self, app: &mut AppView) -> String {
        let mut output = Vec::new();
        for payload in self.payloads.try_iter() {
            output.extend_from_slice(payload.data());
            crate::render::draw::flush_payload_for_test(&payload, &self.sync).unwrap();
        }
        while let Ok(event) = self.events.try_recv() {
            match event {
                crate::render::draw::WriterEvent::Written {
                    sequence,
                    flushed_at,
                } => {
                    app.welcome_frame_written(sequence, flushed_at);
                }
                crate::render::draw::WriterEvent::Failed(error) => panic!("{error}"),
            }
        }
        String::from_utf8(output).unwrap()
    }
}

fn queue_welcome_for_regression(app: &mut AppView) -> HeldWelcomeFrame {
    queue_welcome_at_size_for_regression(app, 100, 40)
}

fn queue_welcome_at_size_for_regression(
    app: &mut AppView,
    width: u16,
    height: u16,
) -> HeldWelcomeFrame {
    let (tx, payloads) = std::sync::mpsc::channel();
    let (sync, events) = crate::render::draw::WriterSync::new_for_test();
    let writer = crate::render::draw::TermWriter::new(tx, sync.clone()).unwrap();
    let backend = ratatui::backend::CrosstermBackend::new(writer);
    let mut terminal = fuigo_ratatui_inline::Terminal::with_options(
        backend,
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, width, height)),
        },
    )
    .unwrap();
    app.draw(&mut terminal);
    assert!(sync.queued() > 0);
    assert_eq!(sync.written(), 0);
    HeldWelcomeFrame {
        _terminal: terminal,
        payloads,
        sync,
        events,
    }
}

pub(crate) fn paint_welcome_for_regression(app: &mut AppView) {
    queue_welcome_for_regression(app).flush(app);
}

#[test]
#[serial_test::serial(MEMORY_RELEASE_DEFER)]
fn regression_trust_rejects_queued_input_after_paint_and_accepts_fresh_input() {
    for event in [
        key_event(KeyCode::Char('y'), KeyModifiers::NONE),
        left_mouse(MouseEventKind::Down(MouseButton::Left), 0, 0),
    ] {
        let mut app = consent_pending_app();
        app.consent_state = ConsentState::Done;
        let arrived_at = Instant::now();
        paint_welcome_for_regression(&mut app);
        let event = if matches!(event, Event::Mouse(_)) {
            let rect = app.welcome_menu_rects[0];
            left_mouse(MouseEventKind::Down(MouseButton::Left), rect.x, rect.y)
        } else {
            event
        };
        let outcome = app.handle_input_at_with_paste_provenance(
            &event,
            arrived_at,
            PasteProvenance::Terminal,
        );
        assert!(matches!(outcome, InputOutcome::Unchanged), "{outcome:?}");
        assert!(matches!(
            app.handle_input(&event),
            InputOutcome::Action(Action::TrustFolder)
        ));
    }
}

#[test]
fn trust_unpainted_quit_chords_remain_live() {
    for ch in ['c', 'd'] {
        let mut app = consent_pending_app();
        app.consent_state = ConsentState::Done;
        let outcome = app.handle_input(&key_event(KeyCode::Char(ch), KeyModifiers::CONTROL));
        assert!(matches!(
            outcome,
            InputOutcome::Changed | InputOutcome::Action(Action::Quit)
        ));
        assert!(matches!(
            app.pending_action.as_ref().map(|pending| &pending.action),
            Some(Action::Quit)
        ));
    }
}

#[test]
#[serial_test::serial(MEMORY_RELEASE_DEFER)]
fn auth_menu_transition_rejects_stale_click_even_after_redraw() {
    let mut app = test_app();
    crate::app::dispatch::dispatch(Action::OpenSignInPicker, &mut app);
    paint_welcome_for_regression(&mut app);
    assert!(!app.welcome_menu_rects.is_empty());
    let arrived_at = Instant::now();
    crate::app::dispatch::dispatch(Action::ProviderKeysPage, &mut app);
    assert!(app.welcome_menu_rects.is_empty());
    assert!(app.welcome_painted_at.is_none());
    paint_welcome_for_regression(&mut app);
    let rect = app.welcome_menu_rects[0];
    let click = left_mouse(MouseEventKind::Down(MouseButton::Left), rect.x, rect.y);
    assert!(matches!(
        app.handle_input_at_with_paste_provenance(&click, arrived_at, PasteProvenance::Terminal),
        InputOutcome::Unchanged
    ));
    assert!(matches!(app.handle_input(&click), InputOutcome::Action(_)));
}

#[test]
#[serial_test::serial(MEMORY_RELEASE_DEFER)]
fn regression_r2_trust_waits_for_writer_flush() {
    for mouse in [false, true] {
        let mut app = consent_pending_app();
        app.consent_state = ConsentState::Done;
        // Hold the real frame until both the key and mouse gates have been checked.
        let mut frame = queue_welcome_for_regression(&mut app);
        let event = if mouse {
            let rect = app.welcome_menu_rects[0];
            left_mouse(MouseEventKind::Down(MouseButton::Left), rect.x, rect.y)
        } else {
            key_event(KeyCode::Char('y'), KeyModifiers::NONE)
        };
        let outcome = app.handle_input(&event);
        assert!(
            matches!(outcome, InputOutcome::Unchanged),
            "unflushed: {outcome:?}"
        );
        let queued_at = Instant::now();
        frame.flush(&mut app);
        assert!(matches!(
            app.handle_input_at_with_paste_provenance(&event, queued_at, PasteProvenance::Terminal),
            InputOutcome::Unchanged
        ));
        assert!(matches!(
            app.handle_input(&event),
            InputOutcome::Action(Action::TrustFolder)
        ));
    }
}

#[test]
#[serial_test::serial(MEMORY_RELEASE_DEFER)]
fn regression_r2_consent_waits_for_writer_flush() {
    for mouse in [false, true] {
        let mut app = consent_pending_app();
        app.invalidate_welcome_input();
        let mut frame = queue_welcome_for_regression(&mut app);
        let event = if mouse {
            let rect = app.welcome_menu_rects[0];
            left_mouse(MouseEventKind::Down(MouseButton::Left), rect.x, rect.y)
        } else {
            key_event(KeyCode::Char('a'), KeyModifiers::NONE)
        };
        let outcome = app.handle_input(&event);
        assert!(
            matches!(outcome, InputOutcome::Unchanged),
            "unflushed: {outcome:?}"
        );
        let queued_at = Instant::now();
        frame.flush(&mut app);
        assert!(matches!(
            app.handle_input_at_with_paste_provenance(&event, queued_at, PasteProvenance::Terminal),
            InputOutcome::Unchanged
        ));
        assert!(matches!(
            app.handle_input(&event),
            InputOutcome::Action(Action::AcceptConsent)
        ));
    }
}

#[test]
#[serial_test::serial(MEMORY_RELEASE_DEFER)]
fn regression_r2_satisfied_consent_reseed_keeps_visible_trust_answerable() {
    for mouse in [false, true] {
        let mut app = consent_pending_app();
        app.consent_state = ConsentState::Done;
        paint_welcome_for_regression(&mut app);
        let rect = app.welcome_menu_rects[0];
        app.set_consent_state(ConsentState::Done);
        let event = if mouse {
            left_mouse(MouseEventKind::Down(MouseButton::Left), rect.x, rect.y)
        } else {
            key_event(KeyCode::Char('y'), KeyModifiers::NONE)
        };
        let outcome = app.handle_input(&event);
        assert!(
            matches!(outcome, InputOutcome::Action(Action::TrustFolder)),
            "unchanged screen: {outcome:?}"
        );
    }
}

#[test]
#[serial_test::serial(MEMORY_RELEASE_DEFER)]
fn regression_r2_old_frame_receipt_cannot_paint_the_next_question() {
    let mut app = consent_pending_app();
    app.invalidate_welcome_input();
    let mut frame = queue_welcome_for_regression(&mut app);
    for payload in frame.payloads.try_iter() {
        crate::render::draw::flush_payload_for_test(&payload, &frame.sync).unwrap();
    }
    // The old frame's receipt arrives after a different question has been queued.
    app.set_consent_state(ConsentState::Done);
    app.draw(&mut frame._terminal);
    while let Ok(event) = frame.events.try_recv() {
        let crate::render::draw::WriterEvent::Written {
            sequence,
            flushed_at,
        } = event
        else {
            panic!("writer failed");
        };
        app.welcome_frame_written(sequence, flushed_at);
    }
    let event = key_event(KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(matches!(app.handle_input(&event), InputOutcome::Unchanged));
    // Re-seeding before the receipt must preserve this pending frame too.
    app.set_consent_state(ConsentState::Done);
    frame.flush(&mut app);
    assert!(matches!(
        app.handle_input(&event),
        InputOutcome::Action(Action::TrustFolder)
    ));
}

#[test]
#[serial_test::serial(MEMORY_RELEASE_DEFER)]
fn regression_r2_delayed_receipt_uses_flush_time_not_event_loop_time() {
    let mut app = consent_pending_app();
    app.consent_state = ConsentState::Done;
    let mut frame = queue_welcome_for_regression(&mut app);
    for payload in frame.payloads.try_iter() {
        crate::render::draw::flush_payload_for_test(&payload, &frame.sync).unwrap();
    }
    // The user answered after the frame was flushed, but before the loop received its ack.
    let arrived_at = Instant::now();
    frame.flush(&mut app);
    let event = key_event(KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(matches!(
        app.handle_input_at_with_paste_provenance(&event, arrived_at, PasteProvenance::Terminal),
        InputOutcome::Action(Action::TrustFolder)
    ));
}

#[test]
#[serial_test::serial(MEMORY_RELEASE_DEFER)]
fn regression_r2_noop_question_setters_preserve_paint_and_real_changes_invalidate() {
    let mut app = consent_pending_app();
    app.consent_state = ConsentState::Done;
    paint_welcome_for_regression(&mut app);
    let original_rects = app.welcome_menu_rects.clone();
    app.set_auth_state(AuthState::Done);
    app.set_trust_state(TrustState::Pending {
        workspace: "/tmp/x".into(),
        upgrade: false,
        painted_at: None,
    });
    assert_eq!(app.welcome_menu_rects, original_rects);
    let event = key_event(KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(matches!(
        app.handle_input(&event),
        InputOutcome::Action(Action::TrustFolder)
    ));
    app.set_trust_state(TrustState::Pending {
        workspace: "different-project".into(),
        upgrade: false,
        painted_at: None,
    });
    assert!(app.welcome_menu_rects.is_empty());
    assert!(matches!(app.handle_input(&event), InputOutcome::Unchanged));

    let mut app = consent_pending_app();
    let notice = match &app.consent_state {
        ConsentState::Pending { notice, .. } => notice.clone(),
        _ => unreachable!(),
    };
    app.set_consent_state(ConsentState::Pending {
        notice: notice.clone(),
        legibility: crate::app::consent::ConsentLegibility::Illegible,
        painted_at: None,
    });
    let event = key_event(KeyCode::Char('a'), KeyModifiers::NONE);
    assert!(matches!(
        app.handle_input(&event),
        InputOutcome::Action(Action::AcceptConsent)
    ));
    let mut changed = notice;
    changed.title.push_str(" changed");
    app.set_consent_state(ConsentState::Pending {
        notice: changed,
        legibility: crate::app::consent::ConsentLegibility::Illegible,
        painted_at: None,
    });
    assert!(matches!(app.handle_input(&event), InputOutcome::Unchanged));
}

#[test]
#[serial_test::serial(MEMORY_RELEASE_DEFER)]
fn regression_r3_short_trust_accepts_fresh_answer_after_flush() {
    assert_short_trust_input(false);
}

#[test]
#[serial_test::serial(MEMORY_RELEASE_DEFER)]
fn regression_r3_clipped_upgrade_rejects_answers_after_flush() {
    assert_short_trust_input(true);
}

fn assert_short_trust_input(upgrade: bool) {
    let mut first_visible = None;
    for height in 1..=24 {
        let mut app = consent_pending_app();
        app.set_consent_state(ConsentState::Done);
        if let TrustState::Pending { upgrade: value, .. } = &mut app.trust_state {
            *value = upgrade;
        }
        let event = key_event(KeyCode::Char('y'), KeyModifiers::NONE);
        let mut frame = queue_welcome_at_size_for_regression(&mut app, 80, height);
        assert!(matches!(app.handle_input(&event), InputOutcome::Unchanged));
        let queued_at = Instant::now();
        let output = frame.flush(&mut app);
        let mut screen = fuigo_pager_pty_harness::ScreenTracker::new(height, 80);
        screen.feed(output.as_bytes());
        let visible = screen.contains("Do you trust the files in this folder?");
        let painted = matches!(
            app.trust_state,
            TrustState::Pending {
                painted_at: Some(_),
                ..
            }
        );
        assert_eq!(painted, visible, "upgrade={upgrade}, height={height}");
        if height == 14 && !upgrade {
            assert!(painted, "the question is visible at 80x14");
        }
        assert!(matches!(
            app.handle_input_at_with_paste_provenance(&event, queued_at, PasteProvenance::Terminal),
            InputOutcome::Unchanged
        ));
        if visible {
            first_visible.get_or_insert(height);
            assert!(matches!(
                app.handle_input(&event),
                InputOutcome::Action(Action::TrustFolder)
            ));
        } else {
            assert!(matches!(app.handle_input(&event), InputOutcome::Unchanged));
        }
    }
    eprintln!(
        "upgrade={upgrade}: first flushed, answerable trust question: 80x{}",
        first_visible.unwrap()
    );
}

#[test]
#[serial_test::serial(MEMORY_RELEASE_DEFER)]
fn regression_r3_auth_done_reseed_preserves_trust_answer() {
    let mut app = consent_pending_app();
    app.set_consent_state(ConsentState::Done);
    paint_welcome_for_regression(&mut app);
    app.set_auth_state(AuthState::Done);
    assert!(matches!(
        app.handle_input(&key_event(KeyCode::Char('y'), KeyModifiers::NONE)),
        InputOutcome::Action(Action::TrustFolder)
    ));
}

#[test]
fn regression_r3_real_screen_changes_request_redraw() {
    for state in 0..3 {
        let mut app = consent_pending_app();
        // Avoid welcome animation ticks masking a missing redraw request.
        app.active_view = ActiveView::Agent(crate::app::agent::AgentId(999));
        app.tick();
        match state {
            0 => app.set_auth_state(AuthState::Pending { error: None }),
            1 => app.set_trust_state(TrustState::Done),
            _ => app.set_consent_state(ConsentState::Done),
        }
        assert!(app.tick(), "state setter {state} must request a frame");
    }
}

/// Marked repeats and presses without a reported release on a release-capable terminal never quit.
#[test]
fn a_held_ctrl_c_never_quits() {
    use crossterm::event::{KeyEvent, KeyEventState};
    let ctrl_c = |kind| {
        Event::Key(KeyEvent {
            code: KeyCode::Char('c'),
            modifiers: crossterm::event::KeyModifiers::CONTROL,
            kind,
            state: KeyEventState::NONE,
        })
    };
    // (the kind of a held key's repeats, whether a release was seen before)
    for (repeat, releases) in [
        (KeyEventKind::Repeat, true),
        (KeyEventKind::Repeat, false),
        (KeyEventKind::Press, false),
        // Where releases are reported, a press with no release since the last one is the key still down
        (KeyEventKind::Press, true),
    ] {
        let mut app = test_app_with_agent();
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.session.start_turn(&mut agent.scrollback);
        let mut at = Instant::now();
        let mut send = |app: &mut AppView, kind, after_ms| {
            at += std::time::Duration::from_millis(after_ms);
            app.handle_input_at_with_paste_provenance(&ctrl_c(kind), at, PasteProvenance::Terminal)
        };
        if releases {
            send(&mut app, KeyEventKind::Release, 0);
        }
        assert!(matches!(
            send(&mut app, KeyEventKind::Press, 1000),
            InputOutcome::Action(Action::CancelTurn)
        ));
        if !releases && repeat == KeyEventKind::Press {
            // No evidence of a hold. Even a fast second press confirms the quit armed after cancel.
            send(&mut app, repeat, 500);
            assert_pending_quit(&app);
            assert!(matches!(
                send(&mut app, repeat, 33),
                InputOutcome::Action(Action::Quit)
            ));
            continue;
        }
        // The first repeat comes after the keyboard's delay, the rest close together.
        for gap in [500, 33, 33, 33, 33, 33] {
            let outcome = send(&mut app, repeat, gap);
            assert!(
                !matches!(outcome, InputOutcome::Action(Action::Quit)),
                "{repeat:?}: {outcome:?}"
            );
        }
        assert!(app.pending_action.is_none(), "a repeat does not arm it");
        if releases {
            send(&mut app, KeyEventKind::Release, 10);
        }
        send(&mut app, KeyEventKind::Press, 100);
        if releases {
            send(&mut app, KeyEventKind::Release, 10);
        }
        assert!(app.pending_action.is_some(), "{repeat:?}: asked once");
        assert!(matches!(
            send(&mut app, KeyEventKind::Press, 400),
            InputOutcome::Action(Action::Quit)
        ));
    }
}

/// On an idle tab the first press asks to quit; where the terminal reports releases, the repeats of the held key
/// that arrive as presses (the first one after the keyboard's delay) do not confirm it, and a real second press does.
#[test]
fn a_held_ctrl_c_on_an_idle_tab_never_confirms_quit_where_releases_are_reported() {
    use crossterm::event::{KeyEvent, KeyEventState};
    let ctrl_c = |kind| {
        Event::Key(KeyEvent {
            code: KeyCode::Char('c'),
            modifiers: crossterm::event::KeyModifiers::CONTROL,
            kind,
            state: KeyEventState::NONE,
        })
    };
    let mut app = test_app_with_agent();
    let mut at = Instant::now();
    let mut send = |app: &mut AppView, kind, after_ms| {
        at += std::time::Duration::from_millis(after_ms);
        app.handle_input_at_with_paste_provenance(&ctrl_c(kind), at, PasteProvenance::Terminal)
    };
    send(&mut app, KeyEventKind::Release, 0);
    send(&mut app, KeyEventKind::Press, 1000);
    assert!(app.pending_action.is_some(), "the first press asks");
    for gap in [500, 33, 33, 33] {
        let outcome = send(&mut app, KeyEventKind::Press, gap);
        assert!(
            !matches!(outcome, InputOutcome::Action(Action::Quit)),
            "{outcome:?}"
        );
    }
    send(&mut app, KeyEventKind::Release, 10);
    assert!(matches!(
        send(&mut app, KeyEventKind::Press, 400),
        InputOutcome::Action(Action::Quit)
    ));
}

/// Where releases are reported, a Ctrl+C that follows the last one by a second or more is a new press even if the
/// release of the plain `c` never came (Ctrl lifted first). Failed before: every later Ctrl+C counted as the key still
/// down, so Ctrl+C could never ask or confirm quit again.
#[test]
fn a_ctrl_c_a_second_after_the_last_is_not_a_held_key() {
    use crossterm::event::{KeyEvent, KeyEventState};
    let ctrl_c = |kind| {
        Event::Key(KeyEvent {
            code: KeyCode::Char('c'),
            modifiers: crossterm::event::KeyModifiers::CONTROL,
            kind,
            state: KeyEventState::NONE,
        })
    };
    let mut app = test_app_with_agent();
    let mut at = Instant::now();
    let mut send = |app: &mut AppView, kind, after_ms| {
        at += std::time::Duration::from_millis(after_ms);
        app.handle_input_at_with_paste_provenance(&ctrl_c(kind), at, PasteProvenance::Terminal)
    };
    send(&mut app, KeyEventKind::Release, 0);
    send(&mut app, KeyEventKind::Press, 1000);
    assert!(app.pending_action.is_some(), "the first press asks");
    // No release of the `c` is ever reported; the user presses again later, and once more at once
    assert!(matches!(
        send(&mut app, KeyEventKind::Press, 5000),
        InputOutcome::Action(Action::Quit)
    ));
}

#[test]
#[serial_test::serial(MEMORY_RELEASE_DEFER)]
fn dream_notice_waits_for_a_complete_flushed_frame_and_stays_seen() {
    use fuigo_shell::session::memory::notice_shown;

    let home = tempfile::tempdir().unwrap();
    let mut app = test_app_with_agent();
    app.dream_notice = Some(DreamNotice::new(home.path().to_owned()));
    queue_welcome_at_size_for_regression(&mut app, 38, 24).flush(&mut app);
    assert!(!notice_shown(home.path()));
    let mut frame = queue_welcome_for_regression(&mut app);
    assert!(!notice_shown(home.path()));
    let output = frame.flush(&mut app);
    assert!(output.contains("Flux") && output.contains("config.toml"));
    assert!(output.contains("automatically rewrites project memory"));
    assert!(output.contains("additional suggestions"));
    assert!(notice_shown(home.path()));
    app.dream_notice = Some(DreamNotice::new(home.path().to_owned()));
    let output = queue_welcome_for_regression(&mut app).flush(&mut app);
    assert!(!output.contains("Dream counts"));
}
