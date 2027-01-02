use std::collections::hash_map::Entry;
use std::path::PathBuf;
use std::sync::Arc;

use agent_client_protocol as acp;
use fuigo_acp_lib::AcpClientMessage;

use super::actions::Effect;
use fuigo_shell::extensions::notification::{
    SessionNotification, SessionUpdate as FuigoSessionUpdate, is_reauthable_failure,
};
use fuigo_shell::tools::todo::todo_item_from_plan_entry;
use fuigo_tools::notification::ScheduledTaskRemovedReason;
use fuigo_workspace::permission::bash_command_splitting::BashCommandHighlights;

use crate::acp::meta::NotificationMeta;
use crate::acp::tracker::AcpUpdateTracker;
use crate::acp::tracker::TurnActivity;
use crate::app::agent::{
    AgentId, AgentSession, AgentState, BgTaskState, BgTaskStatus, GoalDisplayPhase,
    GoalDisplayState, GoalDisplayStatus,
};
use crate::notifications::{NotificationEvent, NotificationEventKind};
use crate::scrollback::block::RenderBlock;
use crate::scrollback::blocks::SessionEvent;
use crate::views::permission_view::{
    McpScope, McpScopeState, PermissionFocus, PermissionViewState, SubagentInfo,
};
use crate::views::plan_approval_view::PlanReviewSource;

use super::agent_view::{AgentPane, AgentView, InputMode};
use super::app_view::{ActiveView, AppView};

mod background;
mod follow_ups;
mod interactions;
mod mcp;
mod permissions;
mod prompt_origin;
mod queue;
mod routing;
mod session_notification;
mod settings;
mod subagent_activity;
mod subagent_lifecycle;
mod workflow_ingest;

pub(super) use permissions::screen_question;
#[cfg(test)]
use permissions::{
    MCP_ARGS_MAX_LINE_CHARS, MCP_ARGS_MAX_LINES, build_permission_display, enqueue_permission,
    existing_contents_lines, mcp_args_lines,
};
use permissions::{
    apply_recap_block, handle_permission_request, should_drop_duplicate_auto_recap,
    should_drop_late_auto_recap,
};

use routing::{
    SessionMatch, find_session_match, interaction_target_agent, is_matched_agent_active,
    mcp_target_agent, resolve_notif_agent, resolve_target_view,
};

use prompt_origin::{finish_wake_turn, viewer_turn_anchor};
pub(crate) use prompt_origin::{
    is_scheduler_fired_prompt, is_server_initiated_prompt, is_wake_prompt,
    should_adopt_running_prompt,
};

pub(crate) use subagent_activity::finalize_killed_subagent;
use subagent_activity::{subagent_activity_label, sync_subagent_activity};
use subagent_lifecycle::{
    LifecycleDelivery, LifecycleOrigin, classify_subagent_lifecycle, gate_subagent_lifecycle,
    redispatched_subagent_finish, take_deferred_subagent_finish,
};

use workflow_ingest::ingest_workflow_update;

pub(crate) use session_notification::apply_child_view_session_event;
#[cfg(test)]
pub(crate) use session_notification::apply_session_event_for_test;
pub(crate) use session_notification::drop_unexpected_replay;
use session_notification::{
    advance_reconnect_cursor, confirm_context_used, detect_plan_mode_change,
    handle_session_notification, handle_session_notification_with_origin,
};

pub(crate) use queue::PendingRunningAdoption;
use queue::{handle_prompt_complete, handle_queue_changed};

use background::{
    derive_child_cwd, handle_git_head_changed, handle_monitor_event, handle_scheduled_task_created,
    handle_scheduled_task_deleted, handle_scheduled_task_fired,
    handle_scheduled_task_inject_prompt, handle_task_backgrounded, handle_task_completed,
    route_bg_task_stdout,
};
use follow_ups::handle_follow_ups;
pub(crate) use interactions::handle_ask_user_question;
pub(crate) use interactions::release_parked_plan_requests;
use interactions::{handle_exit_plan_mode, handle_mcp_elicit};
use mcp::{
    handle_mcp_elicit_complete, handle_mcp_init_progress, handle_mcp_server_status,
    handle_mcp_servers_updated, handle_mcp_tools_changed, push_server_status_enabled,
};
use settings::{
    handle_announcements_update, handle_models_update, handle_sessions_changed,
    handle_settings_update,
};

