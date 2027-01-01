use super::*;
use fuigo_shell::sampling::error::format_rate_limited_user_message_with;
/// The one scrollback line a failed run of a NON-plugin hook gets; success gets none and a deny is already annotated by the shell.
/// A plugin hook's failure is a RUNTIME failure shown in the hooks chip only (see [`apply_hook_execution`]).
/// "ignored" is literal (fail-open); a config-tier source has no name worth showing, so its line names only the event.
pub(super) fn failed_hook_line(
    event_name: &str,
    run: &fuigo_shell::extensions::notification::HookRunEntryDto,
) -> Option<String> {
    use fuigo_hooks::config::HookDisplayName;
    use fuigo_shell::extensions::notification::HookRunStatusDto;
    let HookRunStatusDto::Failed {
        error,
        blocked: false,
        ..
    } = &run.status
    else {
        return None;
    };
    let subject = match fuigo_hooks::config::hook_display_label(&run.name) {
        HookDisplayName::Named(name) => format!("{event_name} hook ({name})"),
        HookDisplayName::Tier(_) => format!("{event_name} hook"),
    };
    let error = error.lines().next().unwrap_or("").trim();
    Some(if error.is_empty() {
        format!("{subject} failed, ignored")
    } else {
        format!("{subject} failed, ignored: {error}")
    })
}
/// Whether a hook run came from a plugin: plugin hook specs are named `plugin/<plugin>/...` by the shell's plugin adapter.
fn is_plugin_hook_run(run: &fuigo_shell::extensions::notification::HookRunEntryDto) -> bool {
    run.name.starts_with("plugin/")
}

