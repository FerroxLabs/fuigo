//! Session loading, session pickers, and deep-search dispatchers.
use super::foreign::{
    dispatch_fetch_session_list, invalidate_foreign_picker, next_picker_list_generation,
};
use super::fork::build_child_fork_marker;
use super::lifecycle::{
    abandon_unused_empty_for_load, clear_startup_actions, dispatch_new_session_inner,
    dispatch_new_worktree_session, refuse_chat_mode_build_agent,
};
use super::picker_routing::{PickerRequest, PickerSeqKind, accept_picker_result};
use crate::acp::tracker::AcpUpdateTracker;
use crate::app::actions::{Action, Effect};
use crate::app::agent::{AgentCommand, AgentId, AgentSession, AgentState};
use crate::app::agent_view::AgentView;
use crate::app::app_view::AppView;
use crate::app::cancel_latency::TurnEnd;
use crate::app::dispatch::ctx::{
    SwitchCause, get_active_agent, get_active_agent_mut, switch_to_agent, with_active_agent,
};
use crate::app::dispatch::modes::inherit_auto_mode;
use crate::app::dispatch::prompt::{defer_to_open_reload_window, supersede_open_reload_window};
use crate::app::dispatch::queue::{maybe_drain_queue, note_peek_page_flip};
use crate::app::dispatch::router::dispatch;
use crate::app::dispatch::status::notify_session_ready;
use crate::app::dispatch::transcript::extensions_modal_tab_fetches;
use crate::scrollback::block::RenderBlock;
use crate::scrollback::blocks::SessionEvent;
use crate::views::session_picker_surface::SessionPickerHost;
use agent_client_protocol as acp;
/// Create a placeholder agent and load an existing session by ID.
///
/// `session_cwd` overrides the CWD in the `LoadSessionRequest`.
/// This is needed when resuming a session that was created in a different CWD (e.g., a worktree).
pub(in crate::app::dispatch) fn dispatch_load_session(
    app: &mut AppView,
    session_id: String,
    session_cwd: Option<std::path::PathBuf>,
    chat_kind: bool,
) -> Vec<Effect> {
    if !app.session_startup_allowed() {
        app.deferred_startup.session =
            Some(crate::app::session_startup::DeferredSessionStartup::Load {
                session_id,
                session_cwd,
                chat_kind,
            });
        return vec![];
    }
    dispatch_load_session_ungated(app, session_id, session_cwd, chat_kind)
}
/// Shown when `/resume` picks a session that is already open in a tab: the tab is focused instead of loading it again.
pub(in crate::app::dispatch) const SESSION_ALREADY_OPEN_NOTICE: &str =
    "That session is already open; switched to its tab";