#[cfg(test)]
#[allow(unused_imports)]
use background::*;
#[cfg(test)]
#[allow(unused_imports)]
use follow_ups::*;
#[cfg(test)]
#[allow(unused_imports)]
use interactions::*;
#[cfg(test)]
#[allow(unused_imports)]
use mcp::*;
#[cfg(test)]
#[allow(unused_imports)]
use prompt_origin::*;
#[cfg(test)]
#[allow(unused_imports)]
use queue::*;
#[cfg(test)]
#[allow(unused_imports)]
use routing::*;
#[cfg(test)]
#[allow(unused_imports)]
use session_notification::*;
#[cfg(test)]
#[allow(unused_imports)]
use settings::*;
#[cfg(test)]
#[allow(unused_imports)]
use subagent_activity::*;
#[cfg(test)]
#[allow(unused_imports)]
use workflow_ingest::*;

fn is_replay_bash_execute(update: &acp::SessionUpdate) -> bool {
    let acp::SessionUpdate::ToolCall(tc) = update else {
        return false;
    };
    tc.meta
        .as_ref()
        .and_then(|m| m.get("bash_mode"))
        .and_then(|v| v.as_bool())
        == Some(true)
}

pub(crate) fn handle(msg: AcpClientMessage, app: &mut AppView) -> bool {
    let state_changed = match msg {
        AcpClientMessage::ExtNotification(ext)
            if ext.request.method.as_ref() == crate::acp::leader_bridge::BUFFERED_LOAD_UPDATE =>
        {
            let _ = ext.response_tx.send(Ok(()));
            crate::acp::leader_bridge::decode_buffered_load_update(ext.request.params.get())
                .is_some_and(|update| stage_load_update(update, app, true))
        }
        msg if app
            .agents
            .values()
            .any(|agent| !agent.buffered_load_updates.is_empty()) =>
        {
            stage_load_update(msg, app, false)
        }
        msg => handle_inner(msg, app),
    };
    // F5-P: an owed folder-trust reload starts once this view is idle (R3); the event loop runs the close.
    let reload = crate::app::folder_trust_reload::poll(app);
    let reload_started = !reload.is_empty();
    app.pending_effects.extend(reload);
    let flushed = app.flush_image_notices_if_root();
    state_changed || flushed || reload_started
}

pub(crate) fn flush_buffered_load_updates(app: &mut AppView, id: AgentId) {
    if let Some(agent) = app.agents.get_mut(&id)
        && !agent.session.loading_replay
    {
        let updates = std::mem::take(&mut agent.buffered_load_updates);
        if agent.session.session_id.is_some() {
            for update in updates {
                handle_inner(update, app);
            }
        }
    }
}

fn stage_load_update(msg: AcpClientMessage, app: &mut AppView, buffered: bool) -> bool {
    let session_id = match &msg {
        AcpClientMessage::SessionNotification(args) => {
            if args.request.meta.as_ref().is_some_and(|meta| {
                meta.contains_key("fuigo/leaderClientId")
                    || meta.get("isReplay").and_then(serde_json::Value::as_bool) == Some(true)
            }) {
                return handle_inner(msg, app);
            }
            args.request.session_id.clone()
        }
        AcpClientMessage::ExtNotification(args)
            if crate::acp::is_session_update_ext_method(args.request.method.as_ref()) =>
        {
            #[derive(serde::Deserialize)]
            struct Envelope {
                #[serde(rename = "sessionId")]
                session_id: acp::SessionId,
                #[serde(rename = "_meta")]
                meta: Option<acp::Meta>,
            }
            let Ok(envelope) = serde_json::from_str::<Envelope>(args.request.params.get()) else {
                return handle_inner(msg, app);
            };
            if envelope.meta.is_some_and(|meta| {
                meta.contains_key("fuigo/leaderClientId")
                    || meta.get("isReplay").and_then(serde_json::Value::as_bool) == Some(true)
            }) {
                return handle_inner(msg, app);
            }
            envelope.session_id
        }
        _ => return handle_inner(msg, app),
    };
    if let Some(SessionMatch::Root(id)) = find_session_match(app, &session_id)
        && let Some(agent) = app.agents.get_mut(&id)
        && agent.session.session_id.as_ref() == Some(&session_id)
        && agent.session.loading_replay
        && (buffered || !agent.buffered_load_updates.is_empty())
    {
        agent.buffered_load_updates.push(msg);
        return false;
    }
    handle_inner(msg, app)
}