/// Apply one `HookExecution` batch to a view (the root agent or a subagent's child view), live or replayed.
///
/// Success and skip leave no trace; a deny is left to the shell's own annotation (it stays inline). A non-blocking failure of
/// a user's own hook gets its one "failed, ignored" line (F045), since such a hook has no chip. A failure of a PLUGIN hook is a
/// RUNTIME failure and gets no line of its own: it is counted in the hooks chip, with the full error behind expand and in
/// `/hooks`, so a plugin that fails on every prompt cannot flood the transcript. A hook that cannot start at all (CONFIG
/// failure) never reaches here as a failure: the shell tells the user once. Plugin-origin runs (except denies) are shown as a badge: on their
/// tool call's row for `pre_tool_use` / `post_tool_use` / `post_tool_use_failure` (found by the batch's `tool_call_id`, never
/// by position), or on a lifecycle row of their own for every other event. A tool batch without a `tool_call_id` (an older
/// shell) gets no badge rather than a guessed row.
pub(crate) fn apply_hook_execution(
    session: &mut AgentSession,
    scrollback: &mut crate::scrollback::state::ScrollbackState,
    event_name: &str,
    tool_call_id: Option<&str>,
    runs: &[fuigo_shell::extensions::notification::HookRunEntryDto],
    plugins_ui_disabled: bool,
) -> bool {
    use crate::scrollback::blocks::tool::{HookPhase, HookRunEntry, HookRunStatus};
    use fuigo_shell::extensions::notification::HookRunStatusDto;
    if plugins_ui_disabled {
        return false;
    }
    let mut redraw = false;
    for line in runs
        .iter()
        .filter(|r| !is_plugin_hook_run(r))
        .filter_map(|r| failed_hook_line(event_name, r))
    {
        scrollback.push_block(RenderBlock::session_event(SessionEvent::HookOutcome {
            message: line,
        }));
        redraw = true;
    }
    let plugin_runs: Vec<HookRunEntry> = runs
        .iter()
        .filter(|r| is_plugin_hook_run(r))
        .filter_map(|r| {
            let status = match &r.status {
                HookRunStatusDto::Success { elapsed_ms } => HookRunStatus::Success {
                    elapsed: std::time::Duration::from_millis(*elapsed_ms),
                },
                HookRunStatusDto::Failed {
                    error,
                    elapsed_ms,
                    blocked: false,
                } => HookRunStatus::Failed {
                    error: error.clone(),
                    elapsed: std::time::Duration::from_millis(*elapsed_ms),
                },
                // A deny is reported once, by the shell's annotation; a skip did not run
                HookRunStatusDto::Failed { blocked: true, .. } | HookRunStatusDto::Skipped => {
                    return None;
                }
            };
            Some(HookRunEntry {
                name: r.name.clone(),
                status,
                output: r.output.clone(),
            })
        })
        .collect();
    if plugin_runs.is_empty() {
        return redraw;
    }
    let phase = match event_name {
        "pre_tool_use" => Some(HookPhase::Pre),
        "post_tool_use" | "post_tool_use_failure" => Some(HookPhase::Post),
        _ => None,
    };
    match (phase, tool_call_id) {
        (Some(phase), Some(id)) => {
            redraw |= session
                .tracker
                .attach_tool_hooks(scrollback, id, phase, plugin_runs);
        }
        (Some(_), None) => {}
        (None, _) => {
            scrollback.push_lifecycle_hooks(event_name.to_string(), plugin_runs);
            redraw = true;
        }
    }
    redraw
}
pub(super) fn refresh_context_used(view: &mut AgentView, used: u64) {
    let total = view.session.models.get_context_window().unwrap_or(0);
    view.apply_context_used(used, total);
}
/// Context-bar refresh carried by a compaction lifecycle update, if any.
/// `AutoCompactStarted` carries the count the trigger fired on, and the banner percentage derives from it.
/// Without this refresh the bar shows the stale pre-turn number right next to the "N% full" banner.
pub(super) fn compaction_context_refresh(update: &FuigoSessionUpdate) -> Option<u64> {
    match update {
        FuigoSessionUpdate::AutoCompactStarted { tokens_used, .. } => Some(*tokens_used),
        FuigoSessionUpdate::AutoCompactCompleted { tokens_after, .. } => Some(*tokens_after),
        _ => None,
    }
}
/// Refresh the bar and record `used` as the confirmed count for a pending compaction message; call only from the `meta.totalTokens` path.
pub(super) fn confirm_context_used(view: &mut AgentView, used: u64) {
    refresh_context_used(view, used);
    view.session.note_context_used(used);
}
/// Replay gate shared by the ACP and Ferrox Labs session-update paths. Returns `true` when the update must be dropped.
///
/// Replay is only expected while a `session/load` is in flight for this agent (fresh-view load or reconnect reload window).
/// Anything else is misrouted: a leader falling through to broadcast another client's replay, or a replay landing after its reload timed out.
/// Applying a misrouted replay would append duplicated history below the live transcript.
/// An expected replay is recorded on the open reload window instead (see [`AgentView::mark_reload_replay_seen`]).
/// One `warn!` per incident; the rest of the burst (one line per replayed event) logs at `debug!`.
pub(crate) fn drop_unexpected_replay(
    agent: &mut AgentView,
    meta: &NotificationMeta,
    session_id: &str,
    source: &'static str,
) -> bool {
    if !meta.is_replay {
        return false;
    }
    if agent.accepts_replayed_update() {
        agent.mark_reload_replay_seen();
        return false;
    }
    if agent.unexpected_replay_drops == 0 {
        tracing::warn!(
            session_id,
            source,
            event_id = meta.event_id.as_deref(),
            "Dropping unexpected replay update (no session load in flight); further drops logged at debug"
        );
    } else {
        tracing::debug!(
            session_id,
            source,
            event_id = meta.event_id.as_deref(),
            "Dropping unexpected replay update"
        );
    }
    agent.unexpected_replay_drops = agent.unexpected_replay_drops.saturating_add(1);
    true
}
/// Advance the reconnect cursor to an applied update's eventId.
/// Called from every applied arm (Plan, bg-stdout, tracker); dropped updates (dedup, promptId gate, unexpected replay) deliberately don't move it.
/// Forward-only via [`AgentView::advance_last_seen_event_id`].
pub(super) fn advance_reconnect_cursor(agent: &mut AgentView, meta: &mut NotificationMeta) {
    if let Some(id) = meta.event_id.take() {
        agent.advance_last_seen_event_id(id, meta.event_seq);
    }
}
/// A string field off a turn-terminal notification envelope's `_meta` (the cancel-qualifier keys; absent on older shells).
fn terminal_meta_str<'a>(meta: Option<&'a serde_json::Value>, key: &str) -> Option<&'a str> {
    meta.and_then(|v| v.get(key)).and_then(|v| v.as_str())
}
/// Decode the HTML entities that appear in generated session summaries.
fn decode_html_entities(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains('&') {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = s.to_string();
    out = out.replace("&amp;", "&");
    out = out.replace("&lt;", "<");
    out = out.replace("&gt;", ">");
    out = out.replace("&quot;", "\"");
    out = out.replace("&#39;", "'");
    out = out.replace("&#x27;", "'");
    out = out.replace("&apos;", "'");
    std::borrow::Cow::Owned(out)
}
/// Display-only end marker for a replayed `TurnCompleted`.
/// Reads cancel metadata once; chatty rate-limited wakes still paint `TurnFailed`.
fn synthesize_replay_turn_marker(
    agent: &mut AgentView,
    prompt_id: &str,
    stop_reason: &str,
    agent_result: Option<&str>,
    error_kind: Option<crate::app::error_display::WireErrorType>,
    verdicts: Option<&fuigo_shell::sampling::error_verdicts::ErrorVerdicts>,
    elapsed_ms: Option<u64>,
    meta: Option<&serde_json::Value>,
    is_api_key_auth: bool,
    tokens: Option<u64>,
) -> Option<crate::scrollback::blocks::SessionEvent> {
    use crate::app::turn_completion::{
        CANCEL_TRIGGER_KEY, CANCELLATION_CATEGORY_KEY, TerminalMarkerInput, TurnStopReason,
        terminal_marker,
    };
    let stop = TurnStopReason::from(stop_reason);
    let is_wake = is_wake_prompt(prompt_id);
    let visible = agent.replayed_visible_prompts.contains(prompt_id);
    let chatty_rate_limit = is_wake && stop == TurnStopReason::RateLimit && visible;
    if is_wake && (matches!(stop, TurnStopReason::Error) || chatty_rate_limit) {
        agent.failed_wake_marker_for = Some(prompt_id.to_string());
    }
    let suppress = super::prompt_origin::suppress_replay_marker_for_origin(
        agent.replayed_bash_prompts.contains(prompt_id),
        visible,
        prompt_id,
        stop,
    );
    let banner = crate::app::dispatch::scrollback_has_recent_error_banner(&agent.scrollback);
    let cancel_trigger = terminal_meta_str(meta, CANCEL_TRIGGER_KEY);
    let cancellation_category = terminal_meta_str(meta, CANCELLATION_CATEGORY_KEY);
    let paint_rate_limit_failure = chatty_rate_limit && !suppress && !banner;
    let marker = if suppress {
        None
    } else {
        crate::app::turn_completion::with_turn_tokens(
            terminal_marker(TerminalMarkerInput {
                stop,
                elapsed_ms,
                agent_result,
                send_now_cancel: cancel_trigger == Some("send_now"),
                cancel_trigger,
                cancellation_category,
                error_kind,
                error_banner_present: banner,
                verdicts,
            }),
            tokens,
        )
    };
    marker.or_else(|| {
        paint_rate_limit_failure.then(|| {
            super::prompt_origin::rate_limited_wake_failure_event(
                agent_result,
                verdicts,
                elapsed_ms.map(std::time::Duration::from_millis),
                is_api_key_auth,
            )
        })
    })
}
/// Packet 12b: a `peer_*` session update feeds the matching agent's peer state and shows at most one notice row.
/// `None`: not a peer event (or the flag is off), carry on with the normal path. `Some(redraw)`: consumed. An unknown `peer_*` name
/// or a malformed payload is consumed and ignored. Nothing in the payload is executed, expanded or put in the prompt.
pub(super) fn handle_peer_event(params: &str, app: &mut AppView) -> Option<bool> {
    if !crate::peer_ui::peer_ui_enabled() || !params.contains("\"peer_") {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(params).ok()?;
    let sid = crate::peer_ui_state::peer_update_session_id(&v)?;
    let Some(SessionMatch::Root(agent_id)) = find_session_match(app, &acp::SessionId::new(sid))
    else {
        return Some(false);
    };
    let Some(event) = v.get("update").and_then(crate::peer_ui_state::parse_event) else {
        return Some(false);
    };
    let is_active = is_matched_agent_active(app, agent_id);
    let agent = app.agents.get_mut(&agent_id)?;
    if !agent.owns_peer_ui() {
        return Some(false);
    }
    if let Some(line) = agent.peer.apply_event(event) {
        agent.peer_notice_row(line);
    }
    Some(is_active)
}

/// Handle `fuigo/session_notification` and replay-path `fuigo/session/update`.
///
/// Routes by `session_id` so events for an inactive agent still mutate that agent's state.
/// The redraw decision is gated on whether the matched agent is the currently visible one.
pub(super) fn handle_session_notification(notif: &acp::ExtNotification, app: &mut AppView) -> bool {
    handle_session_notification_with_origin(notif, app, LifecycleOrigin::Stream)
}
pub(super) fn handle_session_notification_with_origin(
    notif: &acp::ExtNotification,
    app: &mut AppView,
    origin: LifecycleOrigin,
) -> bool {
    // Packet 12b: peer events (flag on only; with it off the payload takes the exact path it always did).
    if let Some(redraw) = handle_peer_event(notif.params.get(), app) {
        return redraw;
    }
    let Ok(session_notif) = serde_json::from_str::<SessionNotification>(notif.params.get()) else {
        tracing::warn!("Failed to parse {}", notif.method.as_ref());
        return false;
    };
    match &session_notif.update {
        FuigoSessionUpdate::ConfigNotice { message }
            if message == fuigo_shell::extensions::notification::NATIVE_STORE_TIMEOUT_NOTICE =>
        {
            return app.note_native_store_timeout();
        }
        FuigoSessionUpdate::TaskBackgrounded { .. } => {
            return handle_task_backgrounded(notif, app);
        }
        FuigoSessionUpdate::TaskCompleted { .. } => {
            return handle_task_completed(notif, app);
        }
        FuigoSessionUpdate::ScheduledTaskCreated { .. } => {
            return handle_scheduled_task_created(notif, app);
        }
        FuigoSessionUpdate::ScheduledTaskDeleted { .. } => {
            return handle_scheduled_task_deleted(notif, app);
        }
        _ => {}
    }
    let is_api_key_auth = app.is_api_key_auth;
    let matched = match find_session_match(app, &session_notif.session_id) {
        Some(m) => m,
        None => {
            tracing::debug!(
                session_id = session_notif.session_id.0.as_ref(),
                method = notif.method.as_ref(),
                "load-race: fuigo/session_notification DROPPED — no agent matches session_id"
            );
            return false;
        }
    };
    let parent_id = matched.agent_id();
    let is_active = is_matched_agent_active(app, parent_id);
    let agent = app
        .agents
        .get_mut(&parent_id)
        .expect("find_session_match returned an existing AgentId");
    if matches!(matched, SessionMatch::Child(_)) {
        let child_sid: &str = session_notif.session_id.0.as_ref();
        let child_meta =
            NotificationMeta::from_json(session_notif.meta.as_ref().and_then(|v| v.as_object()));
        let changed = handle_child_session_notification(
            session_notif.update,
            child_sid,
            child_meta.event_id.as_deref(),
            agent,
            is_api_key_auth,
        );
        return changed && is_active;
    }
    let meta = NotificationMeta::from_json(session_notif.meta.as_ref().and_then(|v| v.as_object()));
    if drop_unexpected_replay(
        agent,
        &meta,
        session_notif.session_id.0.as_ref(),
        "fuigo/session/update",
    ) {
        return false;
    }
    let is_workflow_update = matches!(
        &session_notif.update,
        FuigoSessionUpdate::WorkflowUpdated { .. }
    );
    let is_subagent_lifecycle =
        if let Some(lifecycle) = classify_subagent_lifecycle(&session_notif.update, origin) {
            match gate_subagent_lifecycle(
                &agent.subagent_sessions,
                &agent.scrollback,
                &mut agent.deferred_subagent_finishes,
                &lifecycle,
                meta.is_replay,
                session_notif.session_id.0.as_ref(),
                meta.event_id.as_deref(),
                &session_notif,
                std::time::Instant::now(),
            ) {
                LifecycleDelivery::Apply => true,
                LifecycleDelivery::DropDuplicate | LifecycleDelivery::AwaitSpawn => {
                    return false;
                }
            }
        } else {
            false
        };
    if !is_workflow_update
        && !is_subagent_lifecycle
        && !meta.is_replay
        && meta.event_seq.is_some_and(|seq| {
            agent
                .last_applied_fuigo_event_seq
                .is_some_and(|last| seq <= last)
        })
    {
        tracing::debug!(
            session_id = session_notif.session_id.0.as_ref(),
            event_seq = meta.event_seq,
            last_applied = agent.last_applied_fuigo_event_seq,
            "fuigo/session update DROPPED by dedup highwater (event_seq <= last_applied)"
        );
        return false;
    }
    let mut plugins_changed_needs_skills_refetch = false;
    let mut status_snapshot_applied = false;
    let mut summary_redraw = false;
    let mut drain_after_plan_review = false;
    let mut terminal_outcome: Option<super::super::turn_completion::TerminalApply> = None;
    // A startup notice for the hidden home session, to show on the welcome screen too.
    let mut welcome_notice: Option<String> = None;
    let mut deferred_subagent_finish: Option<SessionNotification> = None;
    let root_session_id: &str = session_notif.session_id.0.as_ref();
    let reader_silent = agent.scrollback.reader_silent;
    agent.scrollback.reader_silent |= meta.is_replay || agent.session.loading_replay;
    let changed = match session_notif.update {
        // F3-SNAP-13: a session file that could not be saved is one toast; it does not fail the turn.
        FuigoSessionUpdate::RetryState(
            fuigo_shell::extensions::notification::RetryState::Failed {
                ref error_type,
                ref message,
                ..
            },
        ) if error_type == fuigo_shell::session::persistence::SESSION_SAVE_FAILED_ERROR_TYPE => {
            agent.show_toast(message);
            true
        }
        ref update @ (FuigoSessionUpdate::AutoCompactStarted { .. }
        | FuigoSessionUpdate::AutoCompactCompleted { .. }
        | FuigoSessionUpdate::AutoCompactFailed { .. }
        | FuigoSessionUpdate::AutoCompactCancelled { .. }
        | FuigoSessionUpdate::RetryState(_)
        | FuigoSessionUpdate::ImageDropped { .. }
        | FuigoSessionUpdate::HistoryRepaired { .. }
        | FuigoSessionUpdate::ConfigNotice { .. }
        | FuigoSessionUpdate::MemoryFlushCompleted { .. }
        | FuigoSessionUpdate::MemoryDreamCompleted { .. }
        | FuigoSessionUpdate::MemorySessionSaved { .. }) => {
            if !meta.is_replay
                && !agent.session.loading_replay
                && matches!(update, FuigoSessionUpdate::RetryState(_))
                && let Some(data) = session_notif.meta.as_ref()
            {
                agent.show_limit(data);
            }
            let idle_completed = matches!(update, FuigoSessionUpdate::AutoCompactCompleted { .. })
                && unannounced_compaction(&agent.session);
            if let FuigoSessionUpdate::ConfigNotice { message } = update
                && !meta.is_replay
                && !agent.session.loading_replay
            {
                welcome_notice = Some(message.clone());
            }
            let changed = apply_session_event(
                update,
                &mut agent.session,
                &mut agent.scrollback,
                is_api_key_auth,
            );
            use fuigo_shell::extensions::notification::RetryState;
            // ACP carries the upstream signals and message without the local classification.
            if !meta.is_replay
                && !agent.session.loading_replay
                && let FuigoSessionUpdate::RetryState(
                    RetryState::Failed {
                        upstream, message, ..
                    }
                    | RetryState::Exhausted {
                        upstream,
                        reason: message,
                        ..
                    },
                ) = update
                && !upstream.is_empty()
                && fuigo_sampling_types::refusal::decide(
                    &fuigo_sampling_types::refusal::from_upstream(
                        upstream,
                        message,
                        chrono::Utc::now(),
                    ),
                )
                .reason
                    == "keyBudget"
            {
                agent.show_toast("API key monthly spend limit reached");
            }
            if let Some(used) = compaction_context_refresh(update) {
                refresh_context_used(agent, used);
            }
            // The idle compaction leaves the todo pane as it is: nobody is at the keyboard.
            if let FuigoSessionUpdate::AutoCompactCompleted { .. } = update
                && !idle_completed
            {
                agent.todo.update_todos(Vec::new());
            }
            changed
        }
        FuigoSessionUpdate::ImageCompressed {
            ref images,
            ref message,
        } => apply_image_compressed(agent, images, message),
        FuigoSessionUpdate::ToolCallDeltaChunk {
            ref name,
            tool_index,
            ..
        } => {
            if meta.is_replay || agent.session.loading_replay || agent.running_wake_turn.is_some() {
                false
            } else {
                let had_activity_before = agent.session.tracker.activity().is_some();
                let changed = agent
                    .session
                    .tracker
                    .note_tool_call_arguments_delta(name.as_deref(), tool_index);
                if !had_activity_before && agent.session.tracker.activity().is_some() {
                    note_first_turn_activity(agent);
                }
                changed
            }
        }
        FuigoSessionUpdate::TurnCompleted {
            prompt_id,
            stop_reason,
            agent_result,
            error_kind,
            elapsed_ms,
            verdicts,
            usage,
            ..
        } => {
            let error_kind = crate::app::error_display::wire_error_kind(error_kind.as_deref());
            let tokens = usage
                .as_ref()
                .and_then(crate::app::turn_completion::usage_tokens);
            // The plan turn a restored review's decision started is over: the rows held behind it may go. Also in replay,
            // so a terminal replayed by a load cannot leave the hold on (that drain waits for the load to finish).
            if matches!(
                fuigo_shell::session::PromptOrigin::from_prompt_id(&prompt_id),
                fuigo_shell::session::PromptOrigin::PlanResume
            ) && std::mem::take(&mut agent.plan_resume_pending)
            {
                drain_after_plan_review = true;
            }
            if agent.session.loading_replay {
                let first = agent.replayed_terminal_prompts.insert(prompt_id.clone());
                if first
                    && !prompt_id.is_empty()
                    && let Some(event) = synthesize_replay_turn_marker(
                        agent,
                        &prompt_id,
                        stop_reason.as_str(),
                        agent_result.as_deref(),
                        error_kind,
                        verdicts.as_ref(),
                        elapsed_ms,
                        session_notif.meta.as_ref(),
                        is_api_key_auth,
                        tokens,
                    )
                {
                    agent.push_end_marker_block(event);
                }
                false
            } else if is_wake_prompt(&prompt_id) {
                if agent
                    .running_wake_turn
                    .as_ref()
                    .is_some_and(|wake| wake.prompt_id == prompt_id)
                {
                    agent.running_wake_turn = None;
                }
                agent.finished_wake_prompts.insert(prompt_id.to_string());
                if agent.session.state.is_busy() {
                    if agent.session.state.command_in_flight().is_some() {
                        agent.session.tracker.snapshot_output_epoch();
                    }
                    let errored = matches!(stop_reason.as_str(), "error" | "rate_limit");
                    if errored && agent.failed_wake_marker_for.as_deref() != Some(&*prompt_id) {
                        agent.failed_wake_marker_for = Some(prompt_id.clone());
                        if crate::app::dispatch::scrollback_has_recent_error_banner(
                            &agent.scrollback,
                        ) {
                            false
                        } else {
                            let event = if stop_reason == "rate_limit" {
                                super::prompt_origin::rate_limited_wake_failure_event(
                                    agent_result.as_deref(),
                                    verdicts.as_ref(),
                                    None,
                                    is_api_key_auth,
                                )
                            } else {
                                crate::app::turn_completion::failed_turn_event(
                                    error_kind,
                                    agent_result.as_deref(),
                                    verdicts.as_ref(),
                                    None,
                                )
                            };
                            agent.push_end_marker_block(event);
                            true
                        }
                    } else {
                        false
                    }
                } else {
                    finish_wake_turn(
                        agent,
                        &prompt_id,
                        super::prompt_origin::WakeTerminal {
                            stop_reason: &stop_reason,
                            agent_result: agent_result.as_deref(),
                            cancel_trigger: terminal_meta_str(
                                session_notif.meta.as_ref(),
                                super::super::turn_completion::CANCEL_TRIGGER_KEY,
                            ),
                            cancellation_category: terminal_meta_str(
                                session_notif.meta.as_ref(),
                                super::super::turn_completion::CANCELLATION_CATEGORY_KEY,
                            ),
                            error_kind,
                            is_api_key_auth,
                            verdicts: verdicts.as_ref(),
                            tokens,
                        },
                    );
                    true
                }
            } else if is_server_initiated_prompt(&prompt_id)
                && !is_scheduler_fired_prompt(&prompt_id)
            {
                if agent.session.state.is_busy() {
                    if agent.session.state.command_in_flight().is_some() {
                        agent.session.tracker.snapshot_output_epoch();
                    }
                    false
                } else {
                    agent.session.tracker.finish_turn(&mut agent.scrollback);
                    true
                }
            } else {
                terminal_outcome = Some(super::super::turn_completion::apply_live_terminal(
                    agent,
                    app.pending_running_adoptions.get_mut(&parent_id),
                    true,
                    root_session_id,
                    super::super::turn_completion::TerminalSignal {
                        prompt_id: Some(&prompt_id),
                        stop_reason: Some(&stop_reason),
                        agent_result: agent_result.as_deref(),
                        cancel_trigger: terminal_meta_str(
                            session_notif.meta.as_ref(),
                            super::super::turn_completion::CANCEL_TRIGGER_KEY,
                        ),
                        cancellation_category: terminal_meta_str(
                            session_notif.meta.as_ref(),
                            super::super::turn_completion::CANCELLATION_CATEGORY_KEY,
                        ),
                        cancellation_context: session_notif.meta.as_ref().and_then(|m| {
                            m.get(super::super::turn_completion::CANCELLATION_CONTEXT_KEY)
                        }),
                        error_kind,
                        verdicts: verdicts.as_ref(),
                        tokens,
                    },
                ));
                false
            }
        }
        FuigoSessionUpdate::SubagentSpawned {
            subagent_id,
            child_session_id,
            subagent_type,
            description,
            persona,
            role,
            model,
            effective_context_source,
            resumed_from,
            capability_mode,
            context_normalized,
            parent_session_id,
            spawned_by,
            parent_prompt_id,
            workflow_run_id,
            ..
        } => {
            tracing::info!(
                child_session_id = %child_session_id,
                subagent_type = %subagent_type,
                "Subagent spawned"
            );
            // Only a spawn by another subagent nests; the main session's own spawns stay top level
            let parent_subagent_id = Some(spawned_by.unwrap_or(parent_session_id))
                .filter(|p| {
                    agent
                        .session
                        .session_id
                        .as_ref()
                        .is_none_or(|s| s.0.as_ref() != p.as_str())
                })
                .map(Arc::from);
            let is_background = agent
                .session
                .tracker
                .task_tool_background
                .remove(&subagent_id)
                .unwrap_or(false);
            let persona_display = persona.clone();
            let role_display = role.clone();
            let model_display = model.clone();
            let retained_terminal_finish = agent
                .subagent_sessions
                .get(&child_session_id)
                .filter(|info| info.finished)
                .map(|info| SessionNotification {
                    session_id: session_notif.session_id.clone(),
                    update: FuigoSessionUpdate::SubagentFinished {
                        subagent_id: info.subagent_id.to_string(),
                        child_session_id: child_session_id.clone(),
                        status: info.status.as_deref().unwrap_or("cancelled").to_owned(),
                        error: info.error.as_deref().map(str::to_owned),
                        tool_calls: info.tool_calls.unwrap_or(0),
                        turns: info.turns.unwrap_or(0),
                        duration_ms: info.duration_ms.unwrap_or(0),
                        tokens_used: info.tokens_used.unwrap_or(0),
                        output: None,
                        will_wake: false,
                    },
                    meta: session_notif.meta.clone(),
                });
            agent.subagent_sessions.insert(
                child_session_id.clone(),
                SubagentInfo {
                    subagent_id: Arc::from(subagent_id),
                    child_session_id: Arc::from(child_session_id.clone()),
                    description: Arc::from(description.clone()),
                    subagent_type: Arc::from(subagent_type.clone()),
                    persona: persona.map(Arc::from),
                    role: role.map(Arc::from),
                    model: model.map(Arc::from),
                    context_source: effective_context_source.map(Arc::from),
                    resumed_from: resumed_from.map(Arc::from),
                    capability_mode: capability_mode.map(Arc::from),
                    workflow_run_id: workflow_run_id.clone().map(Arc::from),
                    context_normalized,
                    parent_prompt_id: parent_prompt_id.map(Arc::from),
                    parent_subagent_id,
                    started_at: std::time::Instant::now(),
                    last_progress_at: std::time::Instant::now(),
                    finished: false,
                    status: None,
                    error: None,
                    duration_ms: None,
                    tool_calls: None,
                    turns: None,
                    turn_count: None,
                    tool_call_count: None,
                    tokens_used: None,
                    context_window_tokens: None,
                    context_usage_pct: None,
                    tools_used: Vec::new(),
                    error_count: None,
                    activity_label: None,
                    is_background,
                    pending_kill: false,
                    kill_requested_at: None,
                    scrollback_entry_id: None,
                    prompt: None,
                    child_cwd: None,
                    worktree_path: None,
                    transcript: Default::default(),
                },
            );
            if let Some(ref sid) = agent.session.session_id
                && let Some(info) = agent.subagent_sessions.get_mut(&child_session_id)
            {
                crate::app::subagent::enrich_from_meta(info, &agent.session.cwd, sid.0.as_ref());
            }
            let (effective_child_cwd, effective_is_worktree) = derive_child_cwd(
                &agent.session.cwd,
                agent.subagent_sessions.get(&child_session_id),
            );
            let child_session = AgentSession {
                id: AgentId(0),
                acp_tx: agent.session.acp_tx.clone(),
                session_id: Some(acp::SessionId::new(child_session_id.clone())),
                models: agent.session.models.clone(),
                state: AgentState::TurnRunning,
                tracker: AcpUpdateTracker::new(),
                cwd: effective_child_cwd,
                is_worktree: effective_is_worktree,
                forked_from: None,
                pending_prompts: std::collections::VecDeque::new(),
                next_queue_id: 0,
                yolo_mode: true,
                auto_mode: false,
                prompt_history: Vec::new(),
                prompt_history_loading: false,
                loading_replay: false,
                restore_degree: None,
                rate_limited: false,
                model_incompatible: false,
                credit_limit_blocked: false,
                free_usage_blocked: false,
                bg_tasks: std::collections::BTreeMap::new(),
                bg_tool_call_to_task: std::collections::HashMap::new(),
                scheduled_tasks: std::collections::HashMap::new(),
                available_commands: Vec::new(),
                available_commands_generation: 0,
                available_tools: None,
                model_switch_pending: false,
                hook_block_hold: false,
                user_model_preference: None,
                deferred_model_switch: None,
                in_flight_prompt: None,
                compact_held_prompt: None,
                current_prompt_id: None,
                created_via_new: false,
            };
            let mut child_scrollback = crate::scrollback::state::ScrollbackState::new();
            child_scrollback.set_appearance(agent.scrollback.appearance().clone());
            let mut child_view = AgentView::new(child_session, child_scrollback);
            child_view.set_input_mode(InputMode::Vim);
            child_view.active_pane = crate::views::agent::ActivePane::Scrollback;
            child_view.set_sharing_enabled(agent.sharing_enabled);
            child_view.set_billing_surface_visible(agent.billing_surface_visible);
            child_view.set_usage_command_visible(agent.usage_command_visible);
            let dashboard_visible = agent
                .prompt
                .slash_controller
                .registry()
                .get("dashboard")
                .is_some();
            child_view.set_dashboard_visible(dashboard_visible);
            child_view.set_has_session_announcements(
                agent.prompt.slash_controller.has_session_announcements(),
            );
            child_view
                .prompt
                .set_screen_mode(agent.prompt.slash_controller.screen_mode());
            child_view
                .scrollback
                .set_reader(agent.scrollback.reader.is_some());
            child_view.app_chat_mode = agent.app_chat_mode;
            let recap_visible = agent
                .prompt
                .slash_controller
                .registry()
                .get("recap")
                .is_some();
            child_view.set_session_recap_available(recap_visible);
            let voice_visible = agent
                .prompt
                .slash_controller
                .registry()
                .get("voice")
                .is_some();
            child_view.set_voice_mode_available(voice_visible);
            let restricted = agent
                .prompt
                .slash_controller
                .registry()
                .restricted_commands();
            child_view.set_restricted_commands(&restricted);
            // The child stream's own `UserMessageChunk` echo is the single writer of the task prompt:
            // seeding a copy here (and arming an echo skip for it) painted it twice on first open
            agent.insert_subagent_view(child_session_id.clone(), Box::new(child_view));
            if workflow_run_id.is_none() {
                let block = crate::scrollback::blocks::SubagentBlock::started(
                    &description,
                    &child_session_id,
                    &subagent_type,
                    persona_display,
                    role_display,
                    model_display,
                    is_background,
                );
                let entry_id = agent.scrollback.push_block(RenderBlock::Subagent(block));
                agent.scrollback.set_last_running(true);
                if let Some(info) = agent.subagent_sessions.get_mut(&child_session_id) {
                    info.scrollback_entry_id = Some(entry_id);
                    info.is_background = is_background;
                }
            } else if let Some(info) = agent.subagent_sessions.get_mut(&child_session_id) {
                info.is_background = is_background;
            }
            let taken_deferred = take_deferred_subagent_finish(
                &mut agent.deferred_subagent_finishes,
                &child_session_id,
                std::time::Instant::now(),
            );
            if retained_terminal_finish.is_some() && taken_deferred.is_some() {
                tracing::debug!(
                    child_session_id = %child_session_id,
                    reason = "retained_terminal_preferred",
                    "dropping deferred subagent finish"
                );
            }
            deferred_subagent_finish = retained_terminal_finish.or(taken_deferred);
            true
        }
        FuigoSessionUpdate::SubagentProgress {
            child_session_id,
            duration_ms,
            turn_count,
            tool_call_count,
            tokens_used,
            context_window_tokens,
            context_usage_pct,
            tools_used,
            error_count,
            ..
        } => {
            if let Some(info) = agent.subagent_sessions.get_mut(&child_session_id) {
                info.duration_ms = Some(duration_ms);
                info.turn_count = Some(turn_count);
                info.tool_call_count = Some(tool_call_count);
                info.tokens_used = Some(tokens_used);
                info.context_window_tokens = Some(context_window_tokens);
                info.context_usage_pct = Some(context_usage_pct);
                info.tools_used = tools_used.into_iter().map(Arc::from).collect();
                info.error_count = Some(error_count);
                info.last_progress_at = std::time::Instant::now();
            }
            if let Some(child_view) = agent.subagent_views.get_mut(&child_session_id)
                && context_window_tokens > 0
            {
                child_view
                    .session
                    .models
                    .override_context_window(context_window_tokens);
            }
            let activity_label = agent
                .subagent_views
                .get(&child_session_id)
                .and_then(|cv| subagent_activity_label(cv));
            sync_subagent_activity(agent, &child_session_id, activity_label);
            true
        }
        FuigoSessionUpdate::SubagentFinished {
            child_session_id,
            status,
            error,
            tool_calls,
            turns,
            duration_ms,
            tokens_used,
            ..
        } => {
            tracing::info!(
                child_session_id = %child_session_id,
                status = %status,
                tool_calls = tool_calls,
                turns = turns,
                duration_ms = duration_ms,
                "Subagent finished"
            );
            let elapsed_dur = std::time::Duration::from_millis(duration_ms);
            let info_ref = agent.subagent_sessions.get(&child_session_id);
            let entry_id = info_ref.and_then(|s| s.scrollback_entry_id);
            let is_background = info_ref.is_some_and(|s| s.is_background);
            let description = info_ref.map(|s| s.description.clone()).unwrap_or_default();
            if let Some(eid) = entry_id {
                agent.scrollback.finish_running(eid);
            }
            sync_subagent_activity(agent, &child_session_id, None);
            if is_background {
                let existing_terminal = (0..agent.scrollback.len()).rev().find_map(|idx| {
                    let entry = agent.scrollback.entry(idx)?;
                    match &entry.block {
                        RenderBlock::Subagent(sb)
                            if sb.child_session_id == child_session_id
                                && !matches!(
                                    sb.kind,
                                    crate::scrollback::blocks::SubagentBlockKind::Started
                                ) =>
                        {
                            Some(entry.id)
                        }
                        _ => None,
                    }
                });
                if let Some(eid) = existing_terminal
                    && let Some(entry) = agent.scrollback.get_by_id_mut(eid)
                {
                    if let RenderBlock::Subagent(ref mut sb) = entry.block {
                        sb.kind = match status.as_str() {
                            "completed" => {
                                crate::scrollback::blocks::SubagentBlockKind::Completed {
                                    elapsed: elapsed_dur,
                                }
                            }
                            "cancelled" => {
                                crate::scrollback::blocks::SubagentBlockKind::Cancelled {
                                    elapsed: elapsed_dur,
                                }
                            }
                            _ => crate::scrollback::blocks::SubagentBlockKind::Failed {
                                elapsed: elapsed_dur,
                                error: error.clone(),
                            },
                        };
                    }
                    entry.invalidate_cache();
                } else {
                    let block = match status.as_str() {
                        "completed" => RenderBlock::Subagent(
                            crate::scrollback::blocks::SubagentBlock::completed(
                                description.as_ref(),
                                child_session_id.as_str(),
                                elapsed_dur,
                            ),
                        ),
                        "cancelled" => RenderBlock::Subagent(
                            crate::scrollback::blocks::SubagentBlock::cancelled(
                                description.as_ref(),
                                child_session_id.as_str(),
                                elapsed_dur,
                            ),
                        ),
                        _ => {
                            RenderBlock::Subagent(crate::scrollback::blocks::SubagentBlock::failed(
                                description.as_ref(),
                                child_session_id.as_str(),
                                elapsed_dur,
                                error.clone(),
                            ))
                        }
                    };
                    agent.scrollback.push_block(block);
                }
            } else if let Some(eid) = entry_id
                && let Some(entry) = agent.scrollback.get_by_id_mut(eid)
            {
                if let RenderBlock::Subagent(ref mut sb) = entry.block {
                    match status.as_str() {
                        "completed" => {
                            sb.kind = crate::scrollback::blocks::SubagentBlockKind::Completed {
                                elapsed: elapsed_dur,
                            };
                        }
                        "cancelled" => {
                            sb.kind = crate::scrollback::blocks::SubagentBlockKind::Cancelled {
                                elapsed: elapsed_dur,
                            };
                        }
                        _ => {
                            sb.kind = crate::scrollback::blocks::SubagentBlockKind::Failed {
                                elapsed: elapsed_dur,
                                error: error.clone(),
                            };
                        }
                    }
                }
                entry.invalidate_cache();
            }
            if let Some(info) = agent.subagent_sessions.get_mut(&child_session_id) {
                info.finished = true;
                info.status = Some(Arc::from(status));
                info.error = error.map(Arc::from);
                info.duration_ms = Some(duration_ms);
                info.tool_calls = Some(tool_calls);
                info.turns = Some(turns);
                if tokens_used > 0 {
                    info.tokens_used = Some(tokens_used);
                }
                info.pending_kill = false;
                info.kill_requested_at = None;
                info.last_progress_at = std::time::Instant::now();
                info.transcript.retry_disk_after_finish();
            }
            let resuming = agent.session.loading_replay;
            if let Some(child_view) = agent.subagent_views.get_mut(&child_session_id) {
                child_view.session.state = AgentState::Idle;
            }
            if !resuming {
                let outcome =
                    crate::app::subagent::evict_finished_child_view(agent, &child_session_id);
                let tokens = agent
                    .subagent_sessions
                    .get(&child_session_id)
                    .and_then(|info| info.tokens_used);
                if outcome == crate::app::subagent::EvictOutcome::Retained
                    && let Some(child_view) =
                        agent.child_view_for_live_update_mut(&child_session_id)
                {
                    crate::app::subagent::finalize_finished_child_view(
                        child_view,
                        elapsed_dur,
                        tokens,
                    );
                }
            }
            true
        }
        FuigoSessionUpdate::HookAnnotation { message } => {
            if app.appearance.disable_plugins {
                agent.scrollback.reader_silent = reader_silent;
                return false;
            }
            tracing::debug!("Hook annotation: {message}");
            if !meta.is_replay
                && !agent.session.loading_replay
                && message.ends_with(HOOK_HEALTH_NOTICE_END)
            {
                welcome_notice = Some(message.clone());
            }
            agent
                .scrollback
                .push_block(RenderBlock::session_event(SessionEvent::HookAnnotation {
                    message,
                }));
            true
        }
        FuigoSessionUpdate::HookExecution {
            event_name,
            tool_name: _tool_name,
            tool_call_id,
            prompt_id: _prompt_id,
            runs,
        } => apply_hook_execution(
            &mut agent.session,
            &mut agent.scrollback,
            &event_name,
            tool_call_id.as_deref(),
            &runs,
            app.appearance.disable_plugins,
        ),
        FuigoSessionUpdate::HooksChanged {
            hooks,
            project_trusted,
            load_errors,
        } => {
            if let Some(ref mut modal) = agent.extensions_modal {
                use crate::views::extensions_modal::TabDataState;
                modal.seed_hook_groups_once(&hooks);
                modal.hooks_data =
                    TabDataState::Loaded(fuigo_hooks_plugins_types::HooksListResponse {
                        hooks,
                        project_trusted,
                        load_errors,
                    });
                true
            } else {
                false
            }
        }
        FuigoSessionUpdate::PluginsChanged { plugins } => {
            if let Some(ref mut modal) = agent.extensions_modal {
                use crate::views::extensions_modal::TabDataState;
                modal.seed_plugin_groups_once(&plugins);
                modal.plugins_data =
                    TabDataState::Loaded(fuigo_hooks_plugins_types::PluginsListResponse {
                        plugins,
                    });
                if !matches!(modal.skills_data, TabDataState::Loading) {
                    modal.skills_data = TabDataState::Loading;
                    plugins_changed_needs_skills_refetch = true;
                }
                true
            } else {
                false
            }
        }
        FuigoSessionUpdate::SessionSummaryGenerated { session_summary } => {
            let title_is_manual = session_notif.meta.as_ref().and_then(|v| {
                v.get(fuigo_shell::extensions::notification::TITLE_IS_MANUAL_META_KEY)
                    .and_then(|v| v.as_bool())
            });
            match title_is_manual {
                Some(true) => {
                    if let Some(clean) =
                        fuigo_shell::session::persistence::sanitize_and_cap_title(&session_summary)
                    {
                        agent.display_name = Some(clean.clone());
                        agent.generated_session_title = Some(clean);
                        agent.title_unpin_committed = false;
                    }
                }
                other => {
                    let pin = if other == Some(false) {
                        agent.title_unpin_committed = true;
                        agent.display_name.take()
                    } else {
                        None
                    };
                    let decoded = decode_html_entities(&session_summary);
                    if let Some(clean) =
                        fuigo_shell::session::persistence::sanitize_and_cap_title(&decoded)
                    {
                        agent.generated_session_title = Some(clean);
                    } else if other == Some(false)
                        && agent.generated_session_title.as_deref() == pin.as_deref()
                    {
                        agent.generated_session_title = None;
                    }
                }
            }
            true
        }
        FuigoSessionUpdate::LastTurnSummary {
            summary,
            prompt_id: _,
        } => {
            agent.set_last_turn_summary(Some(summary.clone()));
            summary_redraw = app.active_view == ActiveView::AgentDashboard;
            if let Some((entries, _)) = app.summary_picker()
                && let Some(entry) = entries.iter_mut().find(|entry| {
                    entry.id == root_session_id
                        && matches!(entry.source.as_str(), "local" | "both" | "remote")
                })
            {
                entry.last_turn_summary = Some(summary);
                summary_redraw = true;
            }
            true
        }
        FuigoSessionUpdate::SessionRecap { summary, auto } => {
            use crate::scrollback::block::RenderBlock;
            use crate::scrollback::blocks::SessionEvent;
            if should_drop_late_auto_recap(auto, meta.is_replay, agent) {
                tracing::debug!("dropping late auto SessionRecap; CLI not idle for recap");
                false
            } else if should_drop_duplicate_auto_recap(auto, meta.is_replay, &agent.scrollback) {
                tracing::debug!(
                    "dropping duplicate live auto SessionRecap; recap already shown since last user turn"
                );
                app.notification_service.focus_tracker.mark_recap_shown();
                false
            } else {
                app.notification_service.focus_tracker.mark_recap_shown();
                let recap_block = RenderBlock::session_event(SessionEvent::Recap { summary, auto });
                apply_recap_block(agent, auto, recap_block);
                true
            }
        }
        FuigoSessionUpdate::SessionRecapUnavailable => {
            if meta.is_replay {
                false
            } else if let Some(pending_id) = agent.pending_recap_entry.take() {
                agent.scrollback.remove_entry(pending_id);
                agent.show_toast(crate::app::dispatch::recap_unavailable_toast(
                    crate::app::dispatch::scrollback_has_user_messages(&agent.scrollback),
                ));
                true
            } else {
                false
            }
        }
        FuigoSessionUpdate::ModelAutoSwitched {
            previous_model_id,
            new_model_id,
            reason,
        } => {
            use crate::scrollback::block::RenderBlock;
            use crate::scrollback::blocks::SessionEvent;
            agent.limit_prompt = None;
            let available_count = agent.session.models.available.len();
            let available_keys: Vec<&str> = agent
                .session
                .models
                .available
                .keys()
                .take(10)
                .map(|m| m.0.as_ref())
                .collect();
            tracing::warn!(
                session_id = session_notif.session_id.0.as_ref(),
                previous = %previous_model_id,
                new = %new_model_id,
                available_count,
                available_keys = ?available_keys,
                "Model auto-switched: previous model no longer available"
            );
            crate::unified_log::warn(
                "model auto-switched: previous model unavailable",
                Some(session_notif.session_id.0.as_ref()),
                Some(serde_json::json!({
                    "previous_model": previous_model_id.as_str(),
                    "new_model": new_model_id.as_str(),
                    "available_count": available_count,
                    "available_keys": available_keys,
                })),
            );
            agent.scrollback.push_block(RenderBlock::session_event(
                SessionEvent::ModelUnavailable {
                    previous_model_id,
                    new_model_id,
                    reason,
                },
            ));
            true
        }
        FuigoSessionUpdate::ModelChanged {
            model_id,
            reasoning_effort,
            context_window_selection,
            route,
        } => {
            if agent.session.model_switch_pending {
                tracing::debug!(
                    session_id = session_notif.session_id.0.as_ref(),
                    model_id = %model_id,
                    "ignoring ModelChanged broadcast — local switch is in flight"
                );
                let models = &mut agent.session.models;
                models.model_changed_during_switch = true;
                let selection_changed = models.context_window_selection != context_window_selection;
                models.context_window_selection = context_window_selection;
                if selection_changed {
                    agent.refresh_context_total();
                }
                agent.scrollback.reader_silent = reader_silent;
                return selection_changed;
            }
            use fuigo_shell::sampling::types::ReasoningEffort;
            agent.limit_prompt = None;
            let new_model_id = acp::ModelId::new(model_id.clone());
            // The engine IS on this model, whether or not this client's catalog lists it (the catalog
            // fetch can fail, and a model from the user's own config or a signed-in subscription may
            // never be in it). Ignoring the change left the status line on the default model's name
            // while the engine ran another. Name the model as the engine did, with the route it chose.
            if !agent.session.models.available.contains_key(&new_model_id) {
                let mut info = acp::ModelInfo::new(new_model_id.clone(), model_id.clone());
                // Marked as made up here, so a missing route stays unnamed (an older agent said nothing) instead of
                // reading as the unmarked Flux Router route a catalogued model has.
                let mut meta = serde_json::Map::new();
                meta.insert(
                    crate::acp::model_state::OUTSIDE_CATALOG_META_KEY.to_owned(),
                    serde_json::json!(true),
                );
                if let Some(route) = route.as_deref() {
                    meta.insert(
                        fuigo_shell::agent::config::ROUTE_META_KEY.to_owned(),
                        serde_json::json!({ "label": route }),
                    );
                }
                info = info.meta(Some(meta));
                agent
                    .session
                    .models
                    .available
                    .insert(new_model_id.clone(), info);
            }
            let effort = reasoning_effort
                .as_deref()
                .and_then(|s| s.parse::<ReasoningEffort>().ok());
            let prev_model = agent.session.models.current.clone();
            let prev_effort = agent.session.models.reasoning_effort;
            let prev_selection = agent.session.models.context_window_selection;
            agent
                .session
                .models
                .set_current(new_model_id.clone(), effort);
            agent.session.models.context_window_selection = context_window_selection;
            agent.session.user_model_preference = Some(new_model_id.clone());
            let resolved_effort = agent.session.models.reasoning_effort;
            let actually_changed = prev_model.as_ref() != Some(&new_model_id)
                || prev_effort != resolved_effort
                || prev_selection != context_window_selection;
            if actually_changed {
                agent.refresh_context_total();
                tracing::info!(
                    session_id = session_notif.session_id.0.as_ref(),
                    model_id = %model_id,
                    effort = ?resolved_effort,
                    "ModelChanged broadcast applied (remote switch)"
                );
            }
            actually_changed
        }
        FuigoSessionUpdate::MemoryFiles { files } => {
            let entries = crate::views::memory_modal::build_entries(files);
            let modal_state = crate::views::memory_modal::MemoryModalState::new(entries);
            agent.active_modal = Some(crate::views::modal::ActiveModal::MemoryBrowser {
                state: Box::new(modal_state),
            });
            true
        }
        update @ FuigoSessionUpdate::WorkflowUpdated { .. } => {
            ingest_workflow_update(agent, update)
        }
        FuigoSessionUpdate::GoalUpdated {
            goal_id,
            objective,
            status,
            phase,
            token_budget,
            tokens_used,
            elapsed_ms,
            total_deliverables,
            completed_deliverables,
            current_deliverable_id,
            current_deliverable_title,
            current_subagent_role,
            total_worker_rounds,
            total_verify_rounds,
            token_baseline,
            finished_subagent_tokens,
            live_subagent_tokens,
            live_tokens_by_model,
            live_context_pct,
            live_turn_count,
            live_tool_call_count,
            last_event,
            last_event_detail,
            last_event_timestamp,
            pause_message,
            classifier_runs_attempted,
            classifier_max_runs,
            last_classifier_verdict,
            last_classifier_details_path,
            verifying_completion,
            planning,
            ..
        } => {
            let new_status = GoalDisplayStatus::parse(&status);
            let just_completed = new_status == GoalDisplayStatus::Complete
                && agent
                    .goal_state
                    .as_ref()
                    .is_none_or(|g| g.status != GoalDisplayStatus::Complete);
            if status == "cleared" {
                if let Some(g) = agent.goal_state.take() {
                    agent.last_cleared_goal_id = Some(g.goal_id);
                }
                agent.show_goal_detail = false;
                true
            } else if agent.last_cleared_goal_id.as_deref() == Some(goal_id.as_str()) {
                false
            } else {
                let elapsed_floor_ms = agent
                    .goal_state
                    .as_ref()
                    .filter(|g| g.goal_id == goal_id)
                    .map(|g| g.live_elapsed_ms())
                    .unwrap_or(0)
                    .max(elapsed_ms);
                if just_completed {
                    agent.scrollback.push_block(RenderBlock::session_event(
                        SessionEvent::GoalCompleted {
                            elapsed: std::time::Duration::from_millis(elapsed_floor_ms),
                        },
                    ));
                }
                let last_classifier_details_exists = last_classifier_details_path
                    .as_deref()
                    .is_some_and(|p| std::path::Path::new(p).exists());
                agent.goal_state = Some(GoalDisplayState {
                    goal_id,
                    objective,
                    status: new_status,
                    phase: GoalDisplayPhase::parse(&phase),
                    token_budget,
                    tokens_used,
                    elapsed_ms,
                    total_deliverables,
                    completed_deliverables,
                    current_deliverable_id,
                    current_deliverable_title,
                    current_subagent_role,
                    total_worker_rounds,
                    total_verify_rounds,
                    live_subagent_tokens,
                    live_tokens_by_model,
                    live_context_pct,
                    live_turn_count,
                    live_tool_call_count,
                    last_event,
                    last_event_detail,
                    last_event_timestamp,
                    token_baseline,
                    finished_subagent_tokens,
                    deliverables: Vec::new(),
                    pause_message,
                    classifier_runs_attempted,
                    classifier_max_runs,
                    last_classifier_verdict,
                    last_classifier_details_path,
                    last_classifier_details_exists,
                    verifying_completion: verifying_completion.unwrap_or(false),
                    planning: planning.unwrap_or(false),
                    received_at: std::time::Instant::now(),
                    elapsed_floor_ms,
                });
                true
            }
        }
        FuigoSessionUpdate::InteractionResolved { tool_call_id } => {
            // Only the restored review's own id lifts the load hold (another card resolving says nothing about it). It was
            // decided: approve and revise start a `plan-resume-*` turn whose end drains, an abandon sends `PlanReviewEnded`.
            // No drain here, so a queued row cannot run ahead of that turn.
            if agent.session.session_id.as_ref().is_some_and(|sid| {
                tool_call_id == fuigo_shell::session::plan_resume_tool_call_id(sid.0.as_ref())
            }) {
                agent.plan_review_restoring = false;
                agent.plan_review_settled = true;
                agent.plan_resume_pending = true;
            }
            agent.dismiss_resolved_interaction(&tool_call_id)
        }
        FuigoSessionUpdate::PlanReviewEnded => {
            // The restored review ended with no turn after it (abandoned here or elsewhere, or it never reopened).
            agent.plan_review_restoring = false;
            agent.plan_review_settled = true;
            agent.plan_resume_pending = false;
            drain_after_plan_review = true;
            false
        }
        FuigoSessionUpdate::SessionStatus(status) => {
            agent.status_context = Some(*status);
            status_snapshot_applied = true;
            false
        }
        _ => {
            tracing::trace!(
                "Ignoring {}: {:?}",
                notif.method.as_ref(),
                std::mem::discriminant(&session_notif.update)
            );
            agent.scrollback.reader_silent = reader_silent;
            return false;
        }
    };
    if let Some(agent) = app.agents.get_mut(&parent_id) {
        agent.scrollback.reader_silent = reader_silent;
    }
    let mut changed = changed;
    let welcome_changed =
        welcome_notice.is_some_and(|message| show_notice_on_welcome(app, parent_id, &message));
    if drain_after_plan_review {
        let effects = super::super::dispatch::maybe_drain_queue_and_note_peek(app, parent_id);
        changed |= !effects.is_empty();
        app.pending_effects.extend(effects);
    }
    if status_snapshot_applied && is_active {
        app.refresh_status_line_now();
        changed |= app.status_line.take_changed();
    }
    if plugins_changed_needs_skills_refetch {
        if let Some(agent) = app.agents.get(&parent_id)
            && let Some(session_id) = agent.session.session_id.clone()
        {
            app.pending_effects.push(Effect::FetchSkillsList {
                agent_id: parent_id,
                session_id,
            });
        } else if let Some(agent) = app.agents.get_mut(&parent_id)
            && let Some(ref mut modal) = agent.extensions_modal
        {
            modal.skills_data =
                crate::views::extensions_modal::TabDataState::Error("No active session".into());
        } else {
            tracing::warn!("PluginsChanged: agent or modal disappeared before skills re-fetch");
        }
    }
    if let Some(agent) = app.agents.get_mut(&parent_id) {
        if let Some(seq) = meta.event_seq
            && !meta.is_replay
            && !is_workflow_update
        {
            agent.last_applied_fuigo_event_seq = Some(
                agent
                    .last_applied_fuigo_event_seq
                    .map_or(seq, |last| last.max(seq)),
            );
        }
        if let Some(id) = meta.event_id {
            agent.advance_last_seen_event_id(id, meta.event_seq);
        }
    }
    if let Some(payload) = deferred_subagent_finish {
        if let Some(deferred) = redispatched_subagent_finish(payload) {
            let _ = handle_session_notification(&deferred, app);
        } else {
            tracing::warn!(
                session_id = session_notif.session_id.0.as_ref(),
                "Failed to serialize deferred subagent finish"
            );
        }
    }
    if let Some(outcome) = terminal_outcome {
        return super::super::turn_completion::apply_terminal_outcome(
            outcome, app, parent_id, is_active,
        );
    }
    (changed && is_active) || welcome_changed || summary_redraw
}
/// How every hook health notice ends (`fuigo_hooks::health`). A hook's own `systemMessage` is not one, and a working hook
/// must not show as a warning on the welcome screen.
const HOOK_HEALTH_NOTICE_END: &str = "/hooks for details.";
/// The action line [`show_notice_on_welcome`] puts on the newest notice of the welcome banner.
const WELCOME_NOTICE_ACTION: &str = "Start typing to see";
/// The home session is created behind the welcome screen, so a startup notice for it (a config file or hook that did
/// not load) lands in a scrollback that is off screen until the first keystroke. Put each one on the welcome banner too,
/// the newest ending with how many there are. Returns whether the banner changed; a no-op once a session is on screen.
fn show_notice_on_welcome(app: &mut AppView, id: AgentId, message: &str) -> bool {
    if app.home_session_agent != Some(id) || !matches!(app.active_view, ActiveView::Welcome) {
        return false;
    }
    let count = app.agents.get(&id).map_or(1, |agent| {
        (0..agent.scrollback.len())
            .filter(|&i| {
                matches!(
                    agent.scrollback.get(i).map(|e| &e.block),
                    Some(RenderBlock::System(_))
                ) || matches!(
                    agent.scrollback.get(i).map(|e| &e.block),
                    Some(RenderBlock::SessionEvent(b)) if matches!(&b.event, SessionEvent::HookAnnotation { message } if message.ends_with(HOOK_HEALTH_NOTICE_END))
                )
            })
            .count()
            .max(1)
    });
    let action = if count == 1 {
        format!("{WELCOME_NOTICE_ACTION} it in the session.")
    } else {
        format!("{WELCOME_NOTICE_ACTION} all {count} notices in the session.")
    };
    if app.startup_warnings.iter().any(|w| w.message == message) {
        return false;
    }
    for entry in &mut app.startup_warnings {
        if entry
            .action
            .as_deref()
            .is_some_and(|a| a.starts_with(WELCOME_NOTICE_ACTION))
        {
            entry.action = None;
        }
    }
    // The banner wraps each entry to the screen.
    app.startup_warnings.push(crate::startup::StartupWarning {
        severity: crate::startup::WarningSeverity::Warning,
        message: message.to_owned(),
        action: Some(action),
    });
    true
}
/// Handle an Ferrox Labs session notification that targets a child (subagent) session.
///
/// Events like compaction, retry, and memory flush are emitted by the child's `acp_session` with the *child's* `session_id`.
/// This routes them to the correct child view and updates `SubagentInfo` where appropriate.
pub(super) fn handle_child_session_notification(
    update: FuigoSessionUpdate,
    child_sid: &str,
    event_id: Option<&str>,
    agent: &mut AgentView,
    is_api_key_auth: bool,
) -> bool {
    match update {
        // A subagent's hook runs belong in its own view, exactly as the root's do in the root's
        FuigoSessionUpdate::HookExecution { .. } | FuigoSessionUpdate::HookAnnotation { .. } => {
            agent
                .child_view_for_live_update_mut(child_sid)
                .is_some_and(|child_view| {
                    apply_child_view_session_event(child_view, &update, event_id, is_api_key_auth)
                })
        }
        FuigoSessionUpdate::AutoCompactStarted { .. }
        | FuigoSessionUpdate::AutoCompactCompleted { .. }
        | FuigoSessionUpdate::AutoCompactFailed { .. }
        | FuigoSessionUpdate::AutoCompactCancelled { .. }
        | FuigoSessionUpdate::RetryState(_)
        | FuigoSessionUpdate::MemoryFlushCompleted { .. }
        | FuigoSessionUpdate::MemoryDreamCompleted { .. }
        | FuigoSessionUpdate::MemorySessionSaved { .. } => {
            let mut changed = false;
            if let Some(child_view) = agent.child_view_for_live_update_mut(child_sid) {
                changed =
                    apply_child_view_session_event(child_view, &update, None, is_api_key_auth);
            }
            if let FuigoSessionUpdate::AutoCompactCompleted { tokens_after, .. } = update
                && let Some(info) = agent.subagent_sessions.get_mut(child_sid)
            {
                info.tokens_used = Some(tokens_after);
                if let Some(cw) = info.context_window_tokens.filter(|&cw| cw > 0) {
                    info.context_usage_pct = Some(fuigo_token_estimation::usage_percentage_u8(
                        tokens_after,
                        cw,
                    ));
                }
            }
            changed
        }
        FuigoSessionUpdate::ToolCallDeltaChunk {
            ref name,
            tool_index,
            ..
        } => {
            let Some(child_view) = agent.subagent_views.get_mut(child_sid) else {
                return false;
            };
            if child_view.session.loading_replay {
                return false;
            }
            let row_live = agent
                .subagent_sessions
                .get(child_sid)
                .is_some_and(|info| !info.finished);
            if !row_live {
                return false;
            }
            if !child_view
                .session
                .tracker
                .note_tool_call_arguments_delta(name.as_deref(), tool_index)
            {
                return false;
            }
            let activity_label = subagent_activity_label(child_view);
            sync_subagent_activity(agent, child_sid, activity_label);
            true
        }
        // In the main view: the user set that model, and the subagent's own view may never be opened.
        FuigoSessionUpdate::ModelAutoSwitched {
            previous_model_id,
            new_model_id,
            reason,
        } => {
            agent
                .scrollback
                .push_block(crate::scrollback::block::RenderBlock::session_event(
                    crate::scrollback::blocks::SessionEvent::ModelUnavailable {
                        previous_model_id,
                        new_model_id,
                        reason,
                    },
                ));
            true
        }
        _ => false,
    }
}
/// Apply one Ferrox Labs session event to a child view.
/// The live child routing above and the from-disk child replay (`crate::app::subagent::replay_inherited_updates`) share this rendering.
/// A rebuilt transcript therefore keeps the same compaction/retry markers the live one had.
pub(crate) fn apply_child_view_session_event(
    child_view: &mut AgentView,
    update: &FuigoSessionUpdate,
    event_id: Option<&str>,
    is_api_key_auth: bool,
) -> bool {
    if matches!(
        update,
        FuigoSessionUpdate::HookAnnotation { .. } | FuigoSessionUpdate::HookExecution { .. }
    ) && let Some(id) = event_id
        && !child_view.applied_hook_event_ids.insert(id.to_owned())
    {
        // Already shown: re-delivered live, or replayed from disk by a hydration and then delivered live (see `applied_hook_event_ids`)
        return false;
    }
    if let FuigoSessionUpdate::HookAnnotation { message } = update {
        // A deny's explanation (the one report F045 leaves to the shell) belongs in the child's own view
        if child_view.scrollback.appearance().disable_plugins {
            return false;
        }
        child_view.scrollback.push_block(RenderBlock::session_event(
            SessionEvent::HookAnnotation {
                message: message.clone(),
            },
        ));
        return true;
    }
    if let FuigoSessionUpdate::HookExecution {
        event_name,
        tool_call_id,
        runs,
        ..
    } = update
    {
        // A child view's scrollback carries the parent's appearance, including the plugins-UI switch
        let plugins_ui_disabled = child_view.scrollback.appearance().disable_plugins;
        return apply_hook_execution(
            &mut child_view.session,
            &mut child_view.scrollback,
            event_name,
            tool_call_id.as_deref(),
            runs,
            plugins_ui_disabled,
        );
    }
    let changed = apply_session_event(
        update,
        &mut child_view.session,
        &mut child_view.scrollback,
        is_api_key_auth,
    );
    if let Some(used) = compaction_context_refresh(update) {
        refresh_context_used(child_view, used);
    }
    changed
}
/// Apply a compaction or retry event to a session's activity state and scrollback.
///
/// Shared between the root agent and child (subagent) notification paths.
/// Test-only shim so dispatch tests can replay notification sequences (e.g. `RetryState::Retrying` then `Exhausted`) through the production handler.
/// The Retrying arm clears the `in_flight_prompt` rewind stash, which a fixture setting fields directly would miss.
#[cfg(test)]
pub(crate) fn apply_session_event_for_test(
    update: &FuigoSessionUpdate,
    session: &mut AgentSession,
    scrollback: &mut crate::scrollback::state::ScrollbackState,
) -> bool {
    apply_session_event(update, session, scrollback, false)
}
pub(super) fn apply_session_event(
    update: &FuigoSessionUpdate,
    session: &mut AgentSession,
    scrollback: &mut crate::scrollback::state::ScrollbackState,
    is_api_key_auth: bool,
) -> bool {
    match update {
        FuigoSessionUpdate::AutoCompactStarted { percentage, .. } => {
            tracing::info!("Auto-compact started: {percentage}% context used");
            if session.compact_held_prompt.is_none() {
                session.compact_held_prompt = session.in_flight_prompt.clone();
            }
            session.in_flight_prompt = None;
            session.set_compaction_activity(Some(TurnActivity::AutoCompacting));
            scrollback.push_block(RenderBlock::session_event(
                SessionEvent::CompactionStarted {
                    percentage: *percentage,
                },
            ));
            true
        }
        FuigoSessionUpdate::AutoCompactCompleted {
            tokens_before,
            tokens_after,
            elapsed_ms,
            ..
        } => {
            tracing::info!("Auto-compact completed: {tokens_after} tokens after");
            // An idle compaction sends no Started and ends outside any turn: its line goes in now, with its
            // own count, never held for a later turn's end, and it leaves the held prompt alone.
            let unannounced = unannounced_compaction(session);
            if !unannounced {
                session.set_compaction_activity(None);
                session.compact_held_prompt = None;
            }
            if session.loading_replay || unannounced {
                scrollback.push_block(RenderBlock::session_event(
                    SessionEvent::CompactionCompleted {
                        tokens_before: *tokens_before,
                        tokens_after: *tokens_after,
                        elapsed_ms: *elapsed_ms,
                    },
                ));
            } else {
                session.defer_compaction(*tokens_before, *tokens_after, *elapsed_ms);
            }
            true
        }
        FuigoSessionUpdate::AutoCompactFailed { error } => {
            tracing::error!(error = %error, "Auto-compaction failed");
            session.set_compaction_activity(None);
            scrollback.push_block(RenderBlock::session_event(SessionEvent::CompactionFailed {
                error: error.clone(),
            }));
            true
        }
        FuigoSessionUpdate::AutoCompactCancelled { .. } => {
            tracing::info!("Auto-compact cancelled");
            session.set_compaction_activity(None);
            session.compact_held_prompt = None;
            scrollback.push_block(RenderBlock::session_event(
                SessionEvent::CompactionCancelled,
            ));
            true
        }
        FuigoSessionUpdate::RetryState(retry) => {
            tracing::debug!("Retry state: {retry:?}");
            apply_retry_state(retry, session, scrollback, is_api_key_auth);
            true
        }
        FuigoSessionUpdate::ImageDropped { notes } => {
            let message = notes.join("\n");
            tracing::info!("Image dropped: {message}");
            scrollback.push_block(RenderBlock::system(message));
            true
        }
        FuigoSessionUpdate::HistoryRepaired { message } => {
            tracing::warn!("{message}");
            scrollback.push_block(RenderBlock::system(message.clone()));
            true
        }
        // A refused reference to the saved API key (P133): shown once, as a plain system note.
        FuigoSessionUpdate::ConfigNotice { message } => {
            tracing::warn!("{message}");
            scrollback.push_block(RenderBlock::system(message.clone()));
            true
        }
        _ => false,
    }
}
/// A compaction ends that was never announced (no `AutoCompactStarted`) and is no manual `/compact`: the idle one.
fn unannounced_compaction(session: &AgentSession) -> bool {
    !session.loading_replay
        && !session.compaction_announced()
        && !matches!(
            session.state,
            AgentState::CommandRunning {
                command: crate::app::agent::AgentCommand::Compact,
                ..
            } | AgentState::CommandCancelling {
                command: crate::app::agent::AgentCommand::Compact,
            }
        )
}
/// True if the trailing run of session/system blocks contains a [`SessionEvent::CompactionFailed`].
/// Used so we don't stack a [`SessionEvent::ContextTooLarge`] prompt on top of the compaction handler's "too large to compact" message.
pub(super) fn scrollback_has_recent_compaction_failed(
    scrollback: &crate::scrollback::state::ScrollbackState,
) -> bool {
    use crate::scrollback::block::RenderBlock;
    for idx in (0..scrollback.len()).rev() {
        match scrollback.entry(idx).map(|e| &e.block) {
            Some(RenderBlock::SessionEvent(ev)) => {
                if matches!(ev.event, SessionEvent::CompactionFailed { .. }) {
                    return true;
                }
            }
            Some(RenderBlock::System(_)) => {}
            _ => break,
        }
    }
    false
}
/// Handle an `ImageCompressed` notification.
/// A successful compression is deliberately invisible in the TUI (log-only): it needs no user action.
/// The model-facing `<image_compression_notice>` reminder is attached to the prompt independently.
/// Only the re-encode *fallback* (the oversized original was kept) shows, as a persistent scrollback warning that is rebuilt on session replay.
pub(super) fn apply_image_compressed(
    agent: &mut AgentView,
    images: &[fuigo_shell::extensions::notification::ImageCompressedEntry],
    message: &str,
) -> bool {
    if images.is_empty() {
        tracing::warn!("Image re-encode fallback: {message}");
        agent
            .scrollback
            .push_block(RenderBlock::system(message.to_owned()));
        return true;
    }
    tracing::info!("Image compressed: {message}");
    false
}
pub(super) fn apply_retry_state(
    retry: &fuigo_shell::extensions::notification::RetryState,
    session: &mut AgentSession,
    scrollback: &mut crate::scrollback::state::ScrollbackState,
    is_api_key_auth: bool,
) {
    let mut is_credit_limit = false;
    let mut is_reauth = false;
    use fuigo_shell::extensions::notification::RetryState;
    // P119: every decision below reads the shell's typed verdicts, computed before it replaced any credential in the
    // text. Only a state without verdicts (an older shell, whose text is unscrubbed) is judged by its words.
    let verdicts = retry.verdicts();
    match retry {
        RetryState::Retrying {
            attempt,
            max_retries,
            reason,
            error_type,
            discard_emitted,
            stream_start_ms,
            ..
        } => {
            // P188: the resend replaces what the failed attempt streamed; live and on replay alike
            if *discard_emitted {
                session
                    .tracker
                    .discard_current_response(scrollback, *stream_start_ms);
            }
            session.set_retry_activity(Some(TurnActivity::Retrying {
                attempt: *attempt,
                max_retries: *max_retries,
                reason: reason.clone(),
                error_type: error_type.clone(),
                verdicts: verdicts.cloned(),
            }));
        }
        RetryState::Exhausted {
            attempts,
            reason,
            is_rate_limited: rate_limited,
            error_type,
            ..
        } => {
            session.set_retry_activity(None);
            session.rate_limited = *rate_limited;
            if *rate_limited {
                fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::RateLimitHit {
                    model_id: session
                        .models
                        .current
                        .as_ref()
                        .map(|m| m.0.to_string())
                        .unwrap_or_default(),
                    attempts: *attempts,
                });
            }
            is_credit_limit = verdicts.map_or_else(
                || super::super::dispatch::is_credit_limit_error(None, reason),
                |v| v.credit_limit,
            );
            let is_free_usage = *rate_limited
                && verdicts.map_or_else(
                    || fuigo_shell::sampling::error::is_free_usage_exhausted_error(reason),
                    |v| v.free_usage,
                );
            if is_credit_limit {
                session.credit_limit_blocked = true;
            } else if is_free_usage {
                session.free_usage_blocked = true;
            } else if !*rate_limited
                && verdicts.map_or_else(|| is_reauthable_failure(None, reason), |v| v.reauth)
            {
                is_reauth = true;
                scrollback.push_block(RenderBlock::session_event(SessionEvent::ReAuthRequired));
            } else if *rate_limited {
                let error = crate::app::effects::sanitize_user_error(
                    &format_rate_limited_user_message_with(
                        Some(reason.as_str()),
                        is_api_key_auth,
                        verdicts,
                    ),
                );
                scrollback.push_block(RenderBlock::session_event(SessionEvent::RetryFailed {
                    error,
                    error_type: None,
                }));
            } else {
                // An exhaustion names the kind that ran out of budget when the shell sent one,
                // so an empty-response exhaustion still headlines "Empty response" here.
                scrollback.push_block(RenderBlock::session_event(
                    crate::app::error_display::format_request_failure_typed(
                        None,
                        crate::app::error_display::wire_error_kind(error_type.as_deref()),
                        reason,
                        verdicts,
                    )
                    .into_session_event(),
                ));
            }
        }
        RetryState::Failed {
            error_type,
            message,
            ..
        } => {
            session.set_retry_activity(None);
            let wire = crate::app::error_display::WireErrorType::parse(Some(error_type.as_str()));
            if wire == crate::app::error_display::WireErrorType::EncryptedContentMismatch {
                session.model_incompatible = true;
            }
            is_credit_limit = verdicts.map_or_else(
                || super::super::dispatch::is_credit_limit_error(None, message),
                |v| v.credit_limit,
            );
            if is_credit_limit {
                session.credit_limit_blocked = true;
            } else if verdicts.map_or_else(
                || is_reauthable_failure(Some(error_type.as_str()), message),
                |v| v.reauth,
            ) {
                is_reauth = true;
                scrollback.push_block(RenderBlock::session_event(SessionEvent::ReAuthRequired));
            } else if wire == crate::app::error_display::WireErrorType::DiskFull {
                if !crate::app::dispatch::scrollback_has_recent_disk_full(scrollback) {
                    scrollback.push_block(RenderBlock::session_event(SessionEvent::DiskFull));
                }
            } else if wire == crate::app::error_display::WireErrorType::ContextLength {
                if !scrollback_has_recent_compaction_failed(scrollback) {
                    scrollback
                        .push_block(RenderBlock::session_event(SessionEvent::ContextTooLarge));
                }
            } else if wire == crate::app::error_display::WireErrorType::EncryptedContentMismatch
                || wire == crate::app::error_display::WireErrorType::LegacyAuth
            {
                scrollback.push_block(RenderBlock::session_event(SessionEvent::RetryFailed {
                    error: message.clone(),
                    error_type: Some(error_type.clone()),
                }));
            } else {
                scrollback.push_block(RenderBlock::session_event(
                    crate::app::error_display::format_request_failure_typed(
                        None,
                        Some(wire),
                        message,
                        verdicts,
                    )
                    .into_session_event(),
                ));
            }
        }
    }
    if is_credit_limit {
        fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::CreditLimitHit {
            model_id: session
                .models
                .current
                .as_ref()
                .map(|m| m.0.to_string())
                .unwrap_or_default(),
        });
    } else if !is_reauth {
        session.in_flight_prompt = None;
    }
}
/// Single source of truth for plan-mode state on the pager side.
///
/// The agent emits `CurrentModeUpdate` on every entry and exit.
/// That covers user-driven mode switches (Shift+Tab sends `session/set_mode`).
/// It also covers agent-driven `EnterPlanMode` / `ExitPlanMode` tool calls (mapped by the notification bridge).
///
/// Do not be tempted to infer mode from tool-call titles.
/// Titles incorporate raw model/user input (Grep pattern, Bash command, search query, ...).
/// A substring match would silently brick sessions whenever any tool happens to mention `enter_plan_mode`.
///
/// Returns `true` when a `CurrentModeUpdate` was processed so the caller can refresh open settings modals after the per-agent borrow releases.
pub(super) fn detect_plan_mode_change(update: &acp::SessionUpdate, agent: &mut AgentView) -> bool {
    use fuigo_tools::types::SessionMode;
    let acp::SessionUpdate::CurrentModeUpdate(cmu) = update else {
        return false;
    };
    let mode = SessionMode::from_id(cmu.current_mode_id.0.as_ref());
    let was_active = agent.plan_mode_active;
    let now_active = mode.is_plan();
    // A plan this window did not ask to leave is over, so its remembered mode is not for a later plan.
    if was_active && !now_active && agent.plan_mode_pending != Some(false) {
        agent.permission_before_plan = None;
    }
    agent.plan_mode_active = now_active;
    agent.plan_mode_pending = None;
    if was_active != now_active {
        tracing::info!(
            mode_id = %cmu.current_mode_id.0,
            plan_active = now_active,
            "Plan mode state updated (from CurrentModeUpdate)"
        );
    }
    true
}
