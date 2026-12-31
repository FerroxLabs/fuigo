//! Async task-result application: routes task results into state.
use super::auth::{
    ensure_login_method, handle_auth_complete, handle_auth_url_ready, handle_mcp_auth_trigger_done,
    handle_mcp_setup_submit_done,
};
use super::billing::{
    PAYWALL_AUTO_CHECK_TIMEOUT, apply_auto_topup, handle_billing_fetched,
    handle_check_subscription_complete, handle_credit_limit_recheck_complete,
    handle_gate_refreshed, handle_gate_verify_timeout,
};
use super::cta::{
    handle_cta_plugin_install_done, handle_cta_plugin_reload_done,
    handle_plugin_cta_catalog_loaded, handle_plugin_cta_debounce_expired,
    handle_plugin_cta_mcps_loaded,
};
use super::ctx::{find_agent_by_session_id, get_active_agent_mut};
use super::notes::{handle_btw_response, handle_memory_note_saved};
use super::prompt::{
    defer_to_open_reload_window, handle_compact_complete, handle_prompt_response,
    handle_suggestion_debounce_expired, take_deferred_queue_resume,
};
use super::queue::push_and_page_flip;
use super::rewind::{
    dispatch_rewind_success, handle_rewind_execute_failed, handle_rewind_points_loaded,
    handle_rewind_undo_complete,
};
use super::router::{dispatch, dispatch_action_result};
use super::session::foreign::{
    handle_foreign_sessions_scanned, handle_session_list_failed, handle_session_list_loaded,
};
use super::session::fork::{
    handle_fork_session_failed, handle_fork_session_ready, handle_worktree_forked,
};
use super::session::lifecycle::{
    dispatch_exit_session, handle_context_window_set, handle_session_created,
    handle_session_failed, handle_switch_model_complete, handle_worktree_session_created,
    handle_worktree_session_failed,
};
use super::session::load::{
    handle_card_detail_loaded, handle_deep_search_results, handle_session_load_failed,
    handle_session_loaded, handle_session_restore_failed, handle_session_restored,
    handle_session_search_debounce_expired, remove_session_from_pickers,
};
use super::session::modal::remove_agent_and_cleanup;
use super::session::picker_routing::PickerRequest;
use super::settings::ui::apply_setting_rollback;
use super::status::{
    handle_coding_data_sharing_failed, handle_coding_data_sharing_updated,
    handle_context_info_complete, handle_session_usage_result, save_error_for_toast,
    scrub_error_for_toast, usage_modal_state_mut,
};
use super::transcript::{
    handle_hooks_list_loaded, handle_marketplace_list_loaded, handle_marketplace_updates_available,
    handle_mcp_toggle_done, handle_plugins_list_loaded, handle_skills_toggle_done,
    open_held_mcp_question,
};
use super::turn::handle_bg_task_killed;
use crate::app::actions::{
    Action, ClipboardPasteCompletion, ClipboardPasteContext, ClipboardPasteFailure,
    ClipboardPasteTarget, DoctorFixTarget, DoctorPlanningOutcome, Effect, ProbedAttachment,
    SubagentKillOutcome, SwitchModelError, TaskResult,
};
use crate::app::agent::AgentId;
use crate::app::agent_view::AgentDeferredSend;
use crate::app::app_view::{ActiveView, AppView, AuthState};
use crate::scrollback::block::RenderBlock;
use agent_client_protocol as acp;
pub(super) fn unregister_session_effect(session_id: Option<acp::SessionId>) -> Vec<Effect> {
    session_id
        .map(|sid| Effect::UnregisterActiveSession { session_id: sid })
        .into_iter()
        .collect()
}
pub(super) fn unregister_all_active_sessions(app: &AppView) -> Vec<Effect> {
    app.agents
        .values()
        .filter_map(|a| {
            a.session
                .session_id
                .as_ref()
                .map(|sid| Effect::UnregisterActiveSession {
                    session_id: sid.clone(),
                })
        })
        .collect()
}
pub(super) const X11_PRIMARY_PASTE_HINT: &str = "Try Shift+Insert to paste selected text";
fn show_clipboard_toast(target: &ClipboardPasteTarget, message: &str, app: &mut AppView) {
    match target {
        ClipboardPasteTarget::AgentPrompt { agent_id, .. } => {
            if let Some(agent) = app.agents.get_mut(agent_id) {
                agent.show_toast(message);
            }
        }
        ClipboardPasteTarget::DashboardDispatch | ClipboardPasteTarget::DashboardPeek { .. } => {
            if let Some(dashboard) = app.dashboard.as_mut() {
                dashboard.error_toast = Some(message.to_owned());
            }
        }
    }
}
pub(super) fn maybe_show_x11_primary_paste_hint(
    eligible: bool,
    completion: ClipboardPasteCompletion,
    target: &ClipboardPasteTarget,
    app: &mut AppView,
) {
    if !eligible || completion != ClipboardPasteCompletion::FullMiss {
        return;
    }
    show_clipboard_toast(target, X11_PRIMARY_PASTE_HINT, app);
}
/// Whether a completed clipboard probe should fall through to the `fuigo wrap` host-image request.
/// A clean `FullMiss` always qualifies; a remote read *error* (`AttachmentRead`) qualifies too.
/// Inside `fuigo wrap` the authoritative pasteboard is the local host's, not the (absent) remote one.
/// That error is therefore recoverable over the wrap OSC path.
/// Every other failure (`TextRead`, `TargetInsertion`, `AlreadyReported`) is a real dead end and must keep toasting.
/// The request itself still self-gates on `osc52_sink_active()`, so this is inert outside `fuigo wrap`.
pub(super) fn wrap_host_image_request_eligible(completion: ClipboardPasteCompletion) -> bool {
    matches!(
        completion,
        ClipboardPasteCompletion::FullMiss
            | ClipboardPasteCompletion::Failed(ClipboardPasteFailure::AttachmentRead)
    )
}
pub(super) fn show_clipboard_failure(
    target: &ClipboardPasteTarget,
    failure: ClipboardPasteFailure,
    app: &mut AppView,
) {
    let message = match failure {
        ClipboardPasteFailure::AlreadyReported => return,
        ClipboardPasteFailure::TextRead => "Couldn't read clipboard text",
        ClipboardPasteFailure::AttachmentRead => "Couldn't read clipboard contents",
        ClipboardPasteFailure::TargetInsertion => "Couldn't paste clipboard contents",
    };
    show_clipboard_toast(target, message, app);
}
fn apply_clipboard_paste_result(
    ctx: ClipboardPasteContext,
    image: ProbedAttachment,
    file_urls: Option<String>,
    app: &mut AppView,
) -> ClipboardPasteCompletion {
    match ctx.target.clone() {
        ClipboardPasteTarget::AgentPrompt { agent_id, .. } => app
            .agents
            .get_mut(&agent_id)
            .map_or(ClipboardPasteCompletion::Dropped, |agent| {
                agent.complete_clipboard_attachment_paste(ctx, image, file_urls)
            }),
        ClipboardPasteTarget::DashboardDispatch | ClipboardPasteTarget::DashboardPeek { .. } => app
            .dashboard
            .as_mut()
            .map_or(ClipboardPasteCompletion::Dropped, |dashboard| {
                dashboard.complete_clipboard_attachment_paste(ctx, image, file_urls)
            }),
    }
}
fn drain_clipboard_target(target: &ClipboardPasteTarget, app: &mut AppView) -> Vec<Effect> {
    match target {
        ClipboardPasteTarget::AgentPrompt { agent_id, .. } => {
            let is_active = app.active_view == ActiveView::Agent(*agent_id);
            let Some(agent) = app.agents.get_mut(agent_id) else {
                return vec![];
            };
            let resend = agent.take_deferred_send_after_paste();
            let action = resend
                .filter(|kind| is_active || matches!(kind, AgentDeferredSend::Stash))
                .and_then(|kind| agent.resume_deferred_send(kind));
            let mut effects = std::mem::take(&mut agent.pending_effects);
            if let Some(action) = action {
                effects.extend(dispatch(action, app));
            }
            effects
        }
        ClipboardPasteTarget::DashboardDispatch | ClipboardPasteTarget::DashboardPeek { .. } => {
            let Some(dashboard) = app.dashboard.as_mut() else {
                return vec![];
            };
            let resends = dashboard.take_deferred_sends_after_paste();
            let mut effects = std::mem::take(&mut dashboard.pending_effects);
            if matches!(app.active_view, ActiveView::AgentDashboard) {
                for action in resends {
                    effects.extend(dispatch(action, app));
                }
            }
            effects
        }
    }
}
pub(crate) fn current_doctor_target(
    app: &AppView,
    target: &DoctorFixTarget,
) -> Option<DoctorFixTarget> {
    let agent = app.agents.get(&target.agent_id)?;
    if agent.session.cwd != target.cwd {
        return None;
    }
    match (&target.session_id, &agent.session.session_id) {
        (Some(expected), Some(current))
            if expected == current
                && target.session_binding_epoch == agent.session_binding_epoch =>
        {
            Some(target.clone())
        }
        (None, Some(current))
            if agent.session_binding_epoch == target.session_binding_epoch.wrapping_add(1) =>
        {
            Some(DoctorFixTarget {
                session_id: Some(current.clone()),
                session_binding_epoch: agent.session_binding_epoch,
                ..target.clone()
            })
        }
        (None, None) if target.session_binding_epoch == agent.session_binding_epoch => {
            Some(target.clone())
        }
        _ => None,
    }
}
pub(crate) fn deliver_doctor_message(app: &mut AppView, preferred: AgentId, message: String) {
    let destination = app
        .agents
        .contains_key(&preferred)
        .then_some(preferred)
        .or_else(|| match app.active_view {
            ActiveView::Agent(id) if app.agents.contains_key(&id) => Some(id),
            _ => app.agents.keys().next().copied(),
        });
    if let Some(destination) = destination
        && let Some(agent) = app.agents.get_mut(&destination)
    {
        agent.scrollback.push_block(RenderBlock::system(message));
        return;
    }
    app.startup_warnings.push(crate::startup::StartupWarning {
        severity: crate::startup::WarningSeverity::Info,
        message,
        action: None,
    });
}
fn deliver_config_result(
    app: &mut AppView,
    report_to: crate::app::actions::ConfigWriteReport,
    result: Result<String, crate::config_write_queue::WriteFailure>,
) {
    use crate::app::actions::ConfigWriteReport;
    let result = result.map_err(crate::config_write_queue::WriteFailure::acknowledge);
    let text = match &result {
        Ok(m) | Err(m) => m.clone(),
    };
    match report_to {
        ConfigWriteReport::Dashboard if app.dashboard.is_some() => {
            if let Some(d) = app.dashboard.as_mut() {
                match result {
                    Ok(m) => d.error_toast = Some(m),
                    Err(e) => d.set_error_toast(&e),
                }
            }
        }
        ConfigWriteReport::Agent(id) if app.agents.contains_key(&id) => {
            if let Some(agent) = app.agents.get_mut(&id) {
                push_and_page_flip(&mut agent.scrollback, RenderBlock::system(text));
            }
        }
        ConfigWriteReport::Agent(id) => deliver_doctor_message(app, id, text),
        ConfigWriteReport::Dashboard | ConfigWriteReport::Anywhere => match app.active_view {
            ActiveView::Agent(id) => deliver_doctor_message(app, id, text),
            _ => match app.agents.keys().next().copied() {
                Some(id) => deliver_doctor_message(app, id, text),
                None => app.startup_warnings.push(crate::startup::StartupWarning {
                    severity: crate::startup::WarningSeverity::Info,
                    message: text,
                    action: None,
                }),
            },
        },
    }
}
pub(super) fn dispatch_task_result(result: TaskResult, app: &mut AppView) -> Vec<Effect> {
    if result.ends_startup() {
        app.finish_startup(fuigo_telemetry::startup::StartupOutcome::Ok);
    }
    if !matches!(
        &result,
        TaskResult::WorkspaceMembersUpserted { .. }
            | TaskResult::WorkspaceMembersUpsertTaskFailed { .. }
    ) {
        crate::app::workspace_sync::request(app);
    }
    match result {
        TaskResult::SessionCreated {
            agent_id,
            session_id,
            models: new_models,
            scheduler_background_loops,
        } => {
            let mut effects = handle_session_created(
                app,
                agent_id,
                session_id,
                new_models,
                scheduler_background_loops,
            );
            // A loosening held (not saved) until the session existed is sent to it now.
            effects.extend(super::modes::send_held_loosening(app, agent_id));
            effects
        }
        TaskResult::SessionFailed { agent_id, error } => {
            // No session came, so what the tab held goes unsent (nothing was saved).
            super::modes::drop_held_loosenings(app, agent_id);
            handle_session_failed(app, agent_id, error)
        }
        TaskResult::WorktreeSessionCreated {
            agent_id,
            session_id,
            worktree_path,
            session_cwd,
            models: new_models,
            scheduler_background_loops,
            copy_notice,
        } => {
            let mut effects = handle_worktree_session_created(
                app,
                agent_id,
                session_id,
                worktree_path,
                session_cwd,
                new_models,
                scheduler_background_loops,
                copy_notice,
            );
            effects.extend(super::modes::send_held_loosening(app, agent_id));
            effects
        }
        TaskResult::WorktreeForked {
            agent_id,
            session_id,
            worktree_path,
            session_cwd,
            code_restored,
            restore_summary,
            restore_degree,
            resume_session_id,
            copy_notice,
        } => handle_worktree_forked(
            app,
            agent_id,
            session_id,
            worktree_path,
            session_cwd,
            code_restored,
            restore_summary,
            restore_degree,
            resume_session_id,
            copy_notice,
        ),
        TaskResult::WorktreeSessionFailed { agent_id, error } => {
            super::modes::drop_held_loosenings(app, agent_id);
            handle_worktree_session_failed(app, agent_id, error)
        }
        TaskResult::ForkSessionReady {
            agent_id,
            new_session_id,
            cwd,
            parent_session_id,
        } => handle_fork_session_ready(app, agent_id, new_session_id, cwd, parent_session_id),
        TaskResult::ForkSessionFailed { agent_id, error } => {
            super::modes::drop_held_loosenings(app, agent_id);
            handle_fork_session_failed(app, agent_id, error)
        }
        TaskResult::BillingFetched {
            agent_id,
            balance,
            silent,
            subscription_tier,
            autotopup,
            nonce,
        } => handle_billing_fetched(
            app,
            agent_id,
            balance,
            silent,
            subscription_tier,
            autotopup,
            nonce,
        ),
        TaskResult::BillingError {
            agent_id,
            error,
            silent,
            nonce,
        } => {
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                if let Some(state) = usage_modal_state_mut(agent)
                    && state.fetch_nonce == nonce
                {
                    state.billing_loading = false;
                    state.billing_error = Some(error.clone());
                }
                if !silent {
                    agent.scrollback.push_block(RenderBlock::System(
                        crate::scrollback::blocks::SystemMessageBlock::new(format!(
                            "Billing error: {error}"
                        )),
                    ));
                }
            }
            vec![]
        }
        TaskResult::AppBillingFetched {
            balance,
            autotopup,
            nonce,
        } => {
            app.credit_balance = balance;
            apply_auto_topup(&mut app.auto_topup, &autotopup);
            if let Some(state) = app.dashboard.as_mut().and_then(|d| d.usage_modal.as_mut())
                && state.fetch_nonce == nonce
            {
                state.billing_loading = false;
                state.billing_error = None;
            }
            vec![]
        }
        TaskResult::AppBillingError { error, nonce } => {
            if let Some(state) = app.dashboard.as_mut().and_then(|d| d.usage_modal.as_mut())
                && state.fetch_nonce == nonce
            {
                state.billing_loading = false;
                state.billing_error = Some(error);
            }
            vec![]
        }
        TaskResult::GateRefreshed { settings } => handle_gate_refreshed(app, settings),
        TaskResult::SessionLoaded {
            agent_id,
            session_id,
            models: new_models,
            code_restored,
            restore_summary,
            restore_degree,
            running_prompt_id,
            scheduler_background_loops,
            attempt,
            restored_permission_mode,
            plan_review_restoring,
        } => handle_session_loaded(
            app,
            agent_id,
            session_id,
            new_models,
            code_restored,
            restore_summary,
            restore_degree,
            running_prompt_id,
            scheduler_background_loops,
            attempt,
            restored_permission_mode,
            plan_review_restoring,
        ),
        TaskResult::FolderTrustReloadOwed { loaded } => {
            let target = crate::app::folder_trust_reload::loaded_target(&loaded);
            let mut effects = dispatch_task_result(*loaded, app);
            if let Some((agent_id, session_id)) = target {
                crate::app::folder_trust_reload::mark_owed(app, agent_id, &session_id);
                effects.extend(crate::app::folder_trust_reload::poll(app));
            }
            effects
        }
        TaskResult::FolderTrustClosed {
            agent_id,
            session_id,
            outcome,
        } => crate::app::folder_trust_reload::handle_closed(app, agent_id, &session_id, outcome),
        TaskResult::FolderTrustLoaded {
            agent_id,
            session_id,
            generation,
            result,
        } => crate::app::folder_trust_reload::handle_loaded(
            app,
            agent_id,
            &session_id,
            generation,
            result,
        ),
        TaskResult::SessionMetaFromDisk {
            agent_id,
            title,
            last_turn_summary,
            last_turn_summary_gen,
        } => {
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                if let Some((raw, is_manual)) = title
                    && let Some(t) = fuigo_shell::session::persistence::sanitize_and_cap_title(&raw)
                {
                    if is_manual && agent.display_name.is_none() {
                        agent.display_name = Some(t.clone());
                    }
                    if agent.generated_session_title.is_none() {
                        agent.generated_session_title = Some(t);
                    }
                }
                if agent.last_turn_summary_gen == last_turn_summary_gen
                    && agent.last_turn_summary.is_none()
                {
                    agent.last_turn_summary = last_turn_summary;
                }
            }
            vec![]
        }
        TaskResult::SessionLoadFailed {
            agent_id,
            session_id,
            error,
            attempt,
        } => handle_session_load_failed(app, agent_id, session_id, error, attempt),
        TaskResult::SessionListLoaded {
            host,
            generation,
            sessions,
            partial,
            scope,
            seq,
            query,
        } => handle_session_list_loaded(
            app,
            PickerRequest {
                host,
                generation,
                seq,
            },
            sessions,
            partial,
            scope,
            query,
        ),
        TaskResult::ForeignSessionsScanned { entries, seq } => {
            handle_foreign_sessions_scanned(app, entries, seq)
        }
        TaskResult::ForeignResumeCwdCanonicalized {
            requested_cwd,
            canonical_cwd,
            launch_token,
        } => {
            let accepted_cwd = canonical_cwd.clone();
            if app.accept_foreign_resume_canonical_cwd(launch_token, &requested_cwd, canonical_cwd)
                && let Some(canonical_cwd) = accepted_cwd
            {
                vec![Effect::DetectForeignResumeHint {
                    canonical_cwd,
                    compat: app.foreign_session_compat,
                    fuigo_home: fuigo_tools::util::fuigo_home::fuigo_home(),
                    launch_token,
                }]
            } else {
                vec![]
            }
        }
        TaskResult::ForeignResumeHintDetected {
            canonical_cwd,
            launch_token,
            hint,
        } => {
            app.apply_foreign_resume_detection(launch_token, &canonical_cwd, hint);
            vec![]
        }
        TaskResult::SessionListFailed {
            host,
            generation,
            error,
            seq,
            query,
        } => handle_session_list_failed(
            app,
            PickerRequest {
                host,
                generation,
                seq,
            },
            error,
            query,
        ),
        TaskResult::SessionSearchDebounceExpired {
            host,
            generation,
            query,
            seq,
        } => handle_session_search_debounce_expired(
            app,
            PickerRequest {
                host,
                generation,
                seq,
            },
            query,
        ),
        TaskResult::RosterLoaded { sessions } => {
            app.leader_roster = sessions;
            app.dashboard_sessions_loading = false;
            vec![]
        }
        TaskResult::RosterFailed { error } => {
            tracing::debug!(error = %error, "leader roster fetch failed");
            app.dashboard_sessions_loading = false;
            vec![]
        }
        TaskResult::DashboardSessionsLoaded { sessions } => {
            app.dashboard_local_sessions = sessions;
            app.dashboard_sessions_loading = false;
            vec![]
        }
        TaskResult::DashboardRegistry(hosts) => {
            if !app.leader_mode
                && matches!(
                    app.active_view,
                    crate::app::app_view::ActiveView::AgentDashboard
                )
                && let Some(d) = app.dashboard.as_mut()
            {
                d.remote = crate::app::roster::remote_rows(hosts);
                if d.armed_delete_row_ref()
                    .is_some_and(|id| d.remote_row(id).is_some())
                {
                    d.delete_confirm = None;
                }
            }
            vec![]
        }
        TaskResult::RemoteStopped(stopped) => {
            app.show_toast(if stopped {
                "Stopped the turn in the other Fuigo"
            } else {
                "No turn stopped. Check the other Fuigo window."
            });
            vec![]
        }
        TaskResult::RemoteTail(address, change, tail) => {
            if let Some(d) = app.dashboard.as_mut() {
                d.tail_loading = false;
                d.tail = Some((address, change, tail));
            }
            vec![]
        }
        TaskResult::PhonePeek {
            device,
            ticket,
            session,
            tail,
        } => {
            let transcript = crate::phone::mirror::remote_transcript(&session, tail);
            app.phone_peeks.finish(&device, ticket, transcript);
            vec![]
        }
        TaskResult::PhoneRevoked(result) => {
            crate::phone::remote::revoked(app, result);
            vec![]
        }
        TaskResult::PhoneMachines(result) => {
            crate::phone::remote::machines_written(app, result);
            vec![]
        }
        TaskResult::DashboardRepos(repos) => {
            if let Some(d) = app.dashboard.as_mut() {
                d.repos_loading = false;
                d.repos.extend(repos);
            }
            vec![]
        }
        TaskResult::DashboardSeen { store, seen } => {
            app.workspace_store = store;
            app.workspace_write_in_flight = false;
            if let Some(d) = app.dashboard.as_mut() {
                match seen {
                    Ok(mut seen) => {
                        seen.extend(d.dirty_seen.clone());
                        d.seen = seen;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "dashboard read marks unavailable");
                        d.set_error_toast("Could not sync dashboard read marks");
                    }
                }
            }
            vec![]
        }
        TaskResult::SessionOwnerChecked { session_id, owner } => {
            super::dashboard::dashboard_owner_checked(app, &session_id, owner);
            vec![]
        }
        TaskResult::WorkspaceSnapshotLoaded { store, snapshot } => {
            app.workspace_writes_disabled = !matches!(
                store.schema_state(),
                fuigo_dashboard_store::SchemaState::Current
            );
            app.workspace_store = Some(store);
            app.workspace_snapshot = Some(snapshot);
            app.workspace_store_loading = false;
            app.workspace_write_in_flight = false;
            app.workspace_retry_metadata.clear();
            app.workspace_failed_metadata.clear();
            app.dashboard_sessions_loading = false;
            vec![]
        }
        TaskResult::WorkspaceSnapshotFailed { error } => {
            tracing::warn!(error = %error, "dashboard workspace load failed");
            app.workspace_store_loading = false;
            app.workspace_write_in_flight = false;
            app.dashboard_sessions_loading = false;
            app.show_toast(&format!("Could not load dashboard workspace: {error}"));
            vec![]
        }
        TaskResult::WorkspaceMembersUpserted {
            store,
            snapshot,
            failures,
            attempted,
        } => {
            app.workspace_writes_disabled = !matches!(
                store.schema_state(),
                fuigo_dashboard_store::SchemaState::Current
            );
            app.workspace_write_in_flight = false;
            let snapshot = match snapshot {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    let db_path = store.path().to_path_buf();
                    tracing::warn!(error = %error, "workspace snapshot after write failed");
                    app.workspace_store = None;
                    app.workspace_store_loading = true;
                    app.workspace_sync_requested = true;
                    app.show_toast("Dashboard workspace changed; refreshing");
                    return vec![Effect::LoadWorkspaceSnapshot { db_path }];
                }
            };
            app.workspace_store = Some(store);
            app.workspace_snapshot = Some(snapshot);
            let failed_ids: std::collections::HashSet<_> = failures
                .iter()
                .map(|failure| failure.session_id.clone())
                .collect();
            for member in &attempted {
                if !failed_ids.contains(member.key.session_id.as_ref()) {
                    app.workspace_retry_metadata.remove(&member.key.session_id);
                    app.workspace_failed_metadata.remove(&member.key.session_id);
                }
            }
            if !failures.is_empty() {
                let failure = &failures[0];
                tracing::warn!(
                    failed = failures.len(),
                    session_id = failure.session_id,
                    error = failure.error,
                    "dashboard workspace sync partially failed"
                );
                app.show_toast(&format!(
                    "Could not sync {} dashboard session{}",
                    failures.len(),
                    if failures.len() == 1 { "" } else { "s" }
                ));
            }
            if app.workspace_writes_disabled {
                app.workspace_sync_requested = false;
                app.show_toast("Dashboard workspace is read-only in this Fuigo version");
            } else {
                let mut request_retry = false;
                for member in attempted {
                    let Some(failure) = failures
                        .iter()
                        .find(|failure| failure.session_id == member.key.session_id.as_ref())
                    else {
                        continue;
                    };
                    let already_retried = app
                        .workspace_retry_metadata
                        .get(&member.key.session_id)
                        .is_some_and(|metadata| metadata == &member.metadata);
                    if failure.retryable && !already_retried {
                        app.workspace_retry_metadata
                            .insert(member.key.session_id.clone(), member.metadata.clone());
                        app.workspace_failed_metadata.remove(&member.key.session_id);
                        request_retry = true;
                    } else {
                        app.workspace_retry_metadata.remove(&member.key.session_id);
                        app.workspace_failed_metadata
                            .insert(member.key.session_id, member.metadata);
                    }
                }
                if request_retry {
                    app.workspace_sync_requested = true;
                }
            }
            vec![]
        }
        TaskResult::WorkspaceMembersUpsertTaskFailed { db_path, error } => {
            tracing::error!(error = %error, "dashboard workspace writer failed");
            app.workspace_store = None;
            app.workspace_write_in_flight = false;
            app.workspace_store_loading = true;
            app.show_toast("Dashboard workspace writer failed; reopening");
            vec![Effect::LoadWorkspaceSnapshot { db_path }]
        }
        TaskResult::CardDetailLoaded {
            host,
            generation,
            source,
            session_id,
            seq,
            detail,
        } => handle_card_detail_loaded(
            app,
            PickerRequest {
                host,
                generation,
                seq,
            },
            source,
            session_id,
            detail,
        ),
        TaskResult::SessionRestored {
            agent_id,
            local_session_id,
        } => handle_session_restored(app, agent_id, local_session_id),
        TaskResult::SessionRestoreFailed { agent_id, error } => {
            handle_session_restore_failed(app, agent_id, error)
        }
        TaskResult::SessionRestoreProgress { agent_id, message } => {
            if let Some(agent) = app.agents.get_mut(&agent_id)
                && !defer_to_open_reload_window(agent, agent_id, "SessionRestoreProgress")
            {
                agent.scrollback.push_block(RenderBlock::system(message));
            }
            vec![]
        }
        TaskResult::PromptResponse {
            agent_id,
            result,
            http_status,
            verdicts,
            prompt_id,
        } => {
            let effects = handle_prompt_response(
                app,
                agent_id,
                result,
                http_status,
                verdicts,
                prompt_id,
                true,
            );
            app.refresh_status_line_for(agent_id);
            effects
        }
        TaskResult::SendPromptNowFailed {
            agent_id,
            session_id,
            prompt_id,
            error,
            http_status,
            verdicts,
            blocks,
        } => {
            if app.agents.get(&agent_id).is_none_or(|agent| {
                agent.session.session_id.as_ref() != Some(&session_id)
                    || agent.shared_queue.iter().any(|row| {
                        row.id == prompt_id
                            && row.kind == fuigo_shell::session::prompt_queue::STOPPED_PROMPT_KIND
                    })
            }) {
                return vec![];
            }
            let Some(blocks) = blocks else {
                let effects = handle_prompt_response(
                    app,
                    agent_id,
                    Err(error),
                    http_status,
                    verdicts,
                    Some(prompt_id),
                    false,
                );
                app.refresh_status_line_for(agent_id);
                return effects;
            };
            let sid = session_id.0.to_string();
            super::queue::retire_optimistic_echo(
                &mut app.optimistic_prompt_echoes,
                &mut app.shared_prompt_queues,
                &sid,
                &prompt_id,
            );
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                // Taken before the retire below drops it: the requeued row gets the typed text, images and chips back
                // A payload kept only for its sent marks (no images or chips) requeues its wire blocks, as before
                let sent = agent
                    .pending_prompt_payloads
                    .remove(&prompt_id)
                    .filter(|sent| !sent.images.is_empty() || !sent.chip_elements.is_empty());
                agent.shared_queue.retain(|e| e.id != prompt_id);
                agent.note_queue_echo_retired(&prompt_id);
                if agent.expect_send_now_cancel.as_deref() == Some(prompt_id.as_str())
                    || agent.follow_without_jump_prompt_id.as_deref() == Some(prompt_id.as_str())
                {
                    agent.clear_send_now_expectation();
                }
                agent.retire_send_now_painted_block(&prompt_id);
                let text = blocks
                    .iter()
                    .find_map(|b| match b {
                        acp::ContentBlock::Text(t) => Some(t.text.clone()),
                        _ => None,
                    })
                    .unwrap_or_default();
                let id = agent.session.next_queue_id;
                agent.session.next_queue_id += 1;

                let row = match sent {
                    // Same payload the send built its blocks from; the drain rebuilds them and restores chips on edit or cancel
                    Some(sent) => crate::app::agent::QueuedPrompt {
                        images: sent.images,
                        chip_elements: sent.chip_elements,
                        ..crate::app::agent::QueuedPrompt::plain(
                            id,
                            sent.text,
                            crate::app::agent::QueueEntryKind::Prompt,
                        )
                    },
                    None => {
                        let text = fuigo_shell::extensions::prompt_meta::PromptText::from_blocks(
                            text, &blocks,
                        );
                        crate::app::agent::QueuedPrompt {
                            wire_blocks: Some(blocks),
                            ..crate::app::agent::QueuedPrompt::plain(
                                id,
                                text,
                                crate::app::agent::QueueEntryKind::Prompt,
                            )
                        }
                    }
                };
                agent.session.pending_prompts.push_front(row);
                agent.show_toast(&format!("Send now failed. Requeued: {error}"));
                return super::queue::dispatch_confirmed_send_now(app, agent_id, &session_id);
            }
            vec![]
        }
        TaskResult::PreferredModelPersisted { result } => {
            if let Err(err) = result
                && let Some(agent) = get_active_agent_mut(app)
            {
                agent.scrollback.push_block(RenderBlock::system(format!(
                    "Couldn't save preferred model: {err} (still active for this session)"
                )));
            }
            vec![]
        }
        TaskResult::SchedulerControlComplete {
            agent_id,
            session_id,
            message,
        } => {
            // A control with nothing to say (a released file fire) prints nothing.
            if let Some(agent) = app.agents.get_mut(&agent_id)
                && agent.session.session_id.as_ref() == Some(&session_id)
                && !message.is_empty()
            {
                agent.scrollback.push_block(RenderBlock::system(message));
            }
            vec![]
        }
        TaskResult::CancelComplete => {
            tracing::trace!("Cancel notification sent successfully");
            vec![]
        }
        TaskResult::ConsentPersistFailed { error } => {
            tracing::warn!(%error, "consent answer not persisted; the notice re-arms next launch");
            app.show_toast(
                "\u{2717} Could not save your answer, so this notice returns next launch",
            );
            vec![]
        }
        TaskResult::ConsentRecorded { notice_id, version } => match app.account_email.clone() {
            Some(account) => {
                vec![Effect::PersistConsentAnswer {
                    account: Some(account),
                    notice_id,
                    version,
                    acked: true,
                }]
            }
            None => vec![],
        },
        TaskResult::KillSubagentComplete {
            session_id,
            subagent_id,
            outcome,
        } => {
            if let SubagentKillOutcome::NothingLive { status } = outcome {
                let status = status.as_deref().unwrap_or("cancelled");
                crate::app::acp_handler::finalize_killed_subagent(
                    app,
                    &session_id,
                    &subagent_id,
                    status,
                );
            }
            vec![]
        }
        TaskResult::CompactComplete { agent_id, result } => {
            handle_compact_complete(app, agent_id, result)
        }
        TaskResult::LimitReady {
            ticket,
            session_id,
            switched,
            result,
        } => {
            let Some((&id, agent)) = app
                .agents
                .iter_mut()
                .find(|(_, agent)| agent.session.session_id.as_ref() == Some(&session_id))
            else {
                return vec![];
            };
            let mut effects = Vec::new();
            if switched {
                agent.session.model_switch_pending = false;
                agent.session.models.model_changed_during_switch = false;
                effects.extend(take_deferred_queue_resume(agent));
            }
            let Some(limit) = agent
                .limit_prompt
                .as_mut()
                .filter(|limit| limit.pending == Some(ticket))
            else {
                return effects;
            };
            if let Err(error) = result {
                limit.pending = None;
                if let SwitchModelError::Other(message) = error {
                    agent.show_toast(&message);
                } else if let Some(model) = limit.failover.clone() {
                    effects.extend(handle_switch_model_complete(
                        app,
                        id,
                        acp::ModelId::new(model),
                        None,
                        Err(error),
                        None,
                    ));
                }
                return effects;
            }
            if switched && let Some(model) = limit.failover.clone() {
                agent
                    .session
                    .models
                    .set_current(acp::ModelId::new(model), None);
                agent.refresh_context_total();
            }
            agent.limit_prompt = None;
            agent.session.enqueue_prompt("continue".into());
            if app.reconnect_pending {
                return vec![];
            }
            effects.extend(super::queue::maybe_drain_queue_and_note_peek(app, id));
            effects
        }
        TaskResult::SwitchModelComplete {
            agent_id,
            model_id,
            effort,
            result,
            prev_model_id,
        } => handle_switch_model_complete(app, agent_id, model_id, effort, result, prev_model_id),
        TaskResult::ContextWindowSet {
            agent_id,
            window,
            result,
        } => handle_context_window_set(app, agent_id, window, result),
        TaskResult::BgTaskKilled {
            session_id,
            task_id,
            outcome,
        } => handle_bg_task_killed(app, session_id, task_id, outcome),
        TaskResult::BgTaskKillFailed {
            session_id,
            task_id,
            error,
        } => {
            tracing::warn!(task_id = %task_id, error = %error, "Failed to kill bg task");
            if let Some(agent) = find_agent_by_session_id(&mut app.agents, &session_id)
                && let Some(task) = agent.session.bg_tasks.get_mut(&task_id)
            {
                task.pending_kill = false;
                task.kill_requested_at = None;
            }
            vec![]
        }
        TaskResult::ChangelogFetched { markdown, entries } => {
            app.changelog_markdown = markdown;
            app.changelog_bullets = fuigo_shell::util::changelog::bullets_from_entries(&entries, 3);
            vec![]
        }
        TaskResult::ClipboardAttachmentProbed {
            ctx,
            image,
            file_urls,
        } => {
            let is_clipboard_key = ctx.source.is_clipboard_key();
            let primary_hint_eligible = is_clipboard_key
                && !app.screen_mode.is_minimal()
                && crate::clipboard::x11_primary_guidance_available();
            let target = ctx.target.clone();
            let wrap_text = if is_clipboard_key {
                ctx.source.text().map(str::to_owned)
            } else {
                None
            };
            let completion = apply_clipboard_paste_result(ctx, image, file_urls, app);
            let wrap_request_emitted = wrap_host_image_request_eligible(completion)
                && is_clipboard_key
                && crate::wrap_clipboard_image::maybe_request_wrap_host_image(
                    None,
                    wrap_text.as_deref(),
                    None,
                );
            let effects = drain_clipboard_target(&target, app);
            maybe_show_x11_primary_paste_hint(
                primary_hint_eligible && !wrap_request_emitted,
                completion,
                &target,
                app,
            );
            if let ClipboardPasteCompletion::Failed(failure) = completion
                && !wrap_request_emitted
            {
                show_clipboard_failure(&target, failure, app);
            }
            effects
        }
        TaskResult::PromptImagePreviewPrepared => vec![],
        TaskResult::PromptImagePersisted { agent_id, image } => {
            let Some(agent) = app.agents.get_mut(&agent_id) else {
                return vec![];
            };
            agent.paste_probe_in_flight = agent.paste_probe_in_flight.saturating_sub(1);
            // The chip may have been deleted meanwhile; otherwise swap its bytes for the file
            if image.session_image_path.is_some()
                && let Some(live) = agent
                    .prompt
                    .images
                    .iter_mut()
                    .find(|live| live.preview.identity() == image.preview.identity())
            {
                live.session_image_path = image.session_image_path;
                live.encoded_bytes = None;
            }
            drain_clipboard_target(
                &ClipboardPasteTarget::AgentPrompt {
                    agent_id,
                    images_dir: None,
                    from_feedback_pane: false,
                },
                app,
            )
        }
        TaskResult::DoctorFixPlanned { target, result } => {
            let Some(target) = current_doctor_target(app, &target) else {
                deliver_doctor_message(
                    app,
                    target.agent_id,
                    "This fix was cancelled because the session changed. Run `/doctor fix` again."
                        .to_owned(),
                );
                return vec![];
            };
            match result {
                Ok(DoctorPlanningOutcome::Listing(listing)) => {
                    deliver_doctor_message(app, target.agent_id, listing);
                }
                Ok(DoctorPlanningOutcome::Plan(plan)) => {
                    super::prompt::open_doctor_fix_question(app, target, plan);
                }
                Ok(DoctorPlanningOutcome::RunLocally(command)) => {
                    deliver_doctor_message(
                        app,
                        target.agent_id,
                        format!(
                            "This fix configures your local computer, not this SSH session.\nOn your local computer, run: {command}"
                        ),
                    );
                }
                Err(error) => deliver_doctor_message(
                    app,
                    target.agent_id,
                    if error.starts_with("Could not prepare the fix:") {
                        error
                    } else {
                        format!("Could not prepare the fix: {error}")
                    },
                ),
            }
            vec![]
        }
        TaskResult::DoctorFixApplied { target, result } => {
            let message = match result {
                Ok(outcome) => crate::diagnostics::format_fix_success(&outcome),
                Err(error) if error.starts_with("Could not apply the fix:") => error,
                Err(error) => format!("Could not apply the fix: {error}"),
            };
            deliver_doctor_message(app, target.agent_id, message);
            vec![]
        }
        TaskResult::AnnouncementsHiddenPersisted { result } => {
            if let Err(e) = result {
                tracing::warn!("Failed to persist announcements hidden state: {}", e);
            }
            vec![]
        }
        TaskResult::PeerRpcDone { agent_id, outcome } => {
            super::peer::on_rpc_done(app, agent_id, outcome)
        }
        TaskResult::PromptHistoryLoaded { agent_id, prompts } => {
            use fuigo_tools::implementations::skills::skill::extract_skill_display_text;
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                agent.session.prompt_history_loading = false;
                let fetched: Vec<String> = prompts
                    .into_iter()
                    .map(|p| extract_skill_display_text(&p).unwrap_or(p))
                    .collect();
                let local: std::collections::HashSet<String> = agent
                    .session
                    .prompt_history
                    .iter()
                    .flat_map(|p| {
                        let t = p.trim();
                        [t.to_owned(), t.strip_prefix("! ").unwrap_or(t).to_owned()]
                    })
                    .collect();
                let local_entries = agent.session.prompt_history.len();
                let fetched_entries = fetched.len();
                agent
                    .session
                    .prompt_history
                    .extend(fetched.into_iter().filter(|p| !local.contains(p.trim())));
                agent
                    .session
                    .prompt_history
                    .truncate(crate::app::agent::PROMPT_HISTORY_CAP);
                tracing::info!(
                    history.local_entries = local_entries,
                    history.fetched_entries = fetched_entries,
                    history.merged_entries = agent.session.prompt_history.len(),
                    "history.fetch_merged"
                );
                if agent.prompt.history_search.is_active() {
                    let history = agent.combined_prompt_history();
                    agent.prompt.history_search.refresh_items(&history);
                    if !agent.prompt.history_search.is_browse() {
                        let query = agent.prompt.text().to_owned();
                        agent.prompt.history_search.update_query(&query);
                    }
                }
            }
            vec![]
        }
        TaskResult::AuthComplete { request_seq, meta } => {
            handle_auth_complete(app, request_seq, meta)
        }
        TaskResult::FluxStored { request_seq } => super::auth::handle_flux_stored(app, request_seq),
        TaskResult::FluxRevoked {
            outcome,
            logged_out,
        } => {
            let effects = if logged_out {
                dispatch_task_result(TaskResult::LogoutComplete, app)
            } else {
                vec![]
            };
            super::auth::handle_flux_revoked(app, outcome);
            effects
        }
        TaskResult::FluxSignedOut { error } => super::auth::handle_flux_signed_out(app, error),
        TaskResult::SubscriptionSignedOut { provider, error } => {
            app.refresh_sign_in_status();
            app.sign_in_notice = Some(match error {
                None if provider == fuigo_shell::auth::subscription::SubscriptionProvider::Plan => {
                    "Signed out of ChatGPT plan.".into()
                }
                Some(e)
                    if provider == fuigo_shell::auth::subscription::SubscriptionProvider::Plan =>
                {
                    e
                }
                None => format!(
                    "Signed out of {}. Its tokens were removed from this machine; they were not revoked at the provider.",
                    provider.label()
                ),
                Some(e) => format!("Could not sign out of {}: {e}", provider.label()),
            });
            vec![]
        }
        TaskResult::AuthFailed { request_seq, error } => {
            if let AuthState::Authenticating {
                request_seq: current_seq,
                ..
            } = &app.auth_state
                && *current_seq == request_seq
            {
                if matches!(
                    app.subscription_signin,
                    crate::app::app_view::SignInKind::Subscription(
                        fuigo_shell::auth::subscription::SubscriptionProvider::Plan
                    )
                ) {
                    app.refresh_sign_in_status();
                }
                app.set_auth_state(AuthState::Pending { error: Some(error) });
                app.auth_code_input.reset();
            }
            app.cancelled_sign_in.take_if(|left| {
                left.provider == crate::app::app_view::SignInKind::Flux
                    && left.request_seq == request_seq
            });
            crate::app::effects::flux_signin::show_unreported_saves(app, false);
            vec![]
        }
        TaskResult::AuthUrlReady {
            request_seq,
            auth_url,
            external,
            mode,
        } => handle_auth_url_ready(app, request_seq, auth_url, external, mode),
        TaskResult::AuthCodeSubmitted { .. } => vec![],
        TaskResult::AuthCancelComplete => vec![],
        TaskResult::BtwCancelComplete => vec![],
        TaskResult::McpsListLoaded { agent_id, result } => {
            use crate::views::extensions_modal::TabDataState;
            if let Some(agent) = app.agents.get_mut(&agent_id)
                && let Some(ref mut modal) = agent.extensions_modal
            {
                modal.pending_action = None;
                modal.pending_entry_index = None;
                modal.mcps_data = match result {
                    Ok(response) => TabDataState::Loaded(response),
                    Err(e) => TabDataState::Error(e),
                };
            }
            vec![]
        }
        TaskResult::McpAuthTriggerDone {
            request_id,
            agent_id,
            server_name,
            result,
        } => handle_mcp_auth_trigger_done(app, agent_id, request_id, server_name, result),
        TaskResult::McpSetupSubmitDone {
            request_id,
            agent_id,
            server_name,
            result,
        } => handle_mcp_setup_submit_done(app, agent_id, request_id, server_name, result),
        TaskResult::HooksListLoaded { agent_id, result } => {
            handle_hooks_list_loaded(app, agent_id, result)
        }
        TaskResult::PluginsListLoaded { agent_id, result } => {
            handle_plugins_list_loaded(app, agent_id, result)
        }
        TaskResult::HooksActionResult { agent_id, result }
        | TaskResult::PluginsActionResult { agent_id, result }
        | TaskResult::MarketplaceActionResult { agent_id, result } => {
            dispatch_action_result(app, agent_id, result)
        }
        TaskResult::CtaPluginInstallDone {
            agent_id,
            plugin_name,
            result,
        } => handle_cta_plugin_install_done(app, agent_id, plugin_name, result),
        TaskResult::CtaPluginReloadDone {
            agent_id,
            plugin_name,
            result,
        } => handle_cta_plugin_reload_done(app, agent_id, plugin_name, result),
        TaskResult::WorkingDiffLoaded {
            agent_view_id,
            session_id,
            result,
        } => {
            if let Some(agent) = app.agents.get_mut(&agent_view_id)
                && agent.session.session_id.as_ref() == Some(&session_id)
            {
                crate::slash::commands::diff::show_result(agent, result);
            }
            vec![]
        }
        TaskResult::PluginCtaMcpsLoaded {
            agent_id,
            plugin_name,
            result,
        } => handle_plugin_cta_mcps_loaded(app, agent_id, plugin_name, result),
        TaskResult::CtaInstalledDismissTimeout {
            agent_id,
            plugin_name,
        } => {
            use crate::app::agent_view::CtaPhase;
            if let Some(agent) = app.agents.get_mut(&agent_id)
                && let CtaPhase::Installed { name } = &agent.plugin_cta.phase
                && *name == plugin_name
            {
                agent.plugin_cta.phase = CtaPhase::Hidden;
            }
            vec![]
        }
        TaskResult::McpToggleDone { agent_id, result } => {
            handle_mcp_toggle_done(app, agent_id, result)
        }
        TaskResult::HeldMcpServers { agent_id, held } => {
            open_held_mcp_question(app, agent_id, held)
        }
        TaskResult::MarketplaceUpdatesAvailable { agent_id, updates } => {
            handle_marketplace_updates_available(app, agent_id, updates)
        }
        TaskResult::MarketplaceListLoaded { agent_id, result } => {
            handle_marketplace_list_loaded(app, agent_id, result)
        }
        TaskResult::PluginCtaCatalogLoaded { agent_id, result } => {
            handle_plugin_cta_catalog_loaded(app, agent_id, result)
        }
        TaskResult::SkillsListLoaded { agent_id, result } => {
            use crate::views::extensions_modal::TabDataState;
            if let Some(agent) = app.agents.get_mut(&agent_id)
                && let Some(ref mut modal) = agent.extensions_modal
            {
                modal.skills_data = match result {
                    Ok(skills) => {
                        modal.seed_skills_groups_once(&skills);
                        TabDataState::Loaded(skills)
                    }
                    Err(e) => TabDataState::Error(e),
                };
                modal.pending_action = None;
                modal.pending_entry_index = None;
            }
            vec![]
        }
        TaskResult::RecentlyBlockedLoaded {
            agent_id,
            session_id,
            request_id,
            rows,
        } => {
            if let Some(agent) = app.agents.get_mut(&agent_id)
                && agent.session.session_id.as_ref() == Some(&session_id)
                && let Some(crate::views::modal::ActiveModal::FolderTrust { state }) =
                    agent.active_modal.as_mut()
                && state.request_id == request_id
            {
                state.blocked = rows;
            }
            vec![]
        }
        TaskResult::WorkflowsListLoaded {
            agent_id,
            session_id,
            result,
        } => {
            use crate::views::extensions_modal::TabDataState;
            if let Some(agent) = app.agents.get_mut(&agent_id)
                && agent.session.session_id.as_ref() == Some(&session_id)
                && let Some(ref mut modal) = agent.extensions_modal
            {
                modal.workflows_data = match result {
                    Ok(workflows) => TabDataState::Loaded(workflows),
                    Err(e) => TabDataState::Error(e),
                };
            }
            vec![]
        }
        TaskResult::SkillsToggleDone { agent_id, result } => {
            handle_skills_toggle_done(app, agent_id, result)
        }
        TaskResult::ShareSessionComplete {
            agent_id,
            share_url,
        } => {
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                agent
                    .scrollback
                    .push_block(crate::scrollback::block::RenderBlock::system(format!(
                        "Session shared: {share_url}"
                    )));
            }
            vec![]
        }
        TaskResult::ShareSessionFailed { agent_id, error } => {
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                agent
                    .scrollback
                    .push_block(crate::scrollback::block::RenderBlock::system(format!(
                        "Couldn't share session: {error}"
                    )));
            }
            vec![]
        }
        TaskResult::SessionAgentNameResolved {
            agent_id,
            agent_name,
        } => {
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                agent.session_agent_name = agent_name.clone();
                if let Some(modal) = agent.agents_modal.as_mut() {
                    modal.active_agent = agent_name;
                }
            }
            vec![]
        }
        TaskResult::SessionInfoComplete {
            agent_id,
            session_id,
            info,
            text,
            fields,
            nonce,
        } => {
            let minimal = app.screen_mode.is_minimal();
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                if agent.session.session_id.as_ref() != Some(&session_id) {
                    return vec![];
                }
                if let Some(state) = usage_modal_state_mut(agent)
                    && state.fetch_nonce != nonce
                {
                    return vec![];
                }
                agent.session_agent_name = info.data.agent_name.clone();
                if let Some(modal) = agent.agents_modal.as_mut() {
                    modal.active_agent = info.data.agent_name.clone();
                }
                agent.apply_full_context_info(info.data.context);
                if let Some(state) = usage_modal_state_mut(agent) {
                    state.session_fields = Some(fields);
                    state.session_error = None;
                } else if minimal {
                    push_and_page_flip(
                        &mut agent.scrollback,
                        crate::scrollback::block::RenderBlock::system(text),
                    );
                }
            }
            vec![]
        }
        TaskResult::SessionInfoFailed {
            agent_id,
            session_id,
            error,
            nonce,
        } => {
            let minimal = app.screen_mode.is_minimal();
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                if agent.session.session_id.as_ref() != Some(&session_id) {
                    return vec![];
                }
                if let Some(state) = usage_modal_state_mut(agent) {
                    if state.fetch_nonce == nonce {
                        state.session_error = Some(error);
                    }
                } else if minimal {
                    push_and_page_flip(
                        &mut agent.scrollback,
                        crate::scrollback::block::RenderBlock::system(format!(
                            "Couldn't load session info: {error}"
                        )),
                    );
                }
            }
            vec![]
        }
        TaskResult::CodingDataSharingUpdated {
            agent_id,
            opted_in,
            seq,
        } => handle_coding_data_sharing_updated(app, agent_id, opted_in, seq),
        TaskResult::CodingDataSharingFailed {
            agent_id,
            error,
            rollback_to_opted_in,
            seq,
        } => handle_coding_data_sharing_failed(app, agent_id, error, rollback_to_opted_in, seq),
        TaskResult::RenameSessionComplete { agent_id, title } => {
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                let safe = crate::views::session_title::sanitize_display_text(&title);
                agent
                    .scrollback
                    .push_block(crate::scrollback::block::RenderBlock::system(format!(
                        "Session renamed to \"{safe}\""
                    )));
            }
            vec![]
        }
        TaskResult::RenameSessionFailed { agent_id, error } => {
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                agent
                    .scrollback
                    .push_block(crate::scrollback::block::RenderBlock::system(format!(
                        "Couldn't rename session: {error}"
                    )));
            }
            vec![]
        }
        TaskResult::ResetSessionTitleComplete { agent_id } => {
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                agent.title_unpin_committed = false;
                agent
                    .scrollback
                    .push_block(crate::scrollback::block::RenderBlock::system(
                        "Session title reset to auto",
                    ));
            }
            vec![]
        }
        TaskResult::ResetSessionTitleFailed {
            agent_id,
            error,
            previous_display_name,
            previous_generated_title,
        } => {
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                if agent.title_unpin_committed {
                    agent.title_unpin_committed = false;
                    agent
                        .scrollback
                        .push_block(crate::scrollback::block::RenderBlock::system(
                            "Session title reset to auto",
                        ));
                } else {
                    agent.display_name = previous_display_name;
                    agent.generated_session_title = previous_generated_title;
                    agent
                        .scrollback
                        .push_block(crate::scrollback::block::RenderBlock::system(format!(
                            "Couldn't reset session title: {error}"
                        )));
                }
            }
            vec![]
        }
        TaskResult::DeleteSessionComplete {
            source,
            session_id,
            after,
        } => {
            use crate::app::actions::AfterSessionDelete;
            remove_session_from_pickers(
                app,
                &source,
                &session_id,
                after != AfterSessionDelete::Stay,
            );
            if after == AfterSessionDelete::Stay {
                app.dashboard_local_sessions
                    .retain(|entry| entry.session_id != session_id);
                app.leader_roster
                    .retain(|entry| entry.session_id != session_id);
                app.show_toast("Session deleted");
                return vec![];
            }
            if after == AfterSessionDelete::UnusedHusk {
                app.dashboard_local_sessions
                    .retain(|entry| entry.session_id != session_id);
                app.leader_roster
                    .retain(|entry| entry.session_id != session_id);
                return vec![];
            }
            let sid = acp::SessionId::new(session_id.clone());
            let to_remove: Vec<_> = app
                .agents
                .iter()
                .filter(|(_, agent)| agent.session.session_id.as_ref() == Some(&sid))
                .map(|(id, _)| *id)
                .collect();
            let foreground =
                matches!(app.active_view, ActiveView::Agent(id) if to_remove.contains(&id));
            let roster_row = crate::views::dashboard::DashboardRowId::Roster {
                session_id: session_id.clone(),
            };
            let closed_rows: Vec<_> = to_remove
                .iter()
                .copied()
                .map(crate::views::dashboard::DashboardRowId::TopLevel)
                .chain(std::iter::once(roster_row))
                .collect();
            let selected = app.dashboard.as_ref().and_then(|d| d.selected.clone());
            let neighbor = if after == AfterSessionDelete::Dashboard
                && let Some(sel) = selected.as_ref().filter(|sel| closed_rows.contains(sel))
            {
                super::dashboard::dashboard_neighbor_row(app, sel)
            } else {
                None
            };
            app.dashboard_local_sessions
                .retain(|entry| entry.session_id != session_id);
            app.leader_roster
                .retain(|entry| entry.session_id != session_id);
            let attached_was_removed = app
                .dashboard
                .as_ref()
                .and_then(|d| d.attached_agent)
                .is_some_and(|id| to_remove.contains(&id));
            for id in to_remove {
                remove_agent_and_cleanup(app, id);
            }
            let mut effects = unregister_session_effect(Some(sid));
            if after == AfterSessionDelete::Dashboard {
                if let Some(d) = app.dashboard.as_mut() {
                    d.delete_confirm = None;
                    if attached_was_removed {
                        d.close_popup();
                    }
                    let selected_closed = d
                        .selected
                        .as_ref()
                        .is_some_and(|sel| closed_rows.contains(sel));
                    match (selected_closed, neighbor) {
                        (true, Some(n)) => d.focus_row(n),
                        (true, None) => d.focus_new_agent_button(),
                        _ => {}
                    }
                }
                if foreground {
                    super::dashboard::ensure_dashboard_state(app);
                    app.active_view = ActiveView::AgentDashboard;
                }
            } else if foreground && after == AfterSessionDelete::Welcome {
                effects.extend(dispatch_exit_session(app));
            }
            app.show_toast("Session deleted");
            effects
        }
        TaskResult::DeleteSessionFailed {
            source,
            session_id,
            error,
        } => {
            tracing::warn!(source, session_id = %session_id, error = %error, "session delete failed");
            let text = delete_failed_text(&error);
            // The toast is one line and cut to the width; the refusal can be a sentence long, so the open session it
            // belongs to (else the focused one) also gets it whole in scrollback, as a failed rename does
            let target = app
                .agents
                .iter()
                .find(|(_, a)| {
                    a.session
                        .session_id
                        .as_ref()
                        .is_some_and(|s| s.0.as_ref() == session_id)
                })
                .map(|(id, _)| *id)
                .or(match app.active_view {
                    ActiveView::Agent(id) => Some(id),
                    _ => None,
                });
            if let Some(agent) = target.and_then(|id| app.agents.get_mut(&id)) {
                agent
                    .scrollback
                    .push_block(crate::scrollback::block::RenderBlock::system(text.clone()));
            }
            app.show_toast(&text);
            vec![]
        }
        TaskResult::ContextInfoComplete {
            agent_id,
            session_id,
            info,
            nonce,
        } => handle_context_info_complete(app, agent_id, &session_id, info, nonce),
        TaskResult::ContextInfoFailed {
            agent_id,
            session_id,
            error,
            nonce,
        } => {
            let minimal = app.screen_mode.is_minimal();
            let Some(agent) = app.agents.get_mut(&agent_id) else {
                return vec![];
            };
            if agent.session.session_id.as_ref() != Some(&session_id) {
                return vec![];
            }
            if let Some(state) = usage_modal_state_mut(agent) {
                if state.fetch_nonce == nonce {
                    state.context_error = Some(error);
                }
            } else if minimal {
                push_and_page_flip(
                    &mut agent.scrollback,
                    crate::scrollback::block::RenderBlock::system(format!(
                        "Couldn't load context info: {error}"
                    )),
                );
            }
            vec![]
        }
        TaskResult::SessionUsageComplete {
            agent_id,
            session_id,
            usage,
            nonce,
        } => handle_session_usage_result(
            app,
            agent_id,
            &session_id,
            crate::app::status_blocks::session_usage_block_text(&usage),
            nonce,
        ),
        TaskResult::SessionUsageFailed {
            agent_id,
            session_id,
            error,
            nonce,
        } => handle_session_usage_result(
            app,
            agent_id,
            &session_id,
            format!("Couldn't load session usage: {error}"),
            nonce,
        ),
        TaskResult::FeedbackComplete { agent_id } => {
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                agent
                    .scrollback
                    .push_block(crate::scrollback::block::RenderBlock::system(
                        super::notes::FEEDBACK_THANKS.to_string(),
                    ));
            } else {
                // P152 (r3 LOW): the tab the report came from closed meanwhile; confirm it where the user
                // is, as a scrollback line (minimal mode does not draw toasts).
                feedback_outcome_on_active_tab(app, super::notes::FEEDBACK_THANKS.to_string());
            }
            vec![]
        }
        TaskResult::FeedbackFailed { agent_id, error } => {
            let message = format!("Couldn't send feedback: {error}");
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                agent
                    .scrollback
                    .push_block(crate::scrollback::block::RenderBlock::system(message));
            } else {
                feedback_outcome_on_active_tab(app, message);
            }
            vec![]
        }
        TaskResult::FeedbackTraceUploaded { agent_id, error } => {
            if let Some(error) = error
                && let Some(agent) = app.agents.get_mut(&agent_id)
            {
                agent
                    .scrollback
                    .push_block(crate::scrollback::block::RenderBlock::system(format!(
                        "Couldn't upload a session trace; your feedback was still sent. {error}"
                    )));
            }
            vec![]
        }
        TaskResult::MemoryNoteSaved { agent_id, result } => {
            handle_memory_note_saved(app, agent_id, result)
        }
        TaskResult::MemoryNoteRewritten {
            agent_id,
            result,
            nonce,
        } => {
            if let Some(agent) = app.agents.get_mut(&agent_id)
                && let Ok(markdown) = result
                && let Some(crate::views::modal::ActiveModal::RememberNoteReview {
                    ref mut enhanced_content,
                    ref mut cached_lines,
                    rewrite_nonce,
                    ..
                }) = agent.active_modal
                && rewrite_nonce == nonce
            {
                *enhanced_content = Some(markdown);
                *cached_lines = None;
            }
            vec![]
        }
        TaskResult::BundleStatusReady {
            has_cache,
            version,
            personas,
            roles,
            agents,
            skills,
            persona_details,
            role_details,
        } => {
            app.bundle_state.has_cache = has_cache;
            app.bundle_state.version = version.unwrap_or_default();
            app.bundle_state.personas = personas;
            app.bundle_state.roles = roles;
            app.bundle_state.agents = agents;
            app.bundle_state.skills = skills;
            app.bundle_state.persona_details = persona_details;
            app.bundle_state.role_details = role_details;
            vec![]
        }
        TaskResult::BundleStatusFailed { error } => {
            tracing::warn!(error = %error, "bundle status fetch failed");
            vec![]
        }
        TaskResult::CatalogEntryReady {
            kind,
            name,
            content,
        } => {
            if let ActiveView::Agent(id) = app.active_view
                && let Some(agent) = app.agents.get_mut(&id)
            {
                let title = format!("{kind}: {name}");
                agent.block_viewer = Some(
                    crate::views::block_viewer::BlockViewerPane::for_plain_text(&title, &content),
                );
            }
            vec![]
        }
        TaskResult::CatalogEntryFailed { error } => {
            tracing::warn!(error = %error, "catalog entry fetch failed");
            if let ActiveView::Agent(id) = app.active_view
                && let Some(agent) = app.agents.get_mut(&id)
            {
                agent
                    .scrollback
                    .push_block(RenderBlock::system(format!("Couldn't load entry: {error}")));
            }
            vec![]
        }
        TaskResult::BtwHistoryLoaded {
            agent_id,
            binding_epoch,
            result,
        } => super::notes::handle_btw_history_loaded(app, agent_id, binding_epoch, result),
        TaskResult::BtwResponse {
            agent_id,
            result,
            request_id,
        } => handle_btw_response(app, agent_id, result, request_id),
        TaskResult::InterjectQueued { .. } => vec![],
        TaskResult::RecapRequested {
            session_id,
            auto,
            error,
        } => {
            if let Some(error) = error {
                tracing::debug!(%error, "recap request failed");
                if !auto
                    && let Some(agent) = find_agent_by_session_id(&mut app.agents, &session_id.0)
                    && let Some(pending_id) = agent.pending_recap_entry.take()
                {
                    agent.scrollback.remove_entry(pending_id);
                    agent.show_toast(super::recap_unavailable_toast(
                        super::scrollback_has_user_messages(&agent.scrollback),
                    ));
                }
            }
            vec![]
        }
        TaskResult::InterjectFailed {
            agent_id,
            error,
            text,
            blocks,
        } => {
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                let id = agent.session.next_queue_id;
                agent.session.next_queue_id += 1;
                agent
                    .session
                    .pending_prompts
                    .push_front(crate::app::agent::QueuedPrompt {
                        wire_blocks: blocks,
                        ..crate::app::agent::QueuedPrompt::plain(
                            id,
                            text,
                            crate::app::agent::QueueEntryKind::Prompt,
                        )
                    });
                agent.show_toast(&format!("Interjection failed. Requeued: {error}"));
            }
            vec![]
        }
        TaskResult::AvailableCommandsRefreshed { agent_id, commands } => {
            if !commands.is_empty()
                && let Some(agent) = app.agents.get_mut(&agent_id)
            {
                agent.session.available_commands = commands;
                agent.prompt.disarm_unknown_slash();
                agent.session.available_commands_generation += 1;
                super::super::acp_handler::refresh_workflow_run_capabilities(agent);
            }
            vec![]
        }
        TaskResult::StatusLineCommandFinished { id, outcome } => {
            app.on_status_line_command_finished(id, outcome);
            vec![]
        }
        TaskResult::AuthCopyFeedbackTimeout { generation } => {
            if generation == app.auth_clipboard_feedback_generation {
                app.auth_clipboard_delivery = None;
            }
            vec![]
        }
        TaskResult::PaywallCheckTick => {
            let timed_out = app
                .paywall_check_started
                .is_some_and(|t| t.elapsed() >= PAYWALL_AUTO_CHECK_TIMEOUT);
            if !app.has_access() && !timed_out {
                vec![
                    Effect::CheckSubscription { verify: None },
                    Effect::SchedulePaywallCheck,
                ]
            } else {
                vec![]
            }
        }
        TaskResult::CheckSubscriptionComplete { verify, meta } => {
            handle_check_subscription_complete(app, verify, meta)
        }
        TaskResult::GateVerifyTimeout { generation } => handle_gate_verify_timeout(app, generation),
        TaskResult::CreditLimitRecheckComplete { agent_id, meta } => {
            handle_credit_limit_recheck_complete(app, agent_id, meta)
        }
        TaskResult::LogoutFailed { error } => {
            app.show_toast(&format!(
                "Could not sign out: {}",
                scrub_error_for_toast(&error)
            ));
            vec![]
        }
        TaskResult::LogoutComplete => {
            app.auth_code_input.reset();
            app.auth_show_raw_url = false;
            app.set_auth_state(AuthState::Pending { error: None });
            app.announcement_cta_impressions_logged.clear();
            app.gate = None;
            app.pending_gate_verification = None;
            app.last_subscription_check_at = None;
            app.login_method_id = None;
            ensure_login_method(app);
            app.auth_clipboard_delivery = None;
            let effects = dispatch_exit_session(app);
            app.welcome_prompt_focused = false;
            effects
        }
        TaskResult::DeepSearchResults {
            host,
            generation,
            results,
            seq,
        } => handle_deep_search_results(
            app,
            PickerRequest {
                host,
                generation,
                seq,
            },
            results,
        ),
        TaskResult::RewindPointsLoaded {
            agent_id,
            points,
            undo_available,
        } => handle_rewind_points_loaded(app, agent_id, points, undo_available),
        TaskResult::RewindPointsFailed { agent_id, error } => {
            let Some(agent) = app.agents.get_mut(&agent_id) else {
                return vec![];
            };
            // The draft /rewind took out of the prompt goes back into it.
            if let Some(draft) = agent.rewind_state.take().and_then(|s| s.stashed_draft) {
                agent.prompt.restore(draft);
            }
            app.show_toast(&format!("Undo failed: {error}"));
            vec![]
        }
        TaskResult::RewindExecuteComplete { agent_id, response } => {
            dispatch_rewind_success(app, agent_id, response)
        }
        TaskResult::RewindExecuteFailed { agent_id, error } => {
            handle_rewind_execute_failed(app, agent_id, error)
        }
        TaskResult::RewindUndoComplete {
            agent_id,
            run,
            response,
        } => handle_rewind_undo_complete(app, agent_id, run, response),
        TaskResult::RewindUndoFailed { agent_id, error } => {
            handle_rewind_execute_failed(app, agent_id, error)
        }
        TaskResult::SuggestionDebounceExpired {
            agent_id,
            generation,
        } => handle_suggestion_debounce_expired(app, agent_id, generation),
        TaskResult::PluginCtaDebounceExpired {
            agent_id,
            generation,
        } => handle_plugin_cta_debounce_expired(app, agent_id, generation),
        TaskResult::ShellSuggestionsLoaded {
            agent_id,
            response,
            request_text,
            request_cursor,
        } => {
            let Some(agent) = app.agents.get_mut(&agent_id) else {
                return vec![];
            };
            if agent.prompt_input_mode != crate::app::agent_view::PromptInputMode::Bash {
                return vec![];
            }
            let generation = response.generation;
            agent
                .prompt
                .suggestions
                .on_suggestions_loaded(response, &request_text, request_cursor);
            let text = agent.prompt.text().to_owned();
            agent.prompt.suggestions.set_last_request_text(&text);
            let mark = agent.pending_effects.len();
            if agent.prompt.suggestions.take_pending_tab(generation) {
                agent.shell_completion_tab();
            }
            agent.pending_effects.split_off(mark)
        }
        TaskResult::PromptSuggestionLoaded {
            agent_id,
            suggestion,
            generation,
        } => {
            if let Some(agent) = app.agents.get_mut(&agent_id) {
                agent
                    .prompt
                    .prompt_suggestion
                    .on_loaded(suggestion, generation);
                agent.refresh_prompt_suggestion_gate();
                agent.log_prompt_suggestion_shown_if_visible();
            }
            vec![]
        }
        TaskResult::ModelsRefreshed { force, success } => {
            if force {
                app.show_toast(if success {
                    "Model list refreshed. Use /model to choose."
                } else {
                    "Could not refresh models. Keeping the current list."
                });
            } else if !success {
                tracing::warn!("model catalog revalidation failed");
            }
            vec![]
        }
        TaskResult::PresetSaved { slot, result } => {
            match result {
                Ok(()) => app.show_toast(&format!("Saved preset {slot}.")),
                Err(e) => app.show_toast(&format!(
                    "Could not save preset {slot}: {}",
                    save_error_for_toast(&e.acknowledge())
                )),
            }
            vec![]
        }
        TaskResult::SettingWritten { key, edit, result } => {
            let Some(mut saves) = app.setting_saves.remove(key) else {
                tracing::error!(%key, "setting write result without a pending save");
                return vec![];
            };
            saves.pending[edit - saves.first].result = Some(result);
            let mut effects = vec![];
            while let Some(result) = saves
                .pending
                .front_mut()
                .and_then(|edit| edit.result.take())
            {
                let Some(edit) = saves.pending.pop_front() else {
                    break;
                };
                saves.first += 1;
                match result {
                    Ok(()) => saves.confirmed_live = Some(edit.after),
                    Err(error) => {
                        let confirmed = saves.confirmed_live.get_or_insert(edit.before);
                        let failed = if saves.pending.is_empty() {
                            TaskResult::SettingPersistFailed {
                                key,
                                rollback_value: confirmed.clone(),
                                error: error.acknowledge(),
                            }
                        } else {
                            TaskResult::SettingPersistFailedBestEffort { key, error }
                        };
                        effects.extend(dispatch_task_result(failed, app));
                    }
                }
            }
            if !saves.pending.is_empty() {
                app.setting_saves.insert(key, saves);
            }
            effects
        }
        TaskResult::SettingPersisted { key, value } => {
            tracing::trace!(target: "settings", ?key, ?value, "setting persisted");
            vec![]
        }
        TaskResult::SettingPersistFailed {
            key,
            rollback_value,
            error,
        } => {
            let rollback_effects = apply_setting_rollback(app, key, &rollback_value);
            tracing::warn!(target: "settings", ?key, ?rollback_value, %error, "setting persist failed; rolled back");
            let scrubbed = save_error_for_toast(&error);
            app.show_toast(&format!("\u{2717} Could not save {key}: {scrubbed}"));
            rollback_effects
        }
        TaskResult::AgentsModalConfigWritten {
            agent_id,
            write,
            result,
        } => {
            // Shown below (modal message or toast) in this same handler.
            let result = result.map_err(crate::config_write_queue::WriteFailure::acknowledge);
            let modal = agent_id
                .and_then(|id| app.agents.get_mut(&id))
                .and_then(|agent| agent.agents_modal.as_mut())
                .filter(|state| crate::views::agents_modal::awaits_config_write(state, &write));
            match (modal, result) {
                (Some(state), result) => {
                    crate::views::agents_modal::finish_config_write(state, &write, result);
                }
                // The modal that asked is gone (closed, or reopened with a write
                // of its own): a success needs no word, a failure does.
                (None, Ok(())) => {}
                (None, Err(e)) => {
                    let scrubbed = save_error_for_toast(&e);
                    app.show_toast(&format!(
                        "\u{2717} Could not save agent setting: {scrubbed}"
                    ));
                }
            }
            vec![]
        }
        TaskResult::ComputerControl { report_to, result } => {
            deliver_config_result(app, report_to, result);
            vec![]
        }
        TaskResult::ProviderConfigWritten {
            report_to,
            result,
            offer,
        } => {
            deliver_config_result(app, report_to, result);
            offer
                .map(|id| Effect::OfferProviderModels { id, report_to })
                .into_iter()
                .collect()
        }
        TaskResult::PermissionModeRefused {
            session_id: _,
            rollback,
            before,
            error,
        } => {
            let effects = super::modes::settle_failed_permission_change(app, rollback, before);
            let scrubbed = scrub_error_for_toast(&error);
            app.show_toast(&format!("\u{2717} Permission mode not changed: {scrubbed}"));
            effects
        }
        TaskResult::PermissionModeSaveFailed {
            rollback,
            before,
            error,
        } => {
            let error = error.acknowledge();
            tracing::warn!(target: "settings", rollback, %error, "permission mode not saved; rolled back");
            let effects = super::modes::settle_failed_permission_change(app, rollback, before);
            let scrubbed = save_error_for_toast(&error);
            app.show_toast(&format!(
                "\u{2717} Could not save permission_mode: {scrubbed}"
            ));
            effects
        }
        TaskResult::PermissionModeResolved {
            tab,
            canonical,
            request,
            loosening,
            tab_waits,
            result,
        } => {
            use crate::app::actions::PermissionModeResult as R;
            crate::app::actions::ModeSaves::lock(&app.confirmed_modes.saves()).settle(request);
            // The session and window can confirm independently when a default write fails.
            enum Settle<'a> {
                Confirm(Option<&'a str>),
                Abandon(Option<String>),
                KeepTighter(String),
                RollBack,
                Superseded,
            }
            let settle = match (&result, tab_waits) {
                (R::Saved { .. }, _) => Settle::Confirm(None),
                (R::SessionOnly { error }, _) => Settle::Confirm(Some(&error.message)),
                // A later change on the tab was asked first; this one did nothing, so says nothing.
                (R::Superseded, _) => Settle::Superseded,
                (R::SaveFailed { error, .. }, true) => {
                    Settle::Abandon(Some(format!("could not save it: {}", error.message)))
                }
                (R::NotNotified { error, .. }, true) => {
                    Settle::Abandon(Some(format!("the session was not told: {}", error.message)))
                }
                (R::Refused { error, .. }, true) => Settle::Abandon(Some(error.clone())),
                (R::NotSavedOldLeader { .. }, true) => Settle::Abandon(None),
                (R::SaveFailed { error, .. }, false) => Settle::KeepTighter(format!(
                    "applied, but not saved as the default: {}",
                    error.message
                )),
                (R::NotNotified { error, .. }, false) => Settle::KeepTighter(format!(
                    "shown, but the session was not told: {}",
                    error.message
                )),
                (R::Refused { .. } | R::NotSavedOldLeader { .. }, false) => Settle::RollBack,
                // Only an uncounted pre-session save ends this way; were one counted, it would still settle as failed.
                (R::BestEffortSaveFailed { .. }, _) => Settle::RollBack,
            };
            let tracking = app.confirmed_modes.tracking();
            let mut restores = vec![];
            let mut effects = vec![];
            let mut forward = matches!(result, R::Saved { .. });
            match settle {
                Settle::Confirm(save_error) => {
                    // A superseded loosening applies nothing and confirms nothing.
                    let window = if loosening {
                        let (window, settle_effects) = super::modes::apply_confirmed_loosening(
                            app, tab, request, canonical, save_error,
                        );
                        effects = settle_effects;
                        window
                    } else {
                        Some(true)
                    };
                    if tracking {
                        restores = match window {
                            Some(window) => app.confirmed_modes.confirm(tab, canonical, window),
                            None => app.confirmed_modes.abandon(),
                        };
                    }
                }
                Settle::Superseded => {
                    super::modes::settle_pending_loosening(app, tab, request);
                    if tracking {
                        restores = app.confirmed_modes.abandon();
                    }
                }
                Settle::Abandon(why) => {
                    super::modes::settle_pending_loosening(app, tab, request);
                    if tracking {
                        restores = app.confirmed_modes.abandon();
                    }
                    match why {
                        Some(why) => {
                            let scrubbed = save_error_for_toast(&why);
                            app.show_toast(&format!(
                                "\u{2717} Permission mode not changed: {scrubbed}"
                            ));
                        }
                        None if !app.out_of_date_leader_mode_notice_shown => {
                            app.out_of_date_leader_mode_notice_shown = true;
                            app.show_toast(OUT_OF_DATE_LEADER_MODE_NOTICE);
                        }
                        None => {}
                    }
                }
                Settle::KeepTighter(why) => {
                    tracing::warn!(target: "settings", canonical, %why, "permission mode kept");
                    // A waiting window part (the tab tightened, the default loosened) is dropped, not applied.
                    if loosening {
                        super::modes::settle_pending_loosening(app, tab, request);
                    }
                    if tracking {
                        restores = app.confirmed_modes.confirm(tab, canonical, !loosening);
                    }
                    let scrubbed = save_error_for_toast(&why);
                    app.show_toast(&format!("\u{26A0} Permission mode {canonical} {scrubbed}"));
                }
                Settle::RollBack => {
                    if loosening {
                        super::modes::settle_pending_loosening(app, tab, request);
                    }
                    if matches!(result, R::BestEffortSaveFailed { .. }) && tracking {
                        restores = app.confirmed_modes.settle(tab, canonical, false);
                    }
                    // A refusal's own arm settles it through `settle_failed_permission_change`.
                    forward = true;
                }
            }
            for (mode, snapshot) in restores {
                effects.extend(super::modes::roll_back_permission_mode(app, mode, snapshot));
            }
            if forward {
                effects.extend(dispatch_task_result(result.into_task_result(), app));
            } else if let R::SaveFailed { error, .. }
            | R::NotNotified { error, .. }
            | R::SessionOnly { error } = result
            {
                error.acknowledge();
            }
            effects
        }
        TaskResult::PermissionModeNotSavedOldLeader { rollback, before } => {
            let effects = super::modes::settle_failed_permission_change(app, rollback, before);
            if !app.out_of_date_leader_mode_notice_shown {
                app.out_of_date_leader_mode_notice_shown = true;
                app.show_toast(OUT_OF_DATE_LEADER_MODE_NOTICE);
            }
            effects
        }
        TaskResult::SessionModeChangeFailed { session_id, error } => {
            if let Some(agent) = find_agent_by_session_id(&mut app.agents, &session_id.0) {
                agent.plan_mode_pending = None;
            }
            super::settings::ui::refresh_open_settings_modals(app);
            let scrubbed = scrub_error_for_toast(&error);
            app.show_toast(&format!("\u{2717} Mode not changed: {scrubbed}"));
            vec![]
        }
        TaskResult::SettingPersistFailedBestEffort { key, error } => {
            let error = error.acknowledge();
            tracing::warn!(
                target: "settings",
                ?key, %error,
                "setting persist failed (best-effort); in-memory state stays at optimistic value",
            );
            let scrubbed = save_error_for_toast(&error);
            app.show_toast(&format!("\u{2717} Could not save {key}: {scrubbed}"));
            vec![]
        }
    }
}

/// Shown once per window when the shared leader is older than `fuigo/session/owner_check` (the change rolls back).
pub(super) const OUT_OF_DATE_LEADER_MODE_NOTICE: &str = "Permission mode not changed: the shared leader is out of date. \
     Run `fuigo leader kill`, or restart the leader.";
/// A `/feedback` outcome whose tab closed before the send finished goes to the tab the user is on (P152).
fn feedback_outcome_on_active_tab(app: &mut AppView, message: String) {
    if let Some(agent) = get_active_agent_mut(app) {
        agent
            .scrollback
            .push_block(crate::scrollback::block::RenderBlock::system(message));
    }
}

/// The line for a failed session delete: one "Couldn't delete session:" prefix whatever the reason already starts with.
pub(crate) fn delete_failed_text(reason: &str) -> String {
    const PREFIX: &str = "couldn't delete session:";
    let reason = reason.trim();
    let reason = match reason.get(..PREFIX.len()) {
        Some(head) if head.eq_ignore_ascii_case(PREFIX) => reason[PREFIX.len()..].trim_start(),
        _ => reason,
    };
    format!("Couldn't delete session: {reason}")
}