fn handle_inner(msg: AcpClientMessage, app: &mut AppView) -> bool {
    match msg {
        AcpClientMessage::SessionNotification(notif) => {
            // Retry-status mirrors carry no eventId or output for the pager, which renders `retry_state` itself
            if fuigo_shell::extensions::notification::is_retry_status_update(&notif.request.update)
            {
                notif.response_tx.send(Ok(())).ok();
                return false;
            }
            let mut meta = NotificationMeta::from_json(notif.request.meta.as_ref());

            let affected = match find_session_match(app, &notif.request.session_id) {
                Some(SessionMatch::Root(id)) => {
                    let mut is_active = is_matched_agent_active(app, id);
                    // P29-B: a live peer message for the hidden home session (welcome screen up, no turn run yet).
                    let peer_delivery_to_home = !meta.is_replay
                        && app.home_session_agent == Some(id)
                        && meta
                            .prompt_id
                            .as_deref()
                            .is_some_and(|p| p.starts_with("peer-message-"));
                    let agent = app
                        .agents
                        .get_mut(&id)
                        .expect("find_session_match returned an existing AgentId");

                    let stashed_adoption = !agent.session.loading_replay
                        && meta.prompt_id.as_deref().is_some_and(|pid| {
                            app.pending_running_adoptions
                                .get(&id)
                                .is_some_and(|pending| {
                                    pending
                                        .iter()
                                        .any(|p| p.prompt_id == pid && p.matches_view(agent))
                                })
                        });

                    let dedup_drop = !meta.is_replay
                        && meta.event_seq.is_some_and(|seq| {
                            agent.last_applied_event_seq.is_some_and(|last| seq <= last)
                        });
                    if let Some(seq) = meta.event_seq
                        && !meta.is_replay
                        && !dedup_drop
                    {
                        agent.last_applied_event_seq = Some(seq);
                    }

                    if drop_unexpected_replay(
                        agent,
                        &meta,
                        notif.request.session_id.0.as_ref(),
                        "session/update",
                    ) {
                        notif.response_tx.send(Ok(())).ok();
                        return false;
                    }

                    if !dedup_drop
                        && !meta.is_replay
                        && let Some(notif_pid) = meta.prompt_id.as_deref()
                        && agent.session.current_prompt_id.as_deref() != Some(notif_pid)
                        && !is_server_initiated_prompt(notif_pid)
                        && !stashed_adoption
                    {
                        agent.attached_as_viewer = !agent.is_self_originated_prompt(notif_pid);
                    }

                    if !dedup_drop {
                        if let Some(tokens) = meta.total_tokens {
                            confirm_context_used(agent, tokens);
                        }
                        if let Some(ts) = meta.turn_start_ms {
                            agent.turn_start_ms = Some(ts);
                            agent.turn_start_ms_prompt = meta.prompt_id.clone();
                        }
                    }

                    let mut plan_mode_modal_refresh_needed = false;
                    let mut workflows_modal_refresh = false;

                    let mutated = if dedup_drop {
                        tracing::debug!(
                            session_id = notif.request.session_id.0.as_ref(),
                            event_seq = meta.event_seq,
                            last_applied = agent.last_applied_event_seq,
                            is_replay = meta.is_replay,
                            "load-race: session/update DROPPED by dedup highwater (event_seq <= last_applied)"
                        );
                        false
                    } else if let acp::SessionUpdate::Plan(plan) = notif.request.update {
                        let items: Vec<_> = plan
                            .entries
                            .into_iter()
                            .map(todo_item_from_plan_entry)
                            .collect();
                        agent.todo.update_todos(items);
                        agent.mark_reload_todo_update();
                        advance_reconnect_cursor(agent, &mut meta);
                        !meta.is_replay && !agent.session.loading_replay
                    } else if let acp::SessionUpdate::ToolCallUpdate(ref tcu) = notif.request.update
                        && route_bg_task_stdout(tcu, &mut agent.session)
                    {
                        advance_reconnect_cursor(agent, &mut meta);
                        !meta.is_replay && !agent.session.loading_replay
                    } else if !meta.is_replay
                        && let Some(notif_pid) = meta.prompt_id.as_ref()
                        && agent.session.current_prompt_id.as_ref() != Some(notif_pid)
                        && stashed_adoption
                    {
                        if agent.pending_adoption_updates.len()
                            < super::agent_view::MAX_PENDING_ADOPTION_UPDATES
                        {
                            tracing::debug!(
                                target: "qtrace",
                                pid = std::process::id(),
                                event = "adoption_update_buffered",
                                prompt_id = %notif_pid,
                                "buffering session/update for the stashed pending adoption",
                            );
                            agent.pending_adoption_updates.push((
                                notif_pid.clone(),
                                notif.request.update,
                                meta.clone(),
                            ));
                        } else {
                            tracing::debug!(
                                prompt_id = %notif_pid,
                                "pending-adoption buffer full; dropping update (kept prefix)",
                            );
                            // A dropped chunk was still seen: speech must not start mid-reply at the next one.
                            if matches!(
                                notif.request.update,
                                acp::SessionUpdate::AgentMessageChunk(_)
                            ) {
                                agent.session.tracker.note_assistant_text(
                                    notif_pid,
                                    agent.session.current_prompt_id.as_deref(),
                                );
                            }
                        }
                        false
                    } else if !meta.is_replay
                        && let Some(notif_pid) = meta.prompt_id.as_ref()
                        && agent.session.current_prompt_id.as_ref() != Some(notif_pid)
                        && !((agent.session.current_prompt_id.is_none()
                            || agent
                                .session
                                .current_prompt_id
                                .as_deref()
                                .is_some_and(is_server_initiated_prompt))
                            && is_server_initiated_prompt(notif_pid))
                        && !agent.attached_as_viewer
                    {
                        tracing::debug!(
                            session_id = notif.request.session_id.0.as_ref(),
                            notif_prompt_id = meta.prompt_id.as_deref(),
                            current_prompt_id = agent.session.current_prompt_id.as_deref(),
                            attached_as_viewer = agent.attached_as_viewer,
                            loading_replay = agent.session.loading_replay,
                            "load-race: session/update DROPPED by promptId-mismatch gate on a non-viewer (stale/rewound-turn guard)"
                        );
                        if matches!(
                            notif.request.update,
                            acp::SessionUpdate::AgentMessageChunk(_)
                        ) {
                            agent.session.tracker.note_assistant_text(
                                notif_pid,
                                agent.session.current_prompt_id.as_deref(),
                            );
                        }
                        !agent.session.loading_replay
                    } else {
                        if let Some(notif_pid) = meta.prompt_id.as_ref()
                            && agent.session.current_prompt_id.as_ref() != Some(notif_pid)
                            && agent.attached_as_viewer
                        {
                            agent.session.current_prompt_id = Some(notif_pid.clone());
                            agent.clear_follow_ups();
                            agent.flush_pending_follow_ups(notif_pid);
                        }
                        if !meta.is_replay
                            && let Some(notif_pid) = meta.prompt_id.as_deref()
                            && is_wake_prompt(notif_pid)
                        {
                            agent.note_streaming_wake_turn(notif_pid);
                        }

                        plan_mode_modal_refresh_needed |=
                            detect_plan_mode_change(&notif.request.update, agent);

                        let had_activity_before = agent.session.tracker.activity().is_some();
                        let update = notif.request.update;
                        if app.speaker.enabled()
                            && matches!(update, acp::SessionUpdate::AgentMessageChunk(_))
                            && let Some(prompt) = agent.session.current_prompt_id.as_deref()
                            && meta.prompt_id.as_deref().is_none_or(|pid| pid == prompt)
                        {
                            if app.active_view == super::app_view::ActiveView::Agent(id)
                                && !app.voice_state.listening()
                                && !app.voice_state.pending_cold_start()
                                && !meta.is_replay
                                && !agent.session.loading_replay
                                && !agent.attached_as_viewer
                                && agent.active_subagent.is_none()
                                && agent.session.state.is_turn_running()
                                && !is_server_initiated_prompt(prompt)
                            {
                                // Admit, do not mute: only the chunk that starts the turn's text can open speech.
                                let first = !agent.session.tracker.assistant_text_started(prompt);
                                app.speaker
                                    .receive(id, prompt, first, &update, &app.voice_config);
                            } else {
                                app.speaker.mute(id, prompt);
                            }
                        }
                        let (is_visible_kind, is_bash) = if meta.is_replay {
                            (
                                crate::acp::tracker::is_agent_output_update(&update),
                                is_replay_bash_execute(&update),
                            )
                        } else {
                            (false, false)
                        };
                        let user_echo = matches!(update, acp::SessionUpdate::UserMessageChunk(_));
                        // A send-now'd queue row is painted optimistically at dispatch; the
                        // shell's live echo for the same text would paint it a second time.
                        let swallow_send_now_echo = user_echo
                            && !meta.is_replay
                            && user_message_text(&update).is_some_and(|text| {
                                agent.take_send_now_user_echo(text, meta.prompt_id.as_deref())
                            });
                        let changed = if swallow_send_now_echo {
                            false
                        } else {
                            agent
                                .session
                                .handle_update(update, &meta, &mut agent.scrollback)
                        };
                        if let Some(pid) = meta.prompt_id.as_ref() {
                            // It ran, so its text is not for the prompt box
                            agent.queue_take_backs.retain(|row| row.id != *pid);
                        }
                        if meta.is_replay
                            && let Some(pid) = meta.prompt_id.as_ref()
                        {
                            if is_visible_kind && changed {
                                agent.replayed_visible_prompts.insert(pid.clone());
                            }
                            if is_bash {
                                agent.replayed_bash_prompts.insert(pid.clone());
                            }
                        }
                        if !user_echo
                            && !meta.is_replay
                            && !agent.session.loading_replay
                            && meta.prompt_id.as_deref()
                                == agent.session.current_prompt_id.as_deref()
                        {
                            agent.front_message_committed = true;
                        }
                        if !had_activity_before && agent.session.tracker.activity().is_some() {
                            note_first_turn_activity(agent);
                        }

                        if let Some(commands) = agent.session.tracker.take_pending_acp_commands() {
                            let workflows_changed = workflow_commands(&commands)
                                != workflow_commands(&agent.session.available_commands);
                            agent.session.available_commands = commands;
                            agent.prompt.disarm_unknown_slash();
                            agent.session.available_commands_generation += 1;
                            refresh_workflow_run_capabilities(agent);
                            workflows_modal_refresh =
                                workflows_changed && agent.extensions_modal.is_some();
                        }
                        if let Some(tools) = agent.session.tracker.take_pending_acp_tools() {
                            agent.session.available_tools = Some(tools.into_iter().collect());
                        }
                        for entry_id in agent.session.tracker.take_pending_edit_hl() {
                            agent.submit_edit_highlight(entry_id);
                        }

                        if agent.attached_as_viewer
                            && !meta.is_replay
                            && !agent.session.loading_replay
                            && agent
                                .session
                                .current_prompt_id
                                .as_deref()
                                .is_some_and(should_adopt_running_prompt)
                            && !matches!(agent.session.state, AgentState::TurnRunning)
                        {
                            agent.session.state = AgentState::TurnRunning;
                            agent.turn_started_at = Some(viewer_turn_anchor(agent.turn_start_ms));
                        }

                        advance_reconnect_cursor(agent, &mut meta);

                        !meta.is_replay && !agent.session.loading_replay
                    };

                    if plan_mode_modal_refresh_needed {
                        crate::app::dispatch::refresh_open_settings_modals(app);
                    }
                    if workflows_modal_refresh {
                        queue_open_workflows_modal_refresh(app, id);
                    }
                    if peer_delivery_to_home {
                        crate::app::dispatch::reveal_home_session_for_peer_delivery(app, id);
                        is_active = is_matched_agent_active(app, id);
                    }

                    mutated && is_active
                }
                Some(SessionMatch::Child(parent_id)) => {
                    let is_active = is_matched_agent_active(app, parent_id);
                    let parent = app
                        .agents
                        .get_mut(&parent_id)
                        .expect("find_session_match returned an existing AgentId");
                    let child_key: &str = notif.request.session_id.0.as_ref();

                    let activity_label = {
                        let child_view = parent
                            .child_view_for_live_update_mut(child_key)
                            .expect("find_session_match returned an existing subagent_views key");
                        if let Some(tokens) = meta.total_tokens {
                            confirm_context_used(child_view, tokens);
                        }
                        if let Some(ts) = meta.turn_start_ms {
                            child_view.turn_start_ms = Some(ts);
                        }
                        child_view.session.handle_update(
                            notif.request.update,
                            &meta,
                            &mut child_view.scrollback,
                        );
                        for entry_id in child_view.session.tracker.take_pending_edit_hl() {
                            child_view.submit_edit_highlight(entry_id);
                        }
                        subagent_activity_label(child_view)
                    };

                    sync_subagent_activity(parent, child_key, activity_label);

                    is_active
                }
                None => {
                    tracing::debug!(
                        session_id = notif.request.session_id.0.as_ref(),
                        agent_count = app.agents.len(),
                        "load-race: session/update DROPPED — no agent matches session_id (view not loaded yet?)"
                    );
                    false
                }
            };
            notif.response_tx.send(Ok(())).ok();
            affected
        }
        AcpClientMessage::RequestPermission(perm) => handle_permission_request(perm, app),
        AcpClientMessage::ExtNotification(ext) => {
            let affected = handle_ext_notification(&ext.request, app);
            ext.response_tx.send(Ok(())).ok();
            affected
        }
        AcpClientMessage::ExtMethod(ext) => handle_ext_method(ext, app),
        AcpClientMessage::WaitForTerminalExit(args) => {
            args.response_tx
                .send(Err(crate::acp::wait_for_exit_not_supported("pager")))
                .ok();
            false
        }
        _ => false,
    }
}