/// Clear `session_id` from any existing agent that already owns the given session, then return a freshly constructed [`acp::SessionId`].
/// Without this, `find_session_match` finds the stale agent first (IndexMap insertion order) and routes ACP notifications to it, not the new agent.
pub(in crate::app::dispatch) fn clear_stale_session_id(
    app: &mut AppView,
    session_id: &str,
) -> acp::SessionId {
    let sid = acp::SessionId::new(session_id);
    for agent in app.agents.values_mut() {
        if agent.session.session_id.as_ref() == Some(&sid) {
            agent.unbind_session_id();
        }
    }
    sid
}
/// If a local agent already owns this id **and** matches kind, focus it.
///
/// - Kind: compare against the stamped form `chat_kind || app.chat_mode` (agents store that; the LoadSession arg is conversation-entry only).
///   Conversation vs Build still differs when sticky `--chat` is off.
/// - An eager `session_id` with a leftover load placeholder after `SessionLoadFailed` is not "open": reissue the load instead of focusing.
/// - Overlay: retarget when on the dashboard list, already in the overlay (attached matches visible), or attached already points at this agent.
///   Retargeting lets the switch activate the overlay with the correct `focus_row`.
pub(in crate::app::dispatch) fn focus_if_session_already_open(
    app: &mut AppView,
    session_id: &str,
    chat_kind: bool,
) -> Option<AgentId> {
    use crate::app::app_view::ActiveView;
    use crate::views::dashboard::DashboardRowId;
    let expected_kind = chat_kind || app.chat_mode;
    let existing_id = app.agents.iter().find_map(|(id, a)| {
        let sid_ok = a
            .session
            .session_id
            .as_ref()
            .is_some_and(|sid| &*sid.0 == session_id);
        if !sid_ok || a.chat_kind != expected_kind {
            return None;
        }
        if a.loading_placeholder_id.is_some() && !a.session.loading_replay {
            return None;
        }
        Some(*id)
    })?;
    if let Some(agent) = app.agents.get_mut(&existing_id) {
        agent.close_subagent_fullscreen();
    }
    let retarget_overlay = match app.active_view {
        ActiveView::AgentDashboard => true,
        ActiveView::Agent(visible) => app.dashboard.as_ref().is_some_and(|d| {
            d.attached_agent == Some(visible) || d.attached_agent == Some(existing_id)
        }),
        _ => false,
    };
    if retarget_overlay && let Some(d) = app.dashboard.as_mut() {
        d.focus_row(DashboardRowId::TopLevel(existing_id));
        d.attached_agent = Some(existing_id);
    }
    switch_to_agent(app, existing_id, SwitchCause::Load);
    Some(existing_id)
}
/// Matches the effects layer's `is_chat_path` after history-bypass clearing of `SessionFlags.chat_mode`.
/// True for a conversation-entry row, or under sticky `--chat` without the local-disk history bypass.
/// Gateway resumes (no bypass) are Chat; history-bypass local-disk rows stay Build.
/// Used by load and fork so `rename_kind()` matches the lane `LoadSession` is stamped onto.
pub(in crate::app::dispatch) fn session_opens_as_chat(app: &AppView, chat_kind: bool) -> bool {
    if chat_kind {
        return true;
    }
    app.chat_mode
}
fn dispatch_load_session_ungated(
    app: &mut AppView,
    session_id: String,
    session_cwd: Option<std::path::PathBuf>,
    chat_kind: bool,
) -> Vec<Effect> {
    if crate::app::session_startup::chat_mode_refuses_local_build_load(
        app.chat_mode,
        chat_kind,
        &session_id,
        &app.cwd,
    ) {
        app.show_toast(crate::app::session_startup::CHAT_MODE_LOCAL_BUILD_REFUSAL);
        return vec![];
    }
    invalidate_picker_fetch_on_dismiss(app);
    if focus_if_session_already_open(app, &session_id, chat_kind).is_some() {
        // P152 (e2e lane B #5): say why no load happened; a silent switch read as a fork.
        app.show_toast(SESSION_ALREADY_OPEN_NOTICE);
        return vec![];
    }
    let return_to = match app.active_view {
        crate::app::app_view::ActiveView::Agent(id) => Some(id),
        _ => None,
    };
    let mut effects = abandon_unused_empty_for_load(app, &session_id);
    let acp_session_id = clear_stale_session_id(app, &session_id);
    let agent_id = AgentId(app.next_agent_id);
    app.next_agent_id += 1;
    let mut scrollback = app.new_scrollback();
    let loading_msg = if matches!(app.restore_code, Some(true)) {
        format!("Restoring code for session {}...", &session_id)
    } else {
        format!("Loading session {}...", &session_id)
    };
    let loading_placeholder_id = scrollback.push_block(RenderBlock::system(loading_msg));
    let agent = AgentView::new(
        AgentSession {
            id: agent_id,
            acp_tx: app.acp_tx.clone(),
            session_id: Some(acp_session_id),
            models: app.models.clone(),
            state: AgentState::Idle,
            tracker: AcpUpdateTracker::new(),
            cwd: session_cwd.clone().unwrap_or_else(|| app.cwd.clone()),
            is_worktree: crate::app::session_startup::parent_session_is_worktree(
                &session_id,
                session_cwd.as_deref().unwrap_or(app.cwd.as_path()),
            ),
            forked_from: None,
            pending_prompts: std::collections::VecDeque::new(),
            next_queue_id: 0,
            yolo_mode: app.default_yolo,
            auto_mode: inherit_auto_mode(app),
            prompt_history: Vec::new(),
            prompt_history_loading: true,
            loading_replay: true,
            restore_degree: None,
            rate_limited: false,
            model_incompatible: false,
            credit_limit_blocked: false,
            free_usage_blocked: false,
            available_commands: app.bootstrap_acp_commands.clone(),
            available_commands_generation: 1,
            available_tools: None,
            model_switch_pending: false,
            hook_block_hold: false,
            blocked_prompt: None,
            user_model_preference: None,
            deferred_model_switch: app.deferred_model_switch_from_cli(),
            bg_tasks: std::collections::BTreeMap::new(),
            bg_tool_call_to_task: std::collections::HashMap::new(),
            scheduled_tasks: std::collections::HashMap::new(),
            in_flight_prompt: None,
            compact_held_prompt: None,
            current_prompt_id: None,
            created_via_new: false,
        },
        scrollback,
    );
    app.agents.insert(agent_id, agent);
    app.apply_relay_refusal(agent_id);
    let conversation_entry = session_opens_as_chat(app, chat_kind);
    let agent_mut = app.agents.get_mut(&agent_id).unwrap();
    agent_mut.load_return_to = return_to;
    agent_mut.attached_as_viewer = true;
    agent_mut.begin_replay_window();
    agent_mut.loading_placeholder_id = Some(loading_placeholder_id);
    agent_mut.prompt.set_compact(app.appearance.prompt.compact);
    agent_mut.prompt.adopt_slash_mru(app.slash_mru.clone());
    agent_mut
        .prompt
        .adopt_command_tags(app.command_tags.clone());
    agent_mut
        .prompt
        .set_contextual_hints(app.contextual_hints.undo, app.contextual_hints.plan_mode);
    agent_mut.set_session_recap_available(app.session_recap_available);
    agent_mut.set_voice_mode_available(app.voice_mode_enabled);
    agent_mut.scrollback.begin_batch();
    if matches!(app.restore_code, Some(true)) {
        agent_mut.session.start_command(AgentCommand::RestoreCode);
        agent_mut.turn_started_at = Some(std::time::Instant::now());
    }
    agent_mut.apply_app_scoped_gates(
        app.sharing_enabled,
        app.usage_visible,
        !app.has_external_auth_provider,
        app.chat_mode,
        app.screen_mode,
        &app.active_announcements,
        &app.tier_restricted_commands,
    );
    agent_mut.chat_kind = chat_kind || app.chat_mode;
    agent_mut.conversation_entry = conversation_entry;
    agent_mut.apply_credit_balance(app.credit_balance.clone(), app.auto_topup.clone());
    agent_mut
        .prompt
        .slash_controller
        .registry_mut()
        .set_plugins_visible(!app.appearance.disable_plugins);
    switch_to_agent(app, agent_id, SwitchCause::Load);
    let restore = super::load::load_asks_mode_restore(app, chat_kind);
    let attempt = app
        .agents
        .get_mut(&agent_id)
        .map_or(0, |a| a.begin_restoring_load_attempt(restore));
    effects.push(Effect::LoadSession {
        agent_id,
        session_id,
        session_cwd,
        // Conversation-entry bit; the effects layer ORs in SessionFlags.chat_mode for the meta
        chat_kind,
        attempt,
    });
    effects
}
/// Load the session selected in the session picker.
pub(in crate::app::dispatch) fn dispatch_pick_session(
    app: &mut AppView,
    index: usize,
) -> Vec<Effect> {
    use crate::views::modal::ActiveModal;
    if session_picker_external_filter_active(app) {
        let source = get_active_agent(app)
            .and_then(|agent| match agent.active_modal.as_ref() {
                Some(ActiveModal::SessionPicker {
                    entries: Some(entries),
                    ..
                }) => entries.get(index),
                _ => None,
            })
            .or_else(|| {
                app.session_picker_entries
                    .as_ref()
                    .and_then(|entries| entries.get(index))
            })
            .map(|entry| entry.source.as_str());
        if !source.is_some_and(crate::app::foreign_sessions::is_foreign_picker_source) {
            return vec![];
        }
    }
    let mut picker_dismissed = false;
    let entry_data = if let Some(agent) = get_active_agent_mut(app) {
        if let Some(ActiveModal::SessionPicker { entries, .. }) = agent.active_modal.as_mut() {
            let data = entries
                .as_ref()
                .and_then(|s| s.get(index))
                .map(|e| (e.id.clone(), e.source.clone(), e.cwd.clone()));
            agent.active_modal = None;
            picker_dismissed = true;
            data
        } else {
            None
        }
    } else {
        None
    };
    if picker_dismissed {
        invalidate_picker_fetch_on_dismiss(app);
    }
    let (session_id, source, cwd) = match entry_data {
        Some(d) => d,
        None => {
            let sessions = match app.session_picker_entries.take() {
                Some(s) => s,
                None => return vec![],
            };
            if !picker_dismissed {
                invalidate_picker_fetch_on_dismiss(app);
            }
            let entry = match sessions.get(index) {
                Some(e) => e,
                None => return vec![],
            };
            let d = (entry.id.clone(), entry.source.clone(), entry.cwd.clone());
            app.session_picker_loading = false;
            app.session_picker_state.set_query("");
            app.session_picker_state.search_active = false;
            app.session_picker_state.expanded.clear();
            app.session_picker_content_results = None;
            app.session_picker_content_loading = false;
            d
        }
    };
    if let Some(foreign_source) =
        crate::app::foreign_sessions::ForeignPickerSource::from_picker_source(&source)
    {
        let prompt = foreign_source.resume_prompt(&session_id);
        clear_startup_actions(app);
        if !app.session_startup_allowed() {
            app.deferred_startup.session = Some(
                crate::app::session_startup::DeferredSessionStartup::ForeignResume {
                    tool: foreign_source.tool(),
                    native_id: session_id,
                },
            );
            return vec![];
        }
        let mut effects = dispatch_new_session_inner(app, None);
        effects.extend(dispatch(Action::SendPrompt(prompt), app));
        return effects;
    }
    let chat_kind = source == "conversation";
    if chat_kind {
        return dispatch_load_session(app, session_id, None, true);
    }
    let local_cwd = fuigo_paths::path_key(&app.cwd);
    if fuigo_shell::session::resolve_local_session(&session_id, &local_cwd).is_some() {
        return dispatch_load_session(app, session_id, None, false);
    }
    if let Some(original_cwd) = fuigo_shell::session::resolve_local_session_any_cwd(&session_id) {
        return dispatch_load_session(
            app,
            session_id,
            Some(fuigo_paths::path_from_key(&original_cwd)),
            false,
        );
    }
    if source == "remote" || source == "both" {
        if focus_if_session_already_open(app, &session_id, false).is_some() {
            return vec![];
        }
        app.show_toast("Restoring session from remote...");
        dispatch_load_session_with_restore(app, session_id, cwd)
    } else {
        app.show_toast("Session not found locally");
        vec![]
    }
}
/// Pick a session from the picker and resume it in a new git worktree.
pub(in crate::app::dispatch) fn dispatch_pick_session_in_worktree(
    app: &mut AppView,
    index: usize,
) -> Vec<Effect> {
    use crate::views::modal::ActiveModal;
    if session_picker_external_filter_active(app) {
        return vec![];
    }
    let is_foreign = get_active_agent(app)
        .and_then(|agent| match agent.active_modal.as_ref() {
            Some(ActiveModal::SessionPicker {
                entries: Some(entries),
                ..
            }) => entries.get(index),
            _ => None,
        })
        .or_else(|| {
            app.session_picker_entries
                .as_ref()
                .and_then(|entries| entries.get(index))
        })
        .is_some_and(|entry| crate::app::foreign_sessions::is_foreign_picker_source(&entry.source));
    if is_foreign {
        app.show_toast("External sessions can't be resumed in a worktree");
        return vec![];
    }
    let mut picker_dismissed = false;
    let entry_data = if let Some(agent) = get_active_agent_mut(app) {
        if let Some(ActiveModal::SessionPicker { entries, .. }) = agent.active_modal.as_mut() {
            let data = entries
                .as_ref()
                .and_then(|s| s.get(index))
                .map(|e| (e.id.clone(), e.source.clone()));
            agent.active_modal = None;
            picker_dismissed = true;
            data
        } else {
            None
        }
    } else {
        None
    };
    if picker_dismissed {
        invalidate_picker_fetch_on_dismiss(app);
    }
    let (session_id, source) = match entry_data {
        Some(d) => d,
        None => {
            let sessions = match app.session_picker_entries.take() {
                Some(s) => s,
                None => return vec![],
            };
            if !picker_dismissed {
                invalidate_picker_fetch_on_dismiss(app);
            }
            let entry = match sessions.get(index) {
                Some(e) => e,
                None => return vec![],
            };
            let d = (entry.id.clone(), entry.source.clone());
            app.session_picker_loading = false;
            app.session_picker_state.set_query("");
            app.session_picker_state.search_active = false;
            app.session_picker_state.expanded.clear();
            d
        }
    };
    if source == "conversation" {
        app.show_toast("Chat conversations can't be resumed in a worktree");
        return vec![];
    }
    dispatch_new_worktree_session(app, Some(session_id), None, None, None, None, None)
}
fn keep_picker_entry(
    entry: &crate::app::app_view::SessionPickerEntry,
    source: &str,
    session_id: &str,
    match_id_only: bool,
) -> bool {
    if match_id_only {
        entry.id != session_id
    } else {
        entry.source != source || entry.id != session_id
    }
}
/// Remove a deleted session identity from the modal session picker and the welcome-screen picker, then re-anchor the selection on a real row.
///
/// Called after [`crate::app::actions::TaskResult::DeleteSessionComplete`] so the just-deleted entry vanishes without a full refetch.
pub(in crate::app::dispatch) fn remove_session_from_pickers(
    app: &mut AppView,
    source: &str,
    session_id: &str,
    match_id_only: bool,
) {
    use crate::views::modal::ActiveModal;
    use crate::views::session_picker::build_entry_map;
    if let Some(agent) = get_active_agent_mut(app)
        && let Some(ActiveModal::SessionPicker {
            entries,
            content_results,
            state,
            source_filter,
            content_loading,
            entries_query,
            pending_delete,
            detail_seq,
            ..
        }) = agent.active_modal.as_mut()
    {
        *detail_seq += 1;
        if pending_delete
            .as_ref()
            .is_some_and(|pd| pd.source == source && pd.session_id == session_id)
        {
            *pending_delete = None;
        }
        if let Some(list) = entries.as_mut() {
            list.retain(|entry| keep_picker_entry(entry, source, session_id, match_id_only));
        }
        if let Some(hits) = content_results.as_mut() {
            hits.retain(|h| h.session_id != session_id);
        }
        let current_repo =
            crate::views::session_picker::repo_name_from_cwd(&agent.session.cwd.to_string_lossy());
        let map = build_entry_map(
            entries.as_deref(),
            content_results.as_deref(),
            crate::views::session_picker::effective_filter_query(
                state.query(),
                entries_query.as_deref(),
            ),
            true,
            *content_loading,
            *source_filter,
            Some(current_repo.as_str()),
        );
        reanchor_grouped_selection(state, &map);
    }
    app.session_picker_detail_seq += 1;
    if app
        .session_picker_pending_delete
        .as_ref()
        .is_some_and(|pd| pd.source == source && pd.session_id == session_id)
    {
        app.session_picker_pending_delete = None;
    }
    if let Some(list) = app.session_picker_entries.as_mut() {
        list.retain(|entry| keep_picker_entry(entry, source, session_id, match_id_only));
    }
    if let Some(hits) = app.session_picker_content_results.as_mut() {
        hits.retain(|h| h.session_id != session_id);
    }
    let welcome_current_repo =
        crate::views::session_picker::repo_name_from_cwd(&app.cwd.to_string_lossy());
    let welcome_map = build_entry_map(
        app.session_picker_entries.as_deref(),
        app.session_picker_content_results.as_deref(),
        crate::views::session_picker::effective_filter_query(
            app.session_picker_state.query(),
            app.session_picker_entries_query.as_deref(),
        ),
        app.session_picker_grouped,
        app.session_picker_content_loading,
        app.session_picker_source_filter,
        Some(welcome_current_repo.as_str()),
    );
    reanchor_grouped_selection(&mut app.session_picker_state, &welcome_map);
}
/// Clamp `state.selected` to a selectable slot in a grouped picker `map`, where `Some` is a selectable row and `None` a non-selectable header.
pub(in crate::app::dispatch) fn reanchor_grouped_selection<T>(
    state: &mut crate::views::picker::PickerState,
    map: &[Option<T>],
) {
    state.scroll_offset = None;
    if map.is_empty() {
        state.selected = 0;
        return;
    }
    let mut sel = state.selected.min(map.len() - 1);
    while sel > 0 && map[sel].is_none() {
        sel -= 1;
    }
    if map[sel].is_none() {
        sel = map.iter().position(|e| e.is_some()).unwrap_or(0);
    }
    state.selected = sel;
}
fn advance_session_source_filter(
    state: &mut crate::views::picker::PickerState,
    source_filter: &mut crate::views::session_picker::SourceFilter,
    pending_delete: &mut Option<crate::views::session_picker::PendingDelete>,
) -> bool {
    use crate::views::session_picker::SourceFilter;
    let previous = *source_filter;
    *source_filter = source_filter.next();
    state.selected = 0;
    state.scroll_offset = None;
    state.hit_areas = None;
    *pending_delete = None;
    previous == SourceFilter::Headless || *source_filter == SourceFilter::Headless
}
/// Drop natives cached under the previous Headless policy.
/// Keep `Some([])` on an active filter so `show_picker` stays up while the refetch loads.
fn drop_stale_natives_for_headless_cross(
    entries: &mut Option<Vec<crate::app::app_view::SessionPickerEntry>>,
    source_filter: crate::views::session_picker::SourceFilter,
) {
    crate::app::foreign_sessions::replace_native_entries(entries, Vec::new());
    if source_filter.is_active() && entries.is_none() {
        *entries = Some(Vec::new());
    }
}
pub(in crate::app::dispatch) fn dispatch_cycle_session_source_filter(
    app: &mut AppView,
) -> Vec<Effect> {
    use crate::views::modal::ActiveModal;
    let chat_mode = app.chat_mode;
    let mut has_crossed_headless = false;
    let mut is_handled_by_modal = false;
    let mut request_identity = (SessionPickerHost::Welcome, app.session_picker_generation);
    let mut restart_search = None;
    if let Some(agent) = get_active_agent_mut(app)
        && let Some(ActiveModal::SessionPicker {
            state,
            entries,
            loading,
            content_results,
            content_loading,
            deep_search_seq,
            generation,
            source_filter,
            pending_delete,
            detail_seq,
            ..
        }) = agent.active_modal.as_mut()
    {
        *detail_seq += 1;
        has_crossed_headless = advance_session_source_filter(state, source_filter, pending_delete);
        request_identity = (SessionPickerHost::AgentModal, *generation);
        if source_filter.is_content_search_disabled() || has_crossed_headless {
            *content_results = None;
            *content_loading = false;
            *deep_search_seq += 1;
            state.expanded.clear();
        }
        if has_crossed_headless {
            drop_stale_natives_for_headless_cross(entries, *source_filter);
            *loading = true;
            let query = state.query().trim().to_string();
            if !chat_mode && !source_filter.is_content_search_disabled() && query.len() >= 2 {
                *content_loading = true;
                restart_search = Some(Effect::DeepSearchSessions {
                    host: request_identity.0,
                    generation: request_identity.1,
                    query,
                    seq: *deep_search_seq,
                    headless_policy: source_filter.headless_policy(),
                });
            }
        }
        is_handled_by_modal = true;
    }
    if !is_handled_by_modal {
        app.session_picker_detail_seq += 1;
        has_crossed_headless = advance_session_source_filter(
            &mut app.session_picker_state,
            &mut app.session_picker_source_filter,
            &mut app.session_picker_pending_delete,
        );
        if app
            .session_picker_source_filter
            .is_content_search_disabled()
            || has_crossed_headless
        {
            app.session_picker_content_results = None;
            app.session_picker_content_loading = false;
            app.session_picker_deep_search_seq += 1;
            app.session_picker_state.expanded.clear();
        }
        if has_crossed_headless {
            drop_stale_natives_for_headless_cross(
                &mut app.session_picker_entries,
                app.session_picker_source_filter,
            );
            app.session_picker_loading = true;
            let query = app.session_picker_state.query().trim().to_string();
            if !chat_mode
                && !app
                    .session_picker_source_filter
                    .is_content_search_disabled()
                && query.len() >= 2
            {
                app.session_picker_content_loading = true;
                restart_search = Some(Effect::DeepSearchSessions {
                    host: request_identity.0,
                    generation: request_identity.1,
                    query,
                    seq: app.session_picker_deep_search_seq,
                    headless_policy: app.session_picker_source_filter.headless_policy(),
                });
            }
        }
    }
    if !has_crossed_headless {
        return vec![];
    }
    let seq = next_picker_list_generation(app);
    let mut effects = vec![Effect::FetchSessionList {
        host: request_identity.0,
        generation: request_identity.1,
        query: None,
        seq,
        kind_filter: super::foreign::welcome_history_kind_filter(app),
        headless_policy: super::foreign::active_picker_headless_policy(app),
    }];
    effects.extend(restart_search);
    effects
}
pub(in crate::app::dispatch) fn dispatch_trigger_deep_search(
    app: &mut AppView,
    force: bool,
) -> Vec<Effect> {
    use crate::views::modal::ActiveModal;
    if app.chat_mode {
        return dispatch_chat_search_refetch(app, force);
    }
    if let Some(agent) = get_active_agent_mut(app)
        && let Some(ActiveModal::SessionPicker {
            state,
            content_results,
            content_loading,
            deep_search_seq,
            generation,
            source_filter,
            ..
        }) = agent.active_modal.as_mut()
    {
        if source_filter.is_content_search_disabled() {
            *deep_search_seq += 1;
            *content_results = None;
            *content_loading = false;
            state.expanded.clear();
            return vec![];
        }
        let query = state.query().trim().to_string();
        *deep_search_seq += 1;
        let seq = *deep_search_seq;
        if query.len() < 2 {
            *content_results = None;
            *content_loading = false;
            return vec![];
        }
        *content_loading = true;
        let host = SessionPickerHost::AgentModal;
        let generation = *generation;
        if force {
            return vec![Effect::DeepSearchSessions {
                host,
                generation,
                query,
                seq,
                headless_policy: source_filter.headless_policy(),
            }];
        }
        return vec![Effect::DebounceSessionSearch {
            host,
            generation,
            query,
            seq,
        }];
    }
    if app
        .session_picker_source_filter
        .is_content_search_disabled()
    {
        app.session_picker_deep_search_seq += 1;
        app.session_picker_content_results = None;
        app.session_picker_content_loading = false;
        app.session_picker_state.expanded.clear();
        return vec![];
    }
    let query = app.session_picker_state.query().trim().to_string();
    app.session_picker_deep_search_seq += 1;
    let seq = app.session_picker_deep_search_seq;
    if query.len() < 2 {
        app.session_picker_content_results = None;
        app.session_picker_content_loading = false;
        return vec![];
    }
    app.session_picker_content_loading = true;
    let host = SessionPickerHost::Welcome;
    let generation = app.session_picker_generation;
    if force {
        vec![Effect::DeepSearchSessions {
            host,
            generation,
            query,
            seq,
            headless_policy: app.session_picker_source_filter.headless_policy(),
        }]
    } else {
        vec![Effect::DebounceSessionSearch {
            host,
            generation,
            query,
            seq,
        }]
    }
}
/// Chat-mode replacement for local deep search: refetch the session list with the picker query pushed down as `fuigo/session/list` `query`.
/// Keystrokes are coalesced through [`Effect::DebounceSessionSearch`]; a forced search (Ctrl+/) or a cleared query fetches immediately.
/// Every trigger bumps `session_picker_list_seq`, so stale in-flight debounces and fetches are dropped when they complete.
fn dispatch_chat_search_refetch(app: &mut AppView, force: bool) -> Vec<Effect> {
    use crate::views::modal::ActiveModal;
    let (host, generation, query) = if let Some(agent) = get_active_agent(app)
        && let Some(ActiveModal::SessionPicker {
            state, generation, ..
        }) = agent.active_modal.as_ref()
    {
        (
            SessionPickerHost::AgentModal,
            *generation,
            state.query().trim().to_string(),
        )
    } else {
        (
            SessionPickerHost::Welcome,
            app.session_picker_generation,
            app.session_picker_state.query().trim().to_string(),
        )
    };
    let seq = next_picker_list_generation(app);
    if query.is_empty() {
        set_chat_search_loading(app, host, false);
        return vec![Effect::FetchSessionList {
            host,
            generation,
            query: None,
            seq,
            kind_filter: super::foreign::welcome_history_kind_filter(app),
            headless_policy: super::foreign::active_picker_headless_policy(app),
        }];
    }
    set_chat_search_loading(app, host, true);
    if force {
        vec![Effect::FetchSessionList {
            host,
            generation,
            query: Some(query),
            seq,
            kind_filter: super::foreign::welcome_history_kind_filter(app),
            headless_policy: super::foreign::active_picker_headless_policy(app),
        }]
    } else {
        vec![Effect::DebounceSessionSearch {
            host,
            generation,
            query,
            seq,
        }]
    }
}
/// Flip the search in-flight flag on the picker host the caller already resolved as the search's requester.
fn set_chat_search_loading(app: &mut AppView, host: SessionPickerHost, loading: bool) {
    use crate::views::modal::ActiveModal;
    match host {
        SessionPickerHost::AgentModal => {
            if let Some(agent) = get_active_agent_mut(app)
                && let Some(ActiveModal::SessionPicker {
                    content_loading, ..
                }) = agent.active_modal.as_mut()
            {
                *content_loading = loading;
            }
        }
        SessionPickerHost::Welcome => app.session_picker_content_loading = loading,
        SessionPickerHost::Dashboard => {
            if let Some(surface) = app.dashboard_session_picker.as_mut() {
                surface.content_loading = loading;
            }
        }
    }
}
fn session_picker_entry_source<'a>(app: &'a AppView, session_id: &str) -> Option<&'a str> {
    use crate::views::modal::ActiveModal;
    if let Some(agent) = get_active_agent(app)
        && let Some(ActiveModal::SessionPicker {
            entries: Some(entries),
            ..
        }) = agent.active_modal.as_ref()
        && let Some(e) = entries.iter().find(|e| e.id == session_id)
    {
        return Some(e.source.as_str());
    }
    app.session_picker_entries
        .as_ref()
        .and_then(|entries| entries.iter().find(|e| e.id == session_id))
        .map(|entry| entry.source.as_str())
}
pub(in crate::app::dispatch) fn session_picker_external_filter_active(app: &AppView) -> bool {
    use crate::views::modal::ActiveModal;
    if let Some(agent) = get_active_agent(app)
        && let Some(ActiveModal::SessionPicker { source_filter, .. }) = agent.active_modal.as_ref()
    {
        return *source_filter == crate::views::session_picker::SourceFilter::External;
    }
    app.session_picker_source_filter == crate::views::session_picker::SourceFilter::External
}
/// Whether the picker row with `session_id` is a backend conversation.
pub(in crate::app::dispatch) fn session_picker_entry_is_conversation(
    app: &AppView,
    session_id: &str,
) -> bool {
    session_picker_entry_source(app, session_id) == Some("conversation")
}
pub(in crate::app::dispatch) fn session_picker_entry_matches(
    app: &AppView,
    source: &str,
    session_id: &str,
) -> bool {
    use crate::views::modal::ActiveModal;
    if let Some(agent) = get_active_agent(app)
        && let Some(ActiveModal::SessionPicker {
            entries,
            content_results,
            ..
        }) = agent.active_modal.as_ref()
    {
        return entries.as_ref().is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| entry.source == source && entry.id == session_id)
        }) || (source == "local"
            && content_results
                .as_ref()
                .is_some_and(|results| results.iter().any(|hit| hit.session_id == session_id)));
    }
    app.session_picker_entries.as_ref().is_some_and(|entries| {
        entries
            .iter()
            .any(|entry| entry.source == source && entry.id == session_id)
    }) || (source == "local"
        && app
            .session_picker_content_results
            .as_ref()
            .is_some_and(|results| results.iter().any(|hit| hit.session_id == session_id)))
}
/// Pick a session from deep content search results.
pub(in crate::app::dispatch) fn dispatch_pick_content_session(
    app: &mut AppView,
    session_id: String,
    cwd: String,
) -> Vec<Effect> {
    if session_picker_external_filter_active(app) {
        return vec![];
    }
    let chat_kind = session_picker_entry_is_conversation(app, &session_id);
    app.session_picker_entries = None;
    app.session_picker_loading = false;
    app.session_picker_state.reset();
    app.session_picker_content_results = None;
    app.session_picker_content_loading = false;
    // Close the `/resume` modal as a row pick does; left open, it covered the tab the load came from.
    if let Some(agent) = get_active_agent_mut(app)
        && matches!(
            agent.active_modal,
            Some(crate::views::modal::ActiveModal::SessionPicker { .. })
        )
    {
        agent.active_modal = None;
    }
    invalidate_picker_fetch_on_dismiss(app);
    if chat_kind {
        return dispatch_load_session(app, session_id, None, true);
    }
    let local_cwd = fuigo_paths::path_key(&app.cwd);
    if fuigo_shell::session::resolve_local_session(&session_id, &local_cwd).is_some() {
        return dispatch_load_session(app, session_id, None, false);
    }
    if let Some(original_cwd) = fuigo_shell::session::resolve_local_session_any_cwd(&session_id) {
        return dispatch_load_session(
            app,
            session_id,
            Some(fuigo_paths::path_from_key(&original_cwd)),
            false,
        );
    }
    if focus_if_session_already_open(app, &session_id, false).is_some() {
        return vec![];
    }
    app.show_toast("Restoring session from remote...");
    dispatch_load_session_with_restore(app, session_id, cwd)
}
/// Create a placeholder agent and restore a remote session before loading.
/// Build rows only; conversation rows never reach the restore path.
pub(in crate::app::dispatch) fn dispatch_load_session_with_restore(
    app: &mut AppView,
    session_id: String,
    session_cwd: String,
) -> Vec<Effect> {
    if crate::app::session_startup::chat_mode_refuses_local_build_load(
        app.chat_mode,
        false,
        &session_id,
        &app.cwd,
    ) {
        app.show_toast(crate::app::session_startup::CHAT_MODE_LOCAL_BUILD_REFUSAL);
        return vec![];
    }
    if focus_if_session_already_open(app, &session_id, false).is_some() {
        return vec![];
    }
    let agent_id = AgentId(app.next_agent_id);
    app.next_agent_id += 1;
    let mut scrollback = app.new_scrollback();
    scrollback.push_block(RenderBlock::system(format!(
        "Restoring session {session_id} from remote..."
    )));
    let agent = AgentView::new(
        AgentSession {
            id: agent_id,
            acp_tx: app.acp_tx.clone(),
            session_id: None,
            models: app.models.clone(),
            state: AgentState::Idle,
            tracker: AcpUpdateTracker::new(),
            cwd: app.cwd.clone(),
            is_worktree: crate::app::session_startup::parent_session_is_worktree(
                &session_id,
                &app.cwd,
            ),
            forked_from: None,
            pending_prompts: std::collections::VecDeque::new(),
            next_queue_id: 0,
            yolo_mode: app.default_yolo,
            auto_mode: inherit_auto_mode(app),
            prompt_history: Vec::new(),
            prompt_history_loading: true,
            loading_replay: true,
            restore_degree: None,
            rate_limited: false,
            model_incompatible: false,
            credit_limit_blocked: false,
            free_usage_blocked: false,
            available_commands: app.bootstrap_acp_commands.clone(),
            available_commands_generation: 1,
            available_tools: None,
            model_switch_pending: false,
            hook_block_hold: false,
            blocked_prompt: None,
            user_model_preference: None,
            deferred_model_switch: app.deferred_model_switch_from_cli(),
            bg_tasks: std::collections::BTreeMap::new(),
            bg_tool_call_to_task: std::collections::HashMap::new(),
            scheduled_tasks: std::collections::HashMap::new(),
            in_flight_prompt: None,
            compact_held_prompt: None,
            current_prompt_id: None,
            created_via_new: false,
        },
        scrollback,
    );
    app.agents.insert(agent_id, agent);
    app.apply_relay_refusal(agent_id);
    let conversation_entry = session_opens_as_chat(app, false);
    {
        let agent = app.agents.get_mut(&agent_id).unwrap();
        agent.attached_as_viewer = true;
        agent.begin_replay_window();
        agent.prompt.set_compact(app.appearance.prompt.compact);
        agent.prompt.adopt_slash_mru(app.slash_mru.clone());
        agent.prompt.adopt_command_tags(app.command_tags.clone());
        agent
            .prompt
            .set_contextual_hints(app.contextual_hints.undo, app.contextual_hints.plan_mode);
        agent.set_session_recap_available(app.session_recap_available);
        agent.set_voice_mode_available(app.voice_mode_enabled);
        agent.apply_app_scoped_gates(
            app.sharing_enabled,
            app.usage_visible,
            !app.has_external_auth_provider,
            app.chat_mode,
            app.screen_mode,
            &app.active_announcements,
            &app.tier_restricted_commands,
        );
        agent.chat_kind = app.chat_mode;
        agent.conversation_entry = conversation_entry;
        agent.apply_credit_balance(app.credit_balance.clone(), app.auto_topup.clone());
        agent
            .prompt
            .slash_controller
            .registry_mut()
            .set_plugins_visible(!app.appearance.disable_plugins);
    }
    switch_to_agent(app, agent_id, SwitchCause::Load);
    vec![Effect::RestoreAndLoadSession {
        agent_id,
        session_id,
        session_cwd,
    }]
}
#[allow(clippy::too_many_arguments)]
pub(in crate::app::dispatch) fn handle_session_loaded(
    app: &mut AppView,
    agent_id: AgentId,
    session_id: acp::SessionId,
    new_models: Option<acp::SessionModelState>,
    code_restored: bool,
    restore_summary: Option<String>,
    restore_degree: Option<fuigo_workspace::session::git::RestoreDegree>,
    running_prompt_id: Option<String>,
    scheduler_background_loops: Option<bool>,
    attempt: u64,
    restored_permission_mode: Option<crate::app::actions::PermissionModeKind>,
    plan_review_restoring: bool,
) -> Vec<Effect> {
    tracing::info!(
        "Session loaded for agent {:?} session {:?}",
        agent_id,
        session_id,
    );
    if let Some(agent) = app.agents.get(&agent_id)
        && agent.load_result_is_stale(attempt)
    {
        tracing::warn!(agent = ?agent_id, attempt, current = agent.load_attempt, "ignoring the success of a superseded session load");
        return vec![];
    }
    // Applied (and the notice pushed) before a deferral, so a load inside a reload window still shows it.
    apply_reported_permission_mode(app, agent_id, restored_permission_mode);
    if let Some(agent) = app.agents.get_mut(&agent_id) {
        if defer_to_open_reload_window(agent, agent_id, "SessionLoaded") {
            return vec![];
        }
        let hydrate_sid = session_id.clone();
        agent.bind_session_id(session_id);
        agent.scheduler_background_loops = scheduler_background_loops;
        // The restored review reaches this pane after the load response; until it does (or the shell says it ended),
        // no drain may start a turn, the one below included. A review this pane already shows holds by itself.
        agent.hold_for_restoring_plan_review(plan_review_restoring);
        agent.rearm_plan_resume_hold(running_prompt_id.as_deref());
        agent.scrollback.end_batch();
        agent.session.loading_replay = false;
        agent.ask_again_for_take_backs();
        agent.arm_late_replay_grace();
        agent.session.restore_degree = restore_degree;
        agent.session.finish_turn(&mut agent.scrollback);
        agent.mark_turn_finished(TurnEnd::Aborted);
        if let Some(placeholder_id) = agent.loading_placeholder_id.take() {
            agent.scrollback.remove_entry(placeholder_id);
        }
        if let Some(m) = new_models {
            app.models = Some(m).into();
            agent.session.models = app.models.clone();
        }
        let deferred = crate::app::dispatch::session::lifecycle::apply_deferred_model_switch(
            agent,
            app.cli_effort_token.as_deref(),
        );
        match (code_restored, restore_summary.as_deref()) {
            (true, Some(s)) => {
                agent
                    .scrollback
                    .push_block(RenderBlock::system(format!("\u{2713} Code restored: {s}")));
            }
            (false, Some(s)) => {
                agent.scrollback.push_block(RenderBlock::system(format!(
                    "\u{26A0} Code restore failed: {s}"
                )));
            }
            _ => {}
        }
        if let Some(info) = agent.pending_fork_banner.take() {
            let sid = agent
                .session
                .session_id
                .as_ref()
                .map(|s| s.0.as_ref())
                .unwrap_or("???");
            let banner = build_child_fork_marker(
                sid,
                &info.parent_sid,
                info.worktree,
                crate::views::dashboard::session_switch_hint_command(app.screen_mode.is_minimal()),
            );
            agent.scrollback.push_block(RenderBlock::system(banner));
        }
        let adopting = running_prompt_id
            .as_deref()
            .is_some_and(|pid| agent.should_adopt_running_prompt(pid));
        let preserve = running_prompt_id.as_deref().filter(|_| adopting);
        agent.reset_follow_ups_for_reload_preserving(preserve);
        if adopting && let Some(running_pid) = running_prompt_id {
            agent.adopt_running_prompt(running_pid);
        } else {
            agent.scrollback.finish_all_running();
            for child in agent.subagent_views.values_mut() {
                child.scrollback.finish_all_running();
            }
        }
        let mut effects = std::mem::take(&mut agent.pending_effects);
        if !app.screen_mode.is_minimal() {
            effects.extend(crate::app::dispatch::notes::fetch_btw_history_after_load(
                agent,
            ));
        }
        if let Some(directive) = agent.pending_first_prompt.take() {
            agent.session.enqueue_prompt_front(directive);
        }
        let drain = maybe_drain_queue(agent, &mut app.pending_image_notices);
        let page_flip_entry = drain.page_flip_entry;
        effects.extend(drain.effects);
        let cwd = agent.session.cwd.clone();
        effects.push(Effect::HydrateSessionMetaFromDisk {
            agent_id,
            session_id: hydrate_sid.clone(),
            cwd: cwd.clone(),
            last_turn_summary_gen: agent.last_turn_summary_gen,
        });
        agent.seed_prompt_history_from_scrollback();
        agent.session.prompt_history_loading = true;
        effects.push(Effect::FetchPromptHistory {
            agent_id,
            cwd,
            session_id: hydrate_sid.to_string(),
        });
        effects.extend(crate::app::dispatch::peer::startup_effects(
            agent,
            agent_id,
            &hydrate_sid.to_string(),
        ));
        effects.push(Effect::FetchSessionAgentName {
            agent_id,
            session_id: hydrate_sid.clone(),
        });
        if app.plugin_cta_enabled {
            effects.push(Effect::FetchPluginCtaCatalog {
                agent_id,
                session_id: hydrate_sid.clone(),
            });
        }
        effects.push(Effect::FetchBilling {
            agent_id,
            silent: true,
            nonce: Default::default(),
        });
        if let Some(switch) = deferred {
            agent.session.model_switch_pending = true;
            effects.push(Effect::SwitchModel {
                agent_id,
                session_id: hydrate_sid.clone(),
                model_id: switch.model_id,
                effort: switch.effort,
                prev_model_id: switch.prev_model_id,
                source: switch.source,
                confirm_token: None,
            });
        }
        if std::mem::take(&mut agent.pending_extensions_fetch)
            && let Some(modal) = agent.extensions_modal.as_mut()
        {
            effects.extend(extensions_modal_tab_fetches(
                modal,
                agent_id,
                hydrate_sid.clone(),
            ));
        }
        effects.push(Effect::RegisterActiveSession {
            session_id: hydrate_sid,
            cwd: fuigo_paths::path_key(&agent.session.cwd),
        });
        notify_session_ready(&app.notification_service, agent);
        crate::memory_release::release_retained_memory("session-load-replay");
        note_peek_page_flip(app, agent_id, page_flip_entry);
        return effects;
    }
    vec![]
}
/// A load result reached tab `agent_id` (a resume, or the reconnect load that asked again):
/// the tab runs in the mode the shell reports it applied, says so when it is looser than the user's default, and owes no
/// further report. `None`: the shell reported no mode (a foreign attach, or a load that did not ask).
pub(crate) fn apply_reported_permission_mode(
    app: &mut AppView,
    agent_id: AgentId,
    reported: Option<crate::app::actions::PermissionModeKind>,
) {
    let approvals = reported.map(|mode| restored_approvals(app, mode));
    let Some(agent) = app.agents.get_mut(&agent_id) else {
        return;
    };
    agent.mode_report_owed = false;
    let Some((yolo, auto, notice)) = approvals else {
        return;
    };
    if (yolo, auto) != (agent.session.yolo_mode, agent.session.auto_mode) {
        app.mode_from_session.insert(agent_id);
    }
    agent.session.yolo_mode = yolo;
    agent.session.auto_mode = auto;
    if let Some(mode) = notice {
        agent.scrollback.push_block(RenderBlock::system(format!(
            "resumed with approvals: {mode}"
        )));
    }
    // What the shell runs is this tab's confirmed mode; a refusal settling later goes back to it.
    let canonical = if yolo {
        "always-approve"
    } else if auto {
        "auto"
    } else {
        "ask"
    };
    let restored = app.mode_from_session.contains(&agent_id);
    app.confirmed_modes.report(agent_id, canonical, restored);
}
/// Whether a load of a session asks the shell for its stored approval mode, as `Effect::LoadSession` does:
/// never with a command-line mode flag, and never for chat (no modes).
pub(in crate::app::dispatch) fn load_asks_mode_restore(app: &AppView, chat_kind: bool) -> bool {
    !app.permission_mode_from_cli && !chat_kind && !app.chat_mode
}
/// The mode the shell reports it applied, with the clamps a live switch gets (the always-approve
/// pin, the Auto gate). Returns the session's yolo and auto flags, and the mode's name when it is looser than the user's
/// default (warn, don't refuse). The user's saved `ui.permission_mode` and the default for new sessions are left alone.
fn restored_approvals(
    app: &AppView,
    mode: crate::app::actions::PermissionModeKind,
) -> (bool, bool, Option<&'static str>) {
    let yolo = mode.is_always_approve() && app.yolo_policy_block.is_none();
    let auto = mode.is_auto() && app.auto_mode_gate && !yolo;
    let rank = |yolo: bool, auto: bool| 2 * u8::from(yolo) + u8::from(auto);
    let default_auto =
        app.auto_mode_gate && app.current_ui.permission_mode.as_deref() == Some("auto");
    let looser = rank(yolo, auto) > rank(app.default_yolo, default_auto && !app.default_yolo);
    let name = if yolo { "always-approve" } else { "auto" };
    (yolo, auto, looser.then_some(name))
}
pub(in crate::app::dispatch) fn handle_session_load_failed(
    app: &mut AppView,
    agent_id: AgentId,
    session_id: acp::SessionId,
    error: String,
    attempt: u64,
) -> Vec<Effect> {
    tracing::error!(agent = ?agent_id, session = ?session_id, error = %error, "Session load failed");
    if let Some(agent) = app.agents.get_mut(&agent_id) {
        if agent.load_result_is_stale(attempt) {
            tracing::warn!(agent = ?agent_id, attempt, current = agent.load_attempt, "ignoring the failure of a superseded session load");
            return vec![];
        }
        agent.mode_report_owed = false;
        if defer_to_open_reload_window(agent, agent_id, "SessionLoadFailed") {
            return vec![];
        }
    }
    if let Some(effects) = return_from_load_held_elsewhere(app, agent_id, &session_id, &error) {
        return effects;
    }
    if let Some(agent) = app.agents.get_mut(&agent_id) {
        agent.pending_extensions_fetch = false;
        agent.session.prompt_history_loading = false;
        agent.session.finish_command();
        agent.mark_turn_finished(TurnEnd::Aborted);
        agent.scrollback.end_batch();
        agent.session.loading_replay = false;
        agent.pending_fork_banner = None;
        agent.unbind_session_id();
        agent.load_failed = true;
        restore_prompts_held_during_load(agent);
        agent
            .scrollback
            .push_block(RenderBlock::session_event(SessionEvent::TurnFailed {
                error: format!(
                    "Couldn't load session: {}",
                    fuigo_tty_utils::untrusted(&error)
                ),
                elapsed: None,
            }));
        push_fork_hint(agent, &session_id, &error);
    }
    vec![]
}
/// R-75 (F3-SNAP-04): a session another window holds can be worked on as a copy; the refusal itself stays as it is.
pub(super) fn fork_hint(session_id: &acp::SessionId) -> String {
    format!(
        "To work on a copy instead: fuigo -r {} --fork-session",
        session_id.0
    )
}
fn push_fork_hint(agent: &mut AgentView, session_id: &acp::SessionId, error: &str) {
    if error == fuigo_shell::session::session_writer_lock::HELD_ELSEWHERE {
        agent
            .scrollback
            .push_block(RenderBlock::system(fork_hint(session_id)));
    }
}
/// 1.0.30 (Windows check D2): `/resume` of a session that is open in another window is refused. The tab opened for it
/// has nothing to show and nothing to send to (a prompt there was refused, so the window looked stuck), so it is closed
/// and the window goes back to the tab it came from, which keeps working; the refusal is shown there. When that tab was
/// the unused empty session the load dropped, a new session takes its place. Anything typed while the load ran keeps the
/// usual failed-tab handling, so it is never lost.
fn return_from_load_held_elsewhere(
    app: &mut AppView,
    failed: AgentId,
    session_id: &acp::SessionId,
    error: &str,
) -> Option<Vec<Effect>> {
    if error != fuigo_shell::session::session_writer_lock::HELD_ELSEWHERE {
        return None;
    }
    let agent = app.agents.get(&failed)?;
    let return_to = agent.load_return_to?;
    if !agent.session.pending_prompts.is_empty()
        || agent.pending_first_prompt.is_some()
        || !agent.prompt.text().trim().is_empty()
        || !agent.prompt.images.is_empty()
    {
        return None;
    }
    let mut effects = Vec::new();
    let target = if return_to != failed && app.agents.contains_key(&return_to) {
        switch_to_agent(app, return_to, SwitchCause::Picker);
        return_to
    } else {
        let (id, created) = super::lifecycle::dispatch_new_session_inner_with_id(app, None, false);
        effects.extend(created);
        id
    };
    if let Some(d) = app.dashboard.as_mut()
        && d.attached_agent == Some(failed)
    {
        d.attached_agent = Some(target);
    }
    super::modal::remove_agent_and_cleanup(app, failed);
    let mut picker_closed = false;
    if let Some(agent) = app.agents.get_mut(&target) {
        // A `/resume` picker still open here would cover the refusal.
        if matches!(
            agent.active_modal,
            Some(crate::views::modal::ActiveModal::SessionPicker { .. })
        ) {
            agent.active_modal = None;
            picker_closed = true;
        }
        agent
            .scrollback
            .push_block(RenderBlock::session_event(SessionEvent::TurnFailed {
                error: format!(
                    "Couldn't load session: {}",
                    fuigo_tty_utils::untrusted(error)
                ),
                elapsed: None,
            }));
        push_fork_hint(agent, session_id, error);
    }
    if picker_closed {
        invalidate_picker_fetch_on_dismiss(app);
    }
    Some(effects)
}
/// A reconnect load that fails leaves the new leader without this session: unbind the tab and refuse it like any failed open.
/// Held rows go back to the composer or are listed, and `/resume` starts a fresh load.
/// A late result of an earlier load attempt for this tab is dropped as stale, so it can neither revive nor refuse the tab again.
pub(crate) fn fail_agent_after_failed_reconnect(agent: &mut AgentView) {
    agent.session.loading_replay = false;
    agent.unbind_session_id();
    agent.load_failed = true;
    // A replayed permission owns the composer. Recover unsent rows into the draft behind it.
    let followup = agent.permission_stashed_prompt.take().map(|draft| {
        let followup = agent.prompt.stash();
        agent.prompt.restore(draft);
        followup
    });
    restore_prompts_held_during_load(agent);
    if let Some(followup) = followup {
        agent.permission_stashed_prompt = Some(agent.prompt.stash());
        agent.prompt.restore(followup);
    }
    // Minimal mode shows no toasts, so the notice also goes to the scrollback
    agent.scrollback.push_block(RenderBlock::system(
        crate::app::dispatch::prompt::LOAD_FAILED_NOTICE.to_owned(),
    ));
    agent.show_toast(crate::app::dispatch::prompt::LOAD_FAILED_NOTICE);
}
/// A single row held during the load returns whole when the composer is empty, as a queue edit would.
/// Otherwise the draft stays, and the held rows are listed as not sent, since their image numbers would clash.
pub(in crate::app::dispatch) fn restore_prompts_held_during_load(agent: &mut AgentView) {
    // A fork's first message waits in `pending_first_prompt`; it is held like the rows typed during the load
    if let Some(directive) = agent.pending_first_prompt.take() {
        agent.session.enqueue_prompt_front(directive);
    }
    if let crate::app::agent_view::PromptMode::EditingQueued {
        id,
        server_id: None,
        ..
    } = agent.prompt_mode
    {
        if agent.prompt.text().trim().is_empty() {
            agent.exit_editing_mode();
        } else {
            agent.save_local_queued_edit(id, None);
        }
    }
    let held: Vec<_> = agent.session.pending_prompts.drain(..).collect();
    if held.is_empty() {
        return;
    }
    if agent.prompt.text().is_empty()
        && let [row] = held.as_slice()
    {
        let mut draft = crate::views::prompt_widget::StashedPrompt::from_submission(
            row.text.text.clone(),
            row.images.clone(),
            row.chip_elements.clone(),
        );
        // Only a row the pager marked as dictated returns as a transcript.
        if row.text.is_dictated() {
            draft.dictated = crate::views::prompt_widget::Dictation::Literal;
        }
        agent.prompt.restore(draft);
        agent.prompt_input_mode = if row.kind == crate::app::agent::QueueEntryKind::BashCommand {
            crate::app::agent_view::PromptInputMode::Bash
        } else {
            crate::app::agent_view::PromptInputMode::Normal
        };
        return;
    }
    let mut dropped_images = 0;
    let lines: Vec<String> = held
        .into_iter()
        .map(|mut row| {
            dropped_images += row.images.len();
            crate::prompt_images::drain_and_cleanup(&mut row.images);
            match row.kind {
                crate::app::agent::QueueEntryKind::BashCommand => format!("!{}", row.text.text),
                _ => row.text.text,
            }
        })
        .collect();
    let images = match dropped_images {
        0 => String::new(),
        1 => " (1 image dropped)".to_owned(),
        n => format!(" ({n} images dropped)"),
    };
    agent.scrollback.push_block(RenderBlock::system(format!(
        "Not sent, since the session didn't open{images}:\n{}",
        lines.join("\n")
    )));
}
pub(in crate::app::dispatch) fn handle_session_search_debounce_expired(
    app: &mut AppView,
    request: PickerRequest,
    query: String,
) -> Vec<Effect> {
    let chat_mode = app.chat_mode;
    let welcome_view_live = matches!(app.active_view, crate::app::app_view::ActiveView::Welcome);
    let seq_kind = if chat_mode {
        PickerSeqKind::List
    } else {
        PickerSeqKind::DeepSearch
    };
    let Some(target) = accept_picker_result(app, request, seq_kind, "debounce expiry") else {
        return vec![];
    };
    let headless_policy = target.source_filter.headless_policy();
    if !chat_mode && request.host == SessionPickerHost::Welcome && !welcome_view_live {
        tracing::debug!(
            host = ?request.host,
            generation = request.generation,
            seq = request.seq,
            "debounce expiry for hidden welcome picker dropped"
        );
        return vec![];
    }
    if chat_mode {
        vec![Effect::FetchSessionList {
            host: request.host,
            generation: request.generation,
            query: (!query.is_empty()).then_some(query),
            seq: request.seq,
            kind_filter: super::foreign::welcome_history_kind_filter(app),
            headless_policy,
        }]
    } else {
        vec![Effect::DeepSearchSessions {
            host: request.host,
            generation: request.generation,
            query,
            seq: request.seq,
            headless_policy,
        }]
    }
}
pub(in crate::app::dispatch) fn handle_card_detail_loaded(
    app: &mut AppView,
    request: PickerRequest,
    source: String,
    session_id: String,
    detail: crate::app::app_view::CardDetail,
) -> Vec<Effect> {
    if crate::app::foreign_sessions::is_foreign_picker_source(&source) {
        return vec![];
    }
    let Some(target) = accept_picker_result(app, request, PickerSeqKind::Detail, "card detail")
    else {
        return vec![];
    };
    if let Some(entry) = target.entries.as_mut().and_then(|sessions| {
        sessions.iter_mut().find(|entry| {
            entry.source == source
                && entry.id == session_id
                && !crate::app::foreign_sessions::is_foreign_picker_source(&entry.source)
        })
    }) {
        entry.card_detail = Some(detail);
    }
    vec![]
}
pub(in crate::app::dispatch) fn handle_session_restored(
    app: &mut AppView,
    agent_id: AgentId,
    local_session_id: String,
) -> Vec<Effect> {
    if crate::app::session_startup::chat_mode_refuses_local_build_load(
        app.chat_mode,
        false,
        &local_session_id,
        &app.cwd,
    ) {
        refuse_chat_mode_build_agent(app, agent_id);
        return vec![];
    }
    let sid = clear_stale_session_id(app, &local_session_id);
    let conversation_entry = session_opens_as_chat(app, false);
    if let Some(agent) = app.agents.get_mut(&agent_id) {
        supersede_open_reload_window(agent, agent_id, "SessionRestored");
        agent.bind_session_id(sid);
        agent.chat_kind = app.chat_mode;
        agent.conversation_entry = conversation_entry;
        agent.apply_credit_balance(app.credit_balance.clone(), app.auto_topup.clone());
        agent.scrollback.push_block(RenderBlock::system(format!(
            "Session restored. Loading {local_session_id}..."
        )));
    }
    let cwd = app.cwd.clone();
    let restore = super::load::load_asks_mode_restore(app, false);
    let attempt = app
        .agents
        .get_mut(&agent_id)
        .map_or(0, |a| a.begin_restoring_load_attempt(restore));
    vec![Effect::LoadSession {
        agent_id,
        session_id: local_session_id,
        session_cwd: Some(cwd),
        // Never a conversation entry (effects OR SessionFlags.chat_mode).
        chat_kind: false,
        attempt,
    }]
}
pub(in crate::app::dispatch) fn handle_session_restore_failed(
    app: &mut AppView,
    agent_id: AgentId,
    error: String,
) -> Vec<Effect> {
    tracing::error!(agent = ?agent_id, error = %error, "Session restore failed");
    if let Some(agent) = app.agents.get_mut(&agent_id) {
        if defer_to_open_reload_window(agent, agent_id, "SessionRestoreFailed") {
            return vec![];
        }
        agent.pending_extensions_fetch = false;
        agent.session.loading_replay = false;
        agent.session.prompt_history_loading = false;
        agent.pending_fork_banner = None;
        if agent.session.session_id.is_none() {
            agent.load_failed = true;
            restore_prompts_held_during_load(agent);
        }
        agent
            .scrollback
            .push_block(RenderBlock::session_event(SessionEvent::TurnFailed {
                error: format!(
                    "Couldn't restore session: {}",
                    fuigo_tty_utils::untrusted(&error)
                ),
                elapsed: None,
            }));
        if agent.load_failed {
            agent.show_toast(crate::app::dispatch::prompt::LOAD_FAILED_NOTICE);
        }
    }
    vec![]
}
pub(in crate::app::dispatch) fn handle_deep_search_results(
    app: &mut AppView,
    request: PickerRequest,
    results: Vec<fuigo_shell::extensions::session_search::SearchSessionHit>,
) -> Vec<Effect> {
    let Some(target) = accept_picker_result(
        app,
        request,
        PickerSeqKind::DeepSearch,
        "deep search results",
    ) else {
        return vec![];
    };
    if target.source_filter.is_content_search_disabled() {
        tracing::debug!(
            host = ?request.host,
            generation = request.generation,
            seq = request.seq,
            "deep search results suppressed by the source filter"
        );
        return vec![];
    }
    *target.content_results = Some(results);
    *target.content_loading = false;
    target.state.hit_areas = None;
    vec![]
}
/// `/resume <id or name>`.
///
/// A session id, or text that names exactly one session of this directory, opens that session at once.
/// Anything else (several matches, none) opens the picker already filtered by the text.
pub(in crate::app::dispatch) fn dispatch_resume_by_query(
    app: &mut AppView,
    query: String,
) -> Vec<Effect> {
    use crate::app::session_title_resolve::{is_uuid_shaped, resume_candidates};
    use crate::views::modal::ActiveModal;
    let query = query.trim().to_owned();
    if query.is_empty() {
        return dispatch_show_session_picker(app);
    }
    if is_uuid_shaped(&query) {
        return dispatch_load_session(app, query, None, false);
    }
    let fallback_cwd = fuigo_paths::path_key(&app.cwd);
    let cwd = get_active_agent_mut(app).map_or(fallback_cwd, |agent| {
        fuigo_paths::path_key(&agent.session.cwd)
    });
    let summaries = fuigo_shell::session::persistence::local_summaries_for_cwd_sync(
        &cwd,
        fuigo_shell::session::persistence::RecentSessionSelection::Interactive,
    )
    .unwrap_or_default();
    if let [only] = resume_candidates(&query, &summaries).as_slice() {
        return dispatch_load_session(app, only.info.id.to_string(), None, false);
    }
    let effects = dispatch_show_session_picker(app);
    with_active_agent(app, |agent| {
        if let Some(ActiveModal::SessionPicker { state, .. }) = agent.active_modal.as_mut() {
            state.set_query(query.clone());
        }
    });
    effects
}
pub(in crate::app::dispatch) fn dispatch_show_session_picker(app: &mut AppView) -> Vec<Effect> {
    use crate::views::modal::ActiveModal;
    with_active_agent(app, |agent| {
        agent.active_modal = Some(ActiveModal::SessionPicker {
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
    });
    dispatch_fetch_session_list(app)
}
/// The picker (modal `/resume` or welcome screen) was dismissed without a pick.
/// A modal's fields (and generation) die with it, so its in-flight fetches are dropped by host liveness.
/// The welcome fields survive the close, so their in-flight fetches must be invalidated here.
pub(in crate::app::dispatch) fn dispatch_session_picker_closed(app: &mut AppView) -> Vec<Effect> {
    invalidate_picker_fetch_on_dismiss(app);
    vec![]
}
/// Fetch invalidation shared by every picker-dismissal path.
/// The welcome generation and shared list seq jointly orphan requests from the old host, incarnation, or Headless policy.
/// Welcome also drops the loading flag because the view survives dismissal.
fn invalidate_picker_fetch_on_dismiss(app: &mut AppView) {
    invalidate_foreign_picker(app);
    app.session_picker_generation = app.alloc_picker_generation();
    next_picker_list_generation(app);
    let is_welcome_dismissal = matches!(app.active_view, crate::app::app_view::ActiveView::Welcome);
    if is_welcome_dismissal {
        app.session_picker_loading = false;
    }
    app.session_picker_deep_search_seq += 1;
    app.session_picker_content_loading = false;
}
pub(in crate::app::dispatch) fn dispatch_pick_content_session_in_worktree(
    app: &mut AppView,
    session_id: String,
    _: String,
) -> Vec<Effect> {
    if session_picker_external_filter_active(app) {
        return vec![];
    }
    if session_picker_entry_is_conversation(app, &session_id) {
        app.show_toast("Chat conversations can't be resumed in a worktree");
        return vec![];
    }
    app.session_picker_entries = None;
    app.session_picker_loading = false;
    app.session_picker_state.reset();
    app.session_picker_content_results = None;
    app.session_picker_content_loading = false;
    if let Some(agent) = get_active_agent_mut(app) {
        agent.active_modal = None;
    }
    invalidate_picker_fetch_on_dismiss(app);
    dispatch_new_worktree_session(app, Some(session_id), None, None, None, None, None)
}