pub(super) fn note_first_turn_activity(agent: &mut AgentView) {
    agent.session.in_flight_prompt = None;

    if let Some(started) = agent.turn_started_at
        && agent.first_activity_logged_for != Some(started)
    {
        agent.first_activity_logged_for = Some(started);
        let activity_label = agent
            .session
            .tracker
            .activity()
            .map(|a| a.as_label())
            .unwrap_or("unknown");
        let ttfa_ms = started.elapsed().as_millis() as u64;
        let sid = agent.session.session_id.as_ref().map(|s| s.0.as_ref());
        crate::unified_log::info(
            "turn.first_activity",
            sid,
            Some(serde_json::json!({
                "ttfa_ms": ttfa_ms,
                "activity": activity_label,
            })),
        );
    }
}

fn workflow_commands(
    commands: &[acp::AvailableCommand],
) -> Vec<(&str, &str, Option<&str>, Option<&str>)> {
    commands
        .iter()
        .filter_map(|command| {
            let meta = command.meta.as_ref()?;
            let source = meta.get("workflowSource")?.as_str();
            Some((
                command.name.as_str(),
                command.description.as_str(),
                source,
                meta.get("workflowPath").and_then(serde_json::Value::as_str),
            ))
        })
        .collect()
}

pub(super) fn is_builtin_workflow_handle(
    commands: &[acp::AvailableCommand],
    display_name: &str,
) -> bool {
    let is_builtin = |command: &acp::AvailableCommand| {
        command.meta.as_ref().is_some_and(|meta| {
            meta.get("workflowSource")
                .and_then(serde_json::Value::as_str)
                == Some("builtin")
        })
    };
    if let Some(exact) = commands.iter().find(|command| command.name == display_name) {
        return is_builtin(exact);
    }
    commands.iter().any(|command| {
        is_builtin(command)
            && display_name
                .strip_prefix(command.name.as_str())
                .and_then(|suffix| suffix.strip_prefix('-'))
                .is_some_and(|ordinal| ordinal.parse::<u32>().is_ok_and(|n| n >= 2))
    })
}

pub(crate) fn refresh_workflow_run_capabilities(agent: &mut AgentView) {
    let management_available = agent
        .session
        .available_commands
        .iter()
        .any(|command| command.name == "workflow");
    for run in &mut agent.workflow_runs {
        run.management_available = management_available;
        run.builtin = is_builtin_workflow_handle(&agent.session.available_commands, &run.name);
    }
}

fn queue_open_workflows_modal_refresh(app: &mut AppView, agent_id: AgentId) {
    let Some(session_id) = app
        .agents
        .get(&agent_id)
        .and_then(|agent| agent.session.session_id.clone())
    else {
        return;
    };
    let already_pending = app.pending_effects.iter().any(|effect| {
        matches!(
            effect,
            Effect::FetchWorkflowsList {
                agent_id: pending_id,
                ..
            } if *pending_id == agent_id
        )
    });
    if !already_pending {
        app.pending_effects.push(Effect::FetchWorkflowsList {
            agent_id,
            session_id,
        });
    }
}

fn handle_ext_notification(notif: &acp::ExtNotification, app: &mut AppView) -> bool {
    if let Some(session_id) = crate::app::folder_trust_reload::reload_notification_session(notif) {
        return crate::app::folder_trust_reload::handle_reload_notification(app, &session_id);
    }
    let method = notif.method.as_ref();
    if crate::acp::is_session_update_ext_method(method) {
        return handle_session_notification(notif, app);
    }
    match method {
        "fuigo/follow_ups" => handle_follow_ups(notif, app),
        "fuigo/task_backgrounded" => handle_task_backgrounded(notif, app),
        "fuigo/task_completed" => handle_task_completed(notif, app),
        "fuigo/models/update" => handle_models_update(notif, app),
        "fuigo/settings/update" => handle_settings_update(notif, app),
        "fuigo/sessions/changed" => handle_sessions_changed(notif, app),
        "fuigo/queue/changed" => handle_queue_changed(notif, app),
        "fuigo/session/prompt_complete" => handle_prompt_complete(notif, app),
        "fuigo/session/interjection" => handle_interjection(notif, app),
        "fuigo/monitor_event" => handle_monitor_event(notif, app),
        "fuigo/scheduled_task_created" => handle_scheduled_task_created(notif, app),
        "fuigo/scheduled_task_fired" => handle_scheduled_task_fired(notif, app),
        "fuigo/scheduled_task_deleted" => handle_scheduled_task_deleted(notif, app),
        "fuigo/scheduled_task_inject_prompt" => handle_scheduled_task_inject_prompt(notif, app),
        "fuigo/announcements/update" => handle_announcements_update(notif, app),
        "fuigo/git_head_changed" => handle_git_head_changed(notif, app),
        // The decoder strips the ACP `_`; the prefixed arm is defence in depth for a method that reaches here unstripped
        "fuigo/leader/version_mismatch" | "_fuigo/leader/version_mismatch" => {
            handle_version_mismatch(notif, app)
        }
        "fuigo/relay/refused" => handle_relay_refused(notif, app),
        // P142: a one-off notice the shared-session leader's process printed to its log. The prefixed arm is defence in
        // depth, as for the version mismatch.
        "fuigo/leader/notice" | "_fuigo/leader/notice" => handle_leader_notice(notif, app),
        "fuigo/leader/promoted" => {
            let Ok(params) = serde_json::from_str::<serde_json::Value>(notif.params.get()) else {
                return false;
            };
            let Some(sid) = params["sessionId"].as_str() else {
                return false;
            };
            let Some((&id, _)) = app.agents.iter().find(|(_, agent)| {
                agent
                    .session
                    .session_id
                    .as_ref()
                    .is_some_and(|id| id.0.as_ref() == sid)
            }) else {
                return false;
            };
            if let Some((_, void)) = app.mode_change_bound.remove(&id) {
                void.store(u64::MAX, std::sync::atomic::Ordering::SeqCst);
            }
            if let Some(latest) = app.mode_change_latest.get(&id) {
                latest.store(0, std::sync::atomic::Ordering::SeqCst);
            }
            if let Some(agent) = app.agents.get_mut(&id) {
                agent.pending_permission_modes.clear();
                agent.mode_switch_banner = None;
            }
            crate::app::dispatch::apply_reported_permission_mode(
                app,
                id,
                Some(crate::app::actions::PermissionModeKind::Ask),
            );
            is_matched_agent_active(app, id)
        }
        "fuigo/relay/refusal_cleared" => {
            app.clear_relay_refusal();
            true
        }
        "fuigo/mcp/init_progress" => handle_mcp_init_progress(notif, app),
        "fuigo/mcp/tools_changed" | "fuigo/mcp_initialized" => handle_mcp_tools_changed(notif, app),
        "fuigo/mcp/server_status" if push_server_status_enabled() => {
            handle_mcp_server_status(notif, app)
        }
        "fuigo/mcp/elicit_complete" => handle_mcp_elicit_complete(notif, app),
        "fuigo/mcp/servers_updated" => handle_mcp_servers_updated(notif, app),
        _ => false,
    }
}

fn user_message_text(update: &acp::SessionUpdate) -> Option<&str> {
    let acp::SessionUpdate::UserMessageChunk(chunk) = update else {
        return None;
    };
    match &chunk.content {
        acp::ContentBlock::Text(text) => Some(text.text.as_str()),
        _ => None,
    }
}

fn handle_version_mismatch(notif: &acp::ExtNotification, app: &mut AppView) -> bool {
    let Some(banner) = crate::acp::version_mismatch_banner(notif.params.get()) else {
        tracing::warn!("ignoring fuigo/leader/version_mismatch without usable versions");
        return false;
    };
    app.show_toast(&banner);
    true
}

/// P142: show a notice from the leader's process (`params.message`) once, as a system note.
fn handle_leader_notice(notif: &acp::ExtNotification, app: &mut AppView) -> bool {
    let message = serde_json::from_str::<serde_json::Value>(notif.params.get())
        .ok()
        .and_then(|params| params.get("message")?.as_str().map(str::to_owned))
        .filter(|message| !message.trim().is_empty());
    let Some(message) = message else {
        tracing::warn!("ignoring fuigo/leader/notice without a message");
        return false;
    };
    app.note_leader_notice(message);
    true
}

/// P125: the agent or the leader refused a relay FluxRouter does not operate that no opt-in names. Show which relay,
/// why and how to trust it in every open session (and in sessions opened later), and a toast on the active view.
fn handle_relay_refused(notif: &acp::ExtNotification, app: &mut AppView) -> bool {
    let Some(refusal) = crate::acp::relay_refusal(notif.params.get()) else {
        tracing::warn!("ignoring fuigo/relay/refused without a message");
        return false;
    };
    match refusal.session_id {
        // A session's relay sync was refused: that session only.
        Some(session_id) => app.note_relay_sync_refusal(&session_id, refusal.text),
        // The leader refused its relay: every session.
        None => app.note_relay_refusal(refusal.text),
    }
    app.show_toast(&refusal.toast);
    true
}

fn handle_interjection(notif: &acp::ExtNotification, app: &mut AppView) -> bool {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(notif.params.get()) else {
        tracing::warn!("Failed to parse fuigo/session/interjection");
        return false;
    };
    let Some(session_id) = parsed.get("sessionId").and_then(|v| v.as_str()) else {
        return false;
    };
    let Some(text) = parsed.get("text").and_then(|v| v.as_str()) else {
        return false;
    };
    let interjection_id = parsed.get("interjectionId").and_then(|v| v.as_str());

    let sid = acp::SessionId::new(session_id.to_string());
    let Some(SessionMatch::Root(id)) = find_session_match(app, &sid) else {
        return false;
    };
    let is_active = is_matched_agent_active(app, id);
    let Some(agent) = app.agents.get_mut(&id) else {
        return false;
    };

    if let Some(iid) = interjection_id {
        // The running turn took this row, so its text is not for the prompt box
        agent.queue_take_backs.retain(|row| row.id != iid);
        if agent.self_interjection_ids.remove(iid) {
            return false;
        }
        if agent.is_self_originated_prompt(iid) {
            agent.pending_prompt_payloads.remove(iid);
        }
        // Only this window paints into the map, also for a row another window queued
        if let Some((entry_id, _)) = agent.send_now_painted_blocks.remove(iid) {
            agent.send_now_echo_pending.remove(iid);
            agent.clear_send_now_expectation();
            if let Some(index) = agent.scrollback.index_of_id(entry_id)
                && let Some(RenderBlock::UserPrompt(block)) = agent
                    .scrollback
                    .entry_mut(index)
                    .map(|entry| &mut entry.block)
            {
                block.is_interjection = true;
            }
            return false;
        }
    }

    agent
        .scrollback
        .push_block(RenderBlock::interjection_prompt(text));
    is_active
}

fn handle_ext_method(ext: fuigo_acp_lib::AcpArgs<acp::ExtRequest>, app: &mut AppView) -> bool {
    match ext.request.method.as_ref() {
        "fuigo/ask_user_question" => handle_ask_user_question(ext, app),
        "fuigo/exit_plan_mode" => handle_exit_plan_mode(ext, app),
        "fuigo/mcp/elicit" => handle_mcp_elicit(ext, app),
        unknown => {
            tracing::warn!("Unknown ext_method: {unknown}");
            ext.response_tx
                .send(Err(acp::Error::new(
                    -32601,
                    format!("Method not found: {unknown}"),
                )))
                .ok();
            false
        }
    }
}

#[cfg(test)]
mod tests;
