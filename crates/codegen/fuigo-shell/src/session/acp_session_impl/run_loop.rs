//! The session actor's main loop (`run_session`): command dispatch, the idle timer arms, and the free helpers only the loop consumes.
#![allow(clippy::items_after_test_module)]
use super::*;
use fuigo_telemetry::instrument_task;
use fuigo_telemetry::region::Parent;
use fuigo_telemetry::session_end::{self, Phase, SharedSessionEndTimer};
/// The `YoloToggled` event to emit after `set_yolo_mode(requested)`: `Some(actual)` only on a real change.
/// Callers MUST pass the post-call state read back via `is_yolo_mode()`, never the request.
/// Under the always-approve pin the manager clamps a requested ON to OFF, so reporting the request would announce a turn-on that never happened.
pub(super) fn yolo_toggle_report(was: bool, actual: bool) -> Option<bool> {
    (was != actual).then_some(actual)
}
/// How many images the "no longer sent" note announces for an `ImageBudget` event.
/// `evicted` is recounted from the whole history for every request, so a byte-limit eviction is announced once, when it
/// first starts (`left_out_before == 0`); a count-limit eviction announces each increase.
pub(super) fn images_to_announce(
    evicted: usize,
    left_out_before: usize,
    byte_trigger: bool,
) -> usize {
    if byte_trigger && left_out_before > 0 {
        0
    } else {
        evicted.saturating_sub(left_out_before)
    }
}
#[cfg(test)]
mod images_to_announce_tests {
    use super::images_to_announce;
    #[test]
    fn byte_limit_announces_only_the_first_eviction() {
        assert_eq!(images_to_announce(3, 0, true), 3);
        assert_eq!(images_to_announce(4, 3, true), 0);
        assert_eq!(images_to_announce(9, 4, true), 0);
    }
    #[test]
    fn count_limit_announces_every_increase() {
        assert_eq!(images_to_announce(4, 0, false), 4);
        assert_eq!(images_to_announce(8, 4, false), 4);
        assert_eq!(images_to_announce(8, 8, false), 0);
    }
}
#[cfg(test)]
mod yolo_toggle_report_tests {
    use super::yolo_toggle_report;
    /// A pin-clamped enable (requested ON but actual stays OFF) reports no change, so no spurious "turned on" event/telemetry is emitted.
    /// Real flips report the actual new state.
    #[test]
    fn reports_actual_state_change_only() {
        assert_eq!(yolo_toggle_report(false, false), None);
        assert_eq!(yolo_toggle_report(false, true), Some(true));
        assert_eq!(yolo_toggle_report(true, false), Some(false));
        assert_eq!(yolo_toggle_report(true, true), None);
    }
}
/// Best-effort removal of this session's scratch staging on teardown.
/// A no-op in builds without a scratch producer.
fn cleanup_session_scratch(_session: &SessionActor) {}

/// How long after session start the first dream check runs: 30 s, or `FUIGO_MEMORY_DREAM_STARTUP_SECS` when it holds a
/// whole number of seconds (a test seam: it lets a test see the startup dream without waiting half a minute).
pub(super) fn startup_dream_delay(env: Option<&str>) -> std::time::Duration {
    std::time::Duration::from_secs(env.and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(30))
}

#[cfg(test)]
mod startup_dream_delay_tests {
    use super::startup_dream_delay;
    use std::time::Duration;

    #[test]
    fn defaults_to_thirty_seconds_and_accepts_whole_seconds() {
        assert_eq!(startup_dream_delay(None), Duration::from_secs(30));
        assert_eq!(startup_dream_delay(Some("")), Duration::from_secs(30));
        assert_eq!(startup_dream_delay(Some("soon")), Duration::from_secs(30));
        assert_eq!(startup_dream_delay(Some("2")), Duration::from_secs(2));
        assert_eq!(startup_dream_delay(Some(" 5 ")), Duration::from_secs(5));
    }
}
#[cfg(test)]
mod permission_mode_order_tests {
    use super::{PermissionModeChange, SessionActor};

    /// The lock `actor`'s mode changes and marker writes are ordered under.
    fn order(actor: &SessionActor) -> &tokio::sync::Mutex<()> {
        &actor.permission_mode_order
    }

    /// The order is per session. One session holding its order (a slow session folder) never stalls another
    /// session's mode change.
    #[tokio::test(flavor = "current_thread")]
    async fn one_sessions_order_never_stalls_another() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let actor = || async {
                    let (gateway_tx, _grx) = tokio::sync::mpsc::unbounded_channel();
                    let (persistence_tx, _prx) = tokio::sync::mpsc::unbounded_channel();
                    crate::session::acp_session::support::create_test_actor(
                        0,
                        256_000,
                        85,
                        gateway_tx,
                        persistence_tx,
                    )
                    .await
                };
                let (slow, other) = (actor().await, actor().await);
                let _held = order(&slow).lock().await;
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    other.set_permission_mode(Some(PermissionModeChange::Yolo(true))),
                )
                .await
                .expect("another session's mode change does not wait on this session's order");
                assert!(other.permissions.is_yolo_mode());
            })
            .await;
    }
}
/// Bound on joining a cancelled SessionStart hook task at session end.
const DEFERRED_START_CANCEL_JOIN: std::time::Duration = std::time::Duration::from_millis(500);
/// The SessionStart hook runs on its own local task so `session/new` and the first prompt do not
/// wait on the command loop behind it. Session end cancels it and joins (bounded) before
/// SessionEnd hooks fire, so a cancelled start never reports after the end.
pub(super) struct DeferredStart {
    cancel: tokio_util::sync::CancellationToken,
    task: Option<tokio_util::task::AbortOnDropHandle<()>>,
}
impl DeferredStart {
    pub(super) fn new() -> Self {
        Self {
            cancel: tokio_util::sync::CancellationToken::new(),
            task: None,
        }
    }
    fn arm(&mut self, handle: tokio::task::JoinHandle<()>) {
        let handle = tokio_util::task::AbortOnDropHandle::new(handle);
        if self.cancel.is_cancelled() {
            drop(handle);
            return;
        }
        self.task = Some(handle);
    }
    async fn seal_and_join(&mut self) {
        self.cancel.cancel();
        if let Some(mut start) = self.task.take() {
            tokio::select! {
                biased;
                _ = &mut start => {}
                _ = tokio::time::sleep(DEFERRED_START_CANCEL_JOIN) => {}
            }
        }
    }
}
/// SessionEnd hooks and stop dispatch.
/// Shared so the channel-closed and Shutdown paths cannot drift on hook ordering (memory save still runs after this).
pub(super) async fn fire_session_end_hooks(
    session: &SessionActor,
    reason: &str,
    timer: &SharedSessionEndTimer,
    start: &mut DeferredStart,
) {
    let span = session_end::span(Phase::Hooks);
    start.seal_and_join().await;
    let envelope = session.fire_hook(
        fuigo_hooks::event::HookEventName::SessionEnd,
        None,
        fuigo_hooks::event::HookPayload::SessionEnd {
            reason: reason.to_string(),
            subagent_type: session.subagent_type_label(),
            turn_count: None,
            tool_call_count: None,
        },
    );
    // Bind the registry clone first so the `RefCell` borrow ends before the awaits below.
    let registry = session.hook_registry.borrow().clone();
    if let Some(registry) = registry {
        let _dispatch = session_end::timed_child(timer, Phase::HooksDispatch, span.span());
        if session
            .tool_context
            .process_scope
            .as_ref()
            .is_some_and(fuigo_tools::util::ProcessScope::is_closed)
        {
            detach_session_end_hooks(
                registry,
                envelope,
                session.session_info.id.0.to_string(),
                session.hook_resolved_workspace_root.clone(),
            );
            let _stop = session_end::timed_child(timer, Phase::HooksStop, span.span());
            session.dispatch_session_end_stop(reason).await;
            return;
        }
        let ctx = session.hook_run_ctx();
        let results = fuigo_hooks::dispatcher::dispatch_non_blocking(
            &registry,
            fuigo_hooks::event::HookEventName::SessionEnd,
            &envelope,
            &ctx,
        )
        .await;
        session
            .send_hook_execution("session_end", None, None, None, &results)
            .await;
    }
    let _stop = session_end::timed_child(timer, Phase::HooksStop, span.span());
    session.dispatch_session_end_stop(reason).await;
}
/// F13: run SessionEnd command hooks for a session that has already left residency.
///
/// Close, idle-unload and delete take the session out of residency first, and that closes its
/// process scope (`take_session` killpg's every tree in it) before the actor drains `Shutdown`. A
/// hook enrolled in the closed scope is killed on the spot, so it never ran. These hooks run instead
/// on their own thread, enrolled in the process-global scope: each is still bounded by its own
/// timeout (the runner killpg's its group then), the process-exit reaper still killpg's one that is
/// running, and the actor returns at once, so close keeps its budget and its answers. The thread
/// holds no session state, the session writer least of all: a hook is a user command that writes
/// to paths the user chose.
fn detach_session_end_hooks(
    registry: Arc<fuigo_hooks::discovery::HookRegistry>,
    envelope: fuigo_hooks::event::HookEventEnvelope,
    session_id: String,
    workspace_root: String,
) {
    let spawned = std::thread::Builder::new()
        .name("fuigo-session-end-hooks".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(error) => {
                    tracing::warn!(%error, "SessionEnd hooks not run: no runtime for the detached dispatch");
                    return;
                }
            };
            runtime.block_on(async {
                let ctx = fuigo_hooks::runner::RunContext {
                    session_id: &session_id,
                    workspace_root: &workspace_root,
                    process_scope: Some(fuigo_tools::util::global_process_scope().clone()),
                    // Detached after the session ended: its MCP servers may be gone, so `mcp_tool` hooks fail open here.
                    mcp: None,
                    model: None,
                };
                let results = fuigo_hooks::dispatcher::dispatch_non_blocking(
                    &registry,
                    fuigo_hooks::event::HookEventName::SessionEnd,
                    &envelope,
                    &ctx,
                )
                .await;
                tracing::debug!(session_id = %session_id, hooks = results.len(), "detached SessionEnd hooks finished");
            });
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "SessionEnd hooks not run: the detached dispatch thread did not start");
    }
}
/// Cancel the feedback sync loop, drain/sync under exit budgets, persist background-task state, and drop scratch.
/// Owns the single final signal sync via [`FeedbackManager::shutdown`]; the sync loop cancel arm does not sync.
///
/// `FeedbackManager::shutdown` short-circuits force_sync/drain when telemetry is off or the session is empty with nothing pending.
async fn finish_session_exit_feedback(session: &SessionActor, timer: &SharedSessionEndTimer) {
    let span = session_end::span(Phase::Feedback);
    if let Some(cancel) = &session.sync_loop_cancel {
        cancel.cancel();
    }
    {
        let _drain = session_end::timed_child(timer, Phase::FeedbackDrain, span.span());
        session
            .feedback_manager
            .shutdown(session.upload_queue.get())
            .await;
    }
    if !session.startup_hints.is_subagent {
        let _tasks = session_end::timed_child(timer, Phase::BackgroundTasksSave, span.span());
        session.persist_resume_status().await;
    }
    cleanup_session_scratch(session);
}
impl SessionActor {
    /// Admits or refuses a finished task's wake under the state lock, so an interactive cancel cannot race the admission.
    pub(super) async fn admit_task_completion_wake(
        &self,
        origin: &super::PromptOrigin,
        admission: TaskWakeAdmission,
    ) -> Option<TaskWakeFallback> {
        let TaskWakeAdmission {
            respond_to,
            fallback,
        } = admission;
        let super::PromptOrigin::TaskCompleted { task_id } = origin else {
            return respond_to.send(true).is_ok().then_some(fallback);
        };
        let gate_suppressed = self
            .tool_context
            .task_wake_suppressed
            .as_ref()
            .is_some_and(|gate| gate.get());
        let mut state = self.state.lock().await;
        let state_suppressed = state.notifications_suppressed;
        let admitted = !gate_suppressed && !state_suppressed;
        if !admitted {
            Self::push_task_wake_fallback(&mut state, fallback);
            drop(state);
            fuigo_telemetry::unified_log::info(
                "shell.task_wake.actor_admission",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "task_id": task_id,
                    "gate": gate_suppressed,
                    "state": state_suppressed,
                    "admitted": false,
                })),
            );
            let _ = respond_to.send(false);
            return None;
        }
        if respond_to.send(true).is_err() {
            Self::push_task_wake_fallback(&mut state, fallback);
            return None;
        }
        drop(state);
        fuigo_telemetry::unified_log::info(
            "shell.task_wake.actor_admission",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "task_id": task_id,
                "gate": gate_suppressed,
                "state": state_suppressed,
                "admitted": true,
            })),
        );
        Some(fallback)
    }
}
async fn shutdown_workflows(session: &SessionActor, timer: &SharedSessionEndTimer) {
    // Snapshot the live workflows before cancel_all turns them terminal (first snapshot wins)
    if !session.startup_hints.is_subagent {
        session.persist_resume_status().await;
    }
    let span = session_end::span(Phase::Workflows);
    {
        let _drain = session_end::timed_child(timer, Phase::WorkflowsDrain, span.span());
        if let Err(run_ids) = session
            .workflow_manager
            .lock()
            .await
            .cancel_all_and_drain(std::time::Duration::from_secs(7))
            .await
        {
            tracing::warn!(
                ?run_ids,
                "workflow shutdown completed with interrupted runs"
            );
        }
    }
    let _persist = session_end::timed_child(timer, Phase::WorkflowsPersist, span.span());
    let (respond_to, ack) = tokio::sync::oneshot::channel();
    if session
        .notifications
        .persistence_tx
        .send(PersistenceMsg::FlushAndAck { respond_to })
        .is_err()
    {
        tracing::warn!("workflow shutdown persistence channel closed before flush");
        return;
    }
    match tokio::time::timeout(std::time::Duration::from_secs(2), ack).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(error))) => {
            tracing::warn!(%error, "workflow shutdown persistence flush failed")
        }
        Ok(Err(_)) => {
            tracing::warn!("workflow shutdown persistence actor dropped flush ack")
        }
        Err(_) => tracing::warn!("workflow shutdown persistence flush timed out"),
    }
}
/// Deliver the `retry_state` mirrors queued after the loop left its select.
///
/// The session-end writes (`turn_end_queue.flush()`, the memory pipeline, `shutdown_workflows`'
/// persistence flush, `turn_end_queue.drain()`) all run inside a teardown arm, so a disk-full they
/// raise is queued on `event_rx` with nothing left to poll it: returning dropped the receiver and
/// the notice died there. `PersistenceActor::mark_disk_full` latches per episode, so it is never
/// re-emitted. The `_fuigo` rail goes straight to the gateway and was never affected; this is the
/// only rail a stock ACP client reads.
///
/// Only the mirror is delivered. Every other queued event wants a loop that is already gone, and
/// all of them were dropped on this path before this drain existed too.
///
/// The alternative -- sending the teardown mirror straight to the gateway, as it did before it was
/// queued -- was rejected: the persistence actor sees only a failed write and cannot tell teardown
/// from a live turn, so that direct send would have to come back for every disk-full, re-opening
/// the ordering the queued mirror closed for answer text still inside the merge window.
///
/// Best effort at one point in time, not a barrier: a mirror the persistence actor queues after
/// this returns is still lost. The window is now that actor's processing lag, not all of teardown.
async fn deliver_queued_retry_status_mirrors(
    session: &SessionActor,
    event_rx: &mut mpsc::UnboundedReceiver<SessionEvent>,
    replay_buffer: &mut ReplayBuffer,
) {
    while let Ok(event) = event_rx.try_recv() {
        if matches!(
            event,
            SessionEvent::RetryStatusMirror(_) | SessionEvent::OrderedFuigo(_)
        ) {
            session.handle_session_event(event, replay_buffer).await;
        }
    }
}
async fn log_session_ended(session: &SessionActor) {
    let model_id = session.current_model_id().await;
    if let Some(signals) = session.signals_handle().snapshot().await {
        fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::SessionEnded {
            duration_secs: session.session_start.elapsed().as_secs(),
            turn_count: signals.turn_count as u64,
            tool_call_count: signals.tool_call_count as u64,
            compaction_count: signals.compaction_count as u64,
            model_id,
        });
    }
}
const SESSION_END_EMIT_BUDGET: Duration = Duration::from_secs(1);
async fn emit_session_end_timings(timer: &SharedSessionEndTimer, is_subagent: bool) {
    if is_subagent {
        return;
    }
    let mut event = fuigo_telemetry::events::SessionEndTimings::default();
    timer.write_event_phases(&mut event);
    event.total_ms = Some(timer.elapsed_ms());
    let _ = tokio::time::timeout(
        SESSION_END_EMIT_BUDGET,
        fuigo_telemetry::session_ctx::log_event_now(event),
    )
    .await;
}
/// The deferred startup jobs, owned by the run loop so a session ending mid-startup aborts them instead of leaving them detached.
struct StartupTasks {
    _mcp_init_prompt_promote: crate::util::AbortOnDrop,
    _context_snapshot: Option<crate::util::AbortOnDrop>,
}
impl StartupTasks {
    fn spawn(
        session: &Arc<SessionActor>,
        completion_tx: mpsc::UnboundedSender<super::turn_task::TurnCompletionMsg>,
    ) -> Self {
        let session_for_mcp = session.clone();
        let mcp_init_prompt_promote =
            crate::util::AbortOnDrop(tokio::task::spawn_local(async move {
                session_for_mcp.ensure_mcp_tools_initialized().await;
                SessionActor::maybe_start_running_task(session_for_mcp.clone(), completion_tx)
                    .await;
            }));
        let context_snapshot = if session.startup_hints.is_subagent {
            tracing::info!("session_context_snapshot: skipped (subagent)");
            None
        } else {
            let s = session.clone();
            Some(crate::util::AbortOnDrop(tokio::task::spawn_local(
                instrument_task!("session.context_snapshot", Parent::Inherit, async move {
                    s.wait_for_mcp_initialized().await;
                    s.emit_session_context_snapshot().await;
                }),
            )))
        };
        Self {
            _mcp_init_prompt_promote: mcp_init_prompt_promote,
            _context_snapshot: context_snapshot,
        }
    }
}
/// A change to a session's approval mode, as requested (the setter applies the pin and the Auto gate).
pub(super) enum PermissionModeChange {
    Yolo(bool),
    Auto(bool),
    /// An owner load flagged `fuigo/permissionModeFromCli`, after its mode was applied: stores the mode the session runs
    /// in, `ask` included.
    FromCli,
}
impl SessionActor {
    /// The one path that changes a session's effective approval mode. It applies `change` and stores
    /// the mode the session then runs in (after the pin and the Auto gate) when the stored marker differs. `None` changes
    /// nothing and stores the mode the session started in (a command-line flag, a headless resume, the default).
    pub(super) async fn set_permission_mode(&self, change: Option<PermissionModeChange>) {
        let at_start = change.is_none();
        let explicit = matches!(change, Some(PermissionModeChange::FromCli))
            || (at_start && self.startup_hints.explicit_permission_mode);
        // Only the owner's spawn stores its start mode; a foreign load never loosens the stored one.
        if at_start && self.startup_hints.foreign_start {
            return;
        }
        let _order = self.permission_mode_order.lock().await;
        match change {
            Some(PermissionModeChange::Yolo(enabled)) => self.permissions.set_yolo_mode(enabled),
            Some(PermissionModeChange::Auto(enabled)) => self.permissions.set_auto_mode(enabled),
            Some(PermissionModeChange::FromCli) | None => {}
        }
        // A subagent runs under its parent's grant (`AllowAll` reads as always-approve) and is never resumed on its own.
        if self.is_chat_kind || self.startup_hints.is_subagent {
            return;
        }
        let mode = crate::session::persistence::effective_permission_mode(&self.permissions);
        let stored = crate::session::persistence::stored_permission_mode(&self.session_info).await;
        // No marker, and an older build's `default`, read as ask, except at the start of an explicit command-line mode
        // which stores even `ask` over them.
        let stored_mode = if explicit {
            stored.as_deref()
        } else {
            Some(
                crate::session::persistence::restorable_permission_mode(stored.as_deref())
                    .unwrap_or("ask"),
            )
        };
        if stored_mode == Some(mode) {
            return;
        }
        if let Err(e) =
            crate::session::persistence::write_permission_mode_marker(&self.session_info, mode)
                .await
        {
            tracing::warn!(session = %self.session_info.id.0, "could not record the session's approval mode: {e}");
        }
    }
    async fn apply_yolo_mode(self: &Arc<Self>, enabled: bool) {
        let was = self.permissions.is_yolo_mode();
        self.set_permission_mode(Some(PermissionModeChange::Yolo(enabled)))
            .await;
        // Report the ACTUAL state, not the request
        // Under the always-approve pin the manager clamps a requested ON to OFF
        // Emitting `enabled` would then announce a turn-on that never happened
        let actual = self.permissions.is_yolo_mode();
        if let Some(enabled) = yolo_toggle_report(was, actual) {
            self.emit_event(crate::session::events::Event::YoloToggled { enabled });
        }
    }
    async fn apply_auto_mode(self: &Arc<Self>, enabled: bool) {
        // Feature gate: a runtime request to enable auto is honored only when the feature is enabled
        // A client notification can't bypass the gate
        let enabled = enabled && crate::util::config::auto_permission_mode_enabled_from_disk();
        self.set_permission_mode(Some(PermissionModeChange::Auto(enabled)))
            .await;
        if enabled {
            self.wire_permission_auto_llm_classifier().await;
        } else {
            self.permissions.set_llm_side_query_wired(false);
        }
    }
}
pub(super) async fn run_session(
    session: Arc<SessionActor>,
    mut cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
    mut chat_state_event_rx: mpsc::UnboundedReceiver<fuigo_chat_state::ChatStateEvent>,
    mut event_rx: mpsc::UnboundedReceiver<SessionEvent>,
    fs_notify_config: Option<ClientFsConfig>,
    codebase_indexes: std::sync::Arc<parking_lot::Mutex<CodebaseIndexManager>>,
    index_root: std::path::PathBuf,
    mut fs_watch_caps: fs_watch::FsWatchCapabilities,
) {
    // P189: link a subagent to its parent so a parked root quiesces the whole tree; forgets the session's park on exit.
    let _quiesce_guard = crate::session::quiesce::SessionGuard::new(
        session.session_info.id.0.as_ref(),
        session.startup_hints.parent_session_id.as_deref(),
    );
    crate::session::workflow::manager::WorkflowManager::arm_limits(
        &session.workflow_manager,
        session.models_manager.clone(),
    )
    .await;
    session.announce_guard_kept_feature_off().await;
    if let Some(reminder) =
        super::reminders::startup_changed_files(session.startup_hints.run.as_ref())
    {
        session
            .queue_changed_files_reminder(Some(reminder), None)
            .await;
    }
    let (completion_tx, mut completion_rx) =
        mpsc::unbounded_channel::<super::turn_task::TurnCompletionMsg>();
    let mut turn_end_queue = super::turn_end_hooks::TurnEndQueue::spawn(session.clone());
    tracing::debug!("fs_notify_config: {:?}", fs_notify_config);
    let mut replay_buffer = ReplayBuffer::new(session.buffering_settings.clone());
    let event_tx_for_flush_timer = session.event_tx.clone();
    let buffering_flush_interval = replay_buffer.max_wait_duration_ms();
    if let Some(buffering_flush_interval) = buffering_flush_interval {
        tokio::task::spawn_local(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(std::cmp::max(
                20,
                buffering_flush_interval * 2,
            )));
            loop {
                interval.tick().await;
                let _ =
                    event_tx_for_flush_timer.send(SessionEvent::FlushReplay { respond_to: None });
            }
        });
    }
    let _workflow_watch = crate::config::watcher::ProjectDiscoveryWatcher::start(
        &session.session_info.cwd_path(),
        &crate::util::fuigo_home::fuigo_home(),
    )
    .map(|(mut watcher, mut changes)| {
        let session = session.clone();
        tokio::task::spawn_local(async move {
            while let Some(change) = changes.recv().await {
                watcher.refresh_new_dirs();
                match change {
                    crate::config::watcher::DiscoveryChange::Skills => {
                        session.reload_skills_from_disk().await;
                    }
                    crate::config::watcher::DiscoveryChange::Workflows => {
                        session.send_available_commands_update().await;
                    }
                }
            }
        })
    });
    fs_watch_caps.scheduler =
        !session.startup_hints.is_subagent && session.scheduler_handle_live.get().is_some();
    session.init_hook_watch(&mut fs_watch_caps);
    let _stop_hook_watch = session.hook_watch.borrow().cancel.clone().drop_guard();
    let _fs_watch: Option<fs_watch::FsWatchHandle> = if fs_watch_caps.needs_tree_watcher() {
        let deps = fs_watch::FsWatchDeps::from_session(
            &session,
            fs_notify_config.clone(),
            codebase_indexes.clone(),
            index_root.clone(),
        );
        tracing::debug!(?fs_watch_caps, "fs-notify: spawning");
        Some(fs_watch::spawn(fs_watch::FsWatchPlan::build(
            fs_watch_caps,
            deps,
        )))
    } else {
        if !fs_watch_caps.needs_watcher() {
            tracing::debug!("fs-notify: skipped (no consumers)");
        }
        None
    };
    {
        let s = session.clone();
        tokio::task::spawn_local(async move { s.maybe_notify_git_branch().await });
    }
    tokio::task::spawn_local(super::status_line::run_status_emitter(Arc::downgrade(
        &session,
    )));
    let liveness_watchers_enabled = {
        let user_cfg = crate::config::load_effective_config().ok();
        let requirements = crate::agent::config::read_requirements_toml();
        crate::util::config::resolve_mcp_liveness_watchers(
            requirements.as_ref(),
            user_cfg.as_ref(),
            None,
        )
    };
    let _elicitation_coordinator = if !session.startup_hints.is_subagent {
        let elicit_inbox = fuigo_mcp::elicitation::ElicitationInbox::new();
        {
            let mut mcp_state = session.mcp_state.lock().await;
            mcp_state.set_elicitation_tx(Some(elicit_inbox.clone()));
        }
        Some(
            crate::session::mcp_elicitation::spawn_elicitation_coordinator(
                elicit_inbox,
                session.notifications.gateway.clone(),
                session.session_info.id.clone(),
                session.pending_interactions.clone(),
                std::rc::Rc::clone(&session.attach_non_interactive),
            ),
        )
    } else {
        None
    };
    if !session.startup_hints.is_subagent {
        let (event_tx, event_rx) =
            tokio::sync::mpsc::unbounded_channel::<fuigo_mcp::servers::McpClientEvent>();
        {
            let mut mcp_state = session.mcp_state.lock().await;
            mcp_state.set_client_event_tx(Some(event_tx));
        }
        let dispatcher_session_id = session.session_info.id.0.to_string();
        let dispatcher_cwd = session.session_info.cwd_path();
        let dispatcher_gateway = session.notifications.gateway.clone();
        let dispatcher_mcp_state = Arc::clone(&session.mcp_state);
        let shutdown_state = crate::session::mcp_dispatcher::new_shutdown_state();
        let restart_actions: Option<std::rc::Rc<dyn crate::session::mcp_restart::RestartActions>> =
            if liveness_watchers_enabled {
                let auto_restart_enabled = {
                    let user_cfg = crate::config::load_effective_config().ok();
                    let requirements = crate::agent::config::read_requirements_toml();
                    crate::util::config::resolve_mcp_auto_restart(
                        requirements.as_ref(),
                        user_cfg.as_ref(),
                        None,
                    )
                };
                if auto_restart_enabled {
                    Some(std::rc::Rc::new(SessionRestartActions::new(
                        session.clone(),
                        Arc::clone(&shutdown_state),
                    )))
                } else {
                    None
                }
            } else {
                None
            };
        // `tools/list_changed` re-lists run one at a time, off the dispatcher; a weak handle so this task
        // does not keep the session alive.
        let (relist_tx, mut relist_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        // Init queues a re-list here for a server whose `list_changed` arrived while it was still cached.
        session.mcp_state.lock().await.relist_tx = Some(relist_tx.clone());
        let relist_session = Arc::downgrade(&session);
        tokio::task::spawn_local(async move {
            while let Some(server) = relist_rx.recv().await {
                let Some(session) = relist_session.upgrade() else {
                    break;
                };
                session.relist_mcp_server_tools(&server).await;
            }
        });
        tokio::task::spawn_local(async move {
            crate::session::mcp_dispatcher::run_dispatcher_with_relist(
                dispatcher_session_id,
                event_rx,
                dispatcher_gateway,
                dispatcher_mcp_state,
                shutdown_state,
                restart_actions,
                dispatcher_cwd,
                Some(relist_tx),
            )
            .await;
        });
    }
    let _startup_tasks = StartupTasks::spawn(&session, completion_tx.clone());
    let mut model_switch_rx = session.models_manager.subscribe_model_switch();
    let _ = *model_switch_rx.borrow_and_update();
    let idle_flush_sleep = match session.idle_flush_timeout {
        Some(timeout) => tokio::time::sleep(timeout),
        None => tokio::time::sleep(std::time::Duration::MAX),
    };
    tokio::pin!(idle_flush_sleep);
    let dream = session.memory.dream_config;
    let mut startup_dream_pending = dream.enabled || dream.pager_auto_default;
    let dream_check_sleep = tokio::time::sleep(if startup_dream_pending {
        startup_dream_delay(
            std::env::var("FUIGO_MEMORY_DREAM_STARTUP_SECS")
                .ok()
                .as_deref(),
        )
    } else {
        std::time::Duration::MAX
    });
    // Dropping the actor loop aborts its dream task, releasing the OS guard and HTTP future.
    struct DreamTask(Option<tokio::task::JoinHandle<()>>);
    impl Drop for DreamTask {
        fn drop(&mut self) {
            if let Some(task) = &self.0 {
                task.abort();
            }
        }
    }
    let mut dream_task = DreamTask(None);
    tokio::pin!(dream_check_sleep);
    let mut deferred_start = DeferredStart::new();
    // A session that spawns, resumes or loads in a mode other than its stored one stores it before
    // the first command, so the marker never lags the mode the session runs in.
    session.set_permission_mode(None).await;
    if session.local_screen().is_some() {
        if cfg!(all(windows, target_arch = "aarch64")) {
            session.tell_config_notice("Only desktop control is available on Windows ARM.".into());
        } else if cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some() {
            session
                .tell_config_notice("Wayland can restrict window access and desktop input.".into());
        }
    }
    // The as-you-type suggestion in flight: a newer one replaces it.
    let mut ai_suggest: Option<tokio::task::JoinHandle<()>> = None;
    // How many older images the last request left out; every request reports its own count, the user hears of a rise.
    let mut images_left_out = 0;
    loop {
        tokio::select! {
                biased;
                // Idle flush timer fired: run background flush
                _ = &mut idle_flush_sleep, if session.idle_flush_timeout.is_some()
                    && session.memory.is_enabled()
                    && !session.memory.is_flushing.load(std::sync::atomic::Ordering::Relaxed) => {
                    // Skip if no new messages since last idle flush
                    let current_len = session.chat_state_handle.get_conversation_len().await;
                    let last_len = session.last_idle_flush_conversation_len
                        .load(std::sync::atomic::Ordering::Relaxed);
                    if current_len > last_len {
                        tracing::info!(target: fuigo_telemetry::memory_log::TARGET,
                            "MEMORY_IDLE_FLUSH: timer fired (conversation {last_len} → {current_len})");
                        session.last_idle_flush_conversation_len
                            .store(current_len, std::sync::atomic::Ordering::Relaxed);
                        tokio::task::spawn_local({
                            let session = session.clone();
                            async move {
                                if !session.run_memory_flush("interval", None).await {
                                    tracing::info!(target: fuigo_telemetry::memory_log::TARGET,
                                        "MEMORY_IDLE_FLUSH: skipped — another flush already in progress");
                                }
                            }
                        });
                    } else {
                        tracing::debug!(target: fuigo_telemetry::memory_log::TARGET,
                            "MEMORY_IDLE_FLUSH: skipped, no new messages since last flush (len={current_len})");
                    }
                    // Reset for next idle period
                    if let Some(timeout) = session.idle_flush_timeout {
                        idle_flush_sleep.as_mut().reset(tokio::time::Instant::now() + timeout);
                    }
                }
                // Dream check timer: periodically run dream consolidation
                _ = &mut dream_check_sleep, if (startup_dream_pending || session.dream_check_timeout.is_some())
                    && (dream.enabled || (dream.pager_auto_default && session.pager_dream()))
                    && session.memory.is_enabled() => {
                    tracing::debug!(target: fuigo_telemetry::memory_log::TARGET,
                        "MEMORY_DREAM_CHECK: timer fired");
                    startup_dream_pending = false;
                    if dream_task.0.as_ref().is_none_or(|task| task.is_finished()) {
                        dream_task.0 = Some(tokio::task::spawn_local({
                            let session = session.clone();
                            async move { session.maybe_run_dream().await; }
                        }));
                    }
                    if let Some(timeout) = session.dream_check_timeout {
                        dream_check_sleep.as_mut().reset(tokio::time::Instant::now() + timeout);
                    }
                }
                // Layer-3 LazinessDetector: zero the per-session nudge counter whenever the user switches models
                // The cap is per-(session, model); switching is a deliberate user action that resets expectations
                // `.changed()` only resolves on switches AFTER subscription, so there is no stored-permit hazard
                changed = model_switch_rx.changed() => {
                    if changed.is_ok() {
                        let new_gen = *model_switch_rx.borrow_and_update();
                        session.handle_model_switch_for_laziness(new_gen).await;
                    }
                }
                // Events from the ChatStateActor that the session loop must react to
                event = chat_state_event_rx.recv() => {
                    match event {
                        Some(fuigo_chat_state::ChatStateEvent::ConversationReset { new_len }) => {
                            // Reset idle-flush counter so next idle period flushes the new state.
                            session.last_idle_flush_conversation_len
                                .store(new_len, std::sync::atomic::Ordering::Relaxed);
                            // Reset the first-turn injection check after compaction; it re-searches only if no block persisted
                            session.memory.context_injected
                                .store(false, std::sync::atomic::Ordering::Relaxed);
                        }
                        Some(fuigo_chat_state::ChatStateEvent::ImageBudget {
                            body_bytes,
                            trigger_bytes,
                            reclaim_target_bytes,
                            inline_images,
                            needs_image_compaction,
                            evicted,
                            body_bytes_after,
                        }) => {
                            // Log to the unified log so image eviction can be verified locally
                            fuigo_telemetry::unified_log::info(
                                "shell.image_budget",
                                Some(session.session_info.id.0.as_ref()),
                                Some(serde_json::json!({
                                    "body_bytes": body_bytes,
                                    "body_bytes_after": body_bytes_after,
                                    "trigger_bytes": trigger_bytes,
                                    "reclaim_target_bytes": reclaim_target_bytes,
                                    "inline_images": inline_images,
                                    "images_remaining": inline_images.saturating_sub(evicted),
                                    "needs_image_compaction": needs_image_compaction,
                                    "evicted": evicted,
                                })),
                            );
                            let newly_left_out =
                                images_to_announce(evicted, images_left_out, needs_image_compaction);
                            images_left_out = evicted;
                            if newly_left_out > 0 {
                                session
                                    .send_fuigo_notification(FuigoSessionUpdate::ImageDropped {
                                        notes: vec![format!(
                                            "{newly_left_out} older image(s) are no longer sent to the model, to keep \
                                             each request within its limit. Attach an image again if it is still needed."
                                        )],
                                    })
                                    .await;
                            }
                        }
                        Some(fuigo_chat_state::ChatStateEvent::PromptIndexChanged { .. }) |
                        Some(fuigo_chat_state::ChatStateEvent::TokensUpdated { .. }) => {
                            // Prompt index and token updates are informational; consumers query the actor directly when they need them
                        }
                        None => {
                            // Actor shut down; no more events
                        }
                    }
                }
                maybe_event = event_rx.recv() => {
                    if let Some(event) = maybe_event {
                        session.handle_session_event(event, &mut replay_buffer).await;
                    }
                }
                maybe_cmd = cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else {
                        session.hook_watch.borrow_mut().stop();
                        session.finish_screen(true).await;
                        // ── session_end (channel-closed path) ────────
                        // Queued reports first, so an earlier turn's report precedes the session-end `Stop`
                        // Hooks fire BEFORE memory auto-save
                        let end_timer = session_end::SessionEndTimer::new_shared();
                        turn_end_queue.flush().await;
                        fire_session_end_hooks(&session, "channel_closed", &end_timer, &mut deferred_start).await;
                        session
                            .run_session_end_memory_pipeline(
                                "channel closed, session summary saved",
                                &end_timer,
                            )
                            .await;
                        if let Some(notification) = replay_buffer.flush() {
                            session.emit_buffered(notification).await;
                        }
                        log_session_ended(&session).await;
                        shutdown_workflows(&session, &end_timer).await;
                        turn_end_queue.drain().await;
                        finish_session_exit_feedback(&session, &end_timer).await;
                        emit_session_end_timings(&end_timer, session.startup_hints.is_subagent)
                            .await;
                        deliver_queued_retry_status_mirrors(
                            &session,
                            &mut event_rx,
                            &mut replay_buffer,
                        )
                        .await;
                        return;
                    };

                    match cmd {
                        SessionCommand::Initialize { system_prompt } => {
                            session.initialize(system_prompt).await;
                            let s = session.clone();
                            let handle = tokio::task::spawn_local(instrument_task!(
                                "session.prefix_task",
                                Parent::Inherit,
                                async move { s.build_prefix_background().await }
                            ));
                            session.deferred_prefix.arm(handle);
                        }
                        SessionCommand::ReplaceSystemPrompt { system_prompt } => {
                            session.handle_replace_system_prompt(system_prompt).await;
                        }
                        SessionCommand::EmitStatusSnapshot => {
                            session.emit_status_snapshot_detached();
                        }
                        SessionCommand::RestorePlanApproval => {
                            // Spawn the restored plan-approval round-trip so the command loop is not blocked on the open-ended user decision
                            //
                            // Detaching the handle is safe: the task lives on this session's `LocalSet` and is dropped when the session ends
                            // Dropping it cancels the `request_plan_approval` future and clears `awaiting` via the guard
                            // `resume_plan_approval` also self-guards against a concurrent or duplicate restore via `pending_interactions`
                            // The hold is taken here, before the next command can queue and start a turn
                            let hold = super::tool_calls::PlanRestoreHold::new(session.clone());
                            let s = session.clone();
                            let completion_tx = completion_tx.clone();
                            tokio::task::spawn_local(async move {
                                s.resume_plan_approval_held(completion_tx, hold).await;
                            });
                        }
                        SessionCommand::TitleRenamed { manual } => {
                            session.on_title_renamed(manual);
                        }
                        SessionCommand::GetToolOverrides { respond_to } => {
                            let _ = respond_to.send(session.effective_tool_overrides());
                        }
                        SessionCommand::SetToolOverrides { overrides } => {
                            session.set_tool_overrides(overrides);
                        }
                        SessionCommand::Prompt { prompt_id, prompt_blocks, prompt_mode, artifact_upload_ctx, client_identifier, screen_mode, verbatim, traceparent, json_schema, send_now, admission, origin, peer_terminal, tool_overrides_update, respond_to, prompt_admitted, persist_ack, parsed_prompt_tx } => {
                            let (actor_admitted, task_wake_fallback) = match admission {
                                Some(admission) => {
                                    let fallback = session
                                        .admit_task_completion_wake(&origin, admission)
                                        .await;
                                    (fallback.is_some(), fallback)
                                }
                                None => (true, None),
                            };
                            if !actor_admitted {
                                SessionActor::respond_removed_prompt(respond_to);
                                continue;
                            }
                            session.ensure_prefix_ready().await;
                            // Clear suppression: the user is re-engaging
                            // Synthetic auto-wake prompts skip this; the user has not actually re-engaged, so post-cancel suppression must hold
                            if origin.is_user_reengagement() {
                                if let Some(gate) = &session.tool_context.task_wake_suppressed {
                                    gate.set(false);
                                }
                                let mut state = session.state.lock().await;
                                state.notifications_suppressed = false;
                                if state.take_hook_block_hold() {
                                    fuigo_telemetry::unified_log::info(
                                        "shell.prompt.hook_block_hold_released",
                                        Some(session.session_info.id.0.as_ref()),
                                        Some(serde_json::json!({ "reason": "user_intake" })),
                                    );
                                }
                                fuigo_telemetry::unified_log::info(
                                    "shell.task_wake.gate_cleared",
                                    Some(session.session_info.id.0.as_ref()),
                                    Some(serde_json::json!({ "reason": "user_intake" })),
                                );
                                // Layer-3 LazinessDetector wake: bump the monotonic counter
                                // Any classifier poll-loop already running snapshots a stale value and aborts
                                // Synthetic prompts (NotificationDrain, GoalSummary, auto-wake) are not real user input and must NOT bump it
                                // `AcqRel` (not bare `Release`): `fetch_add` is a read-modify-write
                                // `AcqRel` publishes our write and synchronizes the read half
                                // A reader chaining off the returned counter value then sees all prior writes from other threads
                                // Costs nothing on x86, costs little on ARM
                                session
                                    .user_input_generation
                                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                            }
                            if origin.is_synthetic() {
                                let state = session.state.lock().await;
                                let has_running = state.running_task.is_some();
                                let queue_depth = state.pending_inputs.len();
                                drop(state);
                                tracing::info!(
                                    prompt_id = %crate::session::cron_fire_tickets::loggable_prompt_id(&prompt_id),
                                    has_running_task = has_running,
                                    queue_depth = queue_depth,
                                    "auto-wake: session actor received synthetic prompt"
                                );
                            }
                            let (trace_gcs_config, artifact_tracker) = match artifact_upload_ctx {
                                Some(tu) => (Some(tu.gcs_config), Some(tu.artifact_tracker)),
                                None => (None, None),
                            };
                            let unpark_prompt_id = prompt_id.clone();
                            let cancel_for_send_now = session
                                .queue_input(QueueInputRequest {
                                    prompt_blocks,
                                    prompt_id,
                                    input_origin: InputOrigin::new(origin).with_peer_terminal(peer_terminal),
                                    prompt_mode,
                                    trace_gcs_config,
                                    artifact_tracker,
                                    client_identifier,
                                    screen_mode,
                                    verbatim,
                                    json_schema,
                                    send_now,
                                    task_wake_fallback,
                                    tool_overrides_update,
                                    respond_to,
                                    persist_ack,
                                    parsed_prompt_tx,
                                    initial_child_prompt_ready: prompt_admitted,
                                    traceparent,
                                })
                                .await;
                            if !cancel_for_send_now && session.screen.as_ref().is_some_and(|s| s.busy())
                                && crate::util::config::follow_up_steer_enabled().await
                            {
                                session.promote_queued_as_interjections().await;
                            }
                            // P189: an implicit unpark (this prompt arrived on a parked session) kept the session from
                            // starting its own turns until the prompt was queued; it is queued now, ahead of any deferred wake.
                            crate::session::quiesce::finish_unpark_on_prompt(session.session_info.id.0.as_ref(), &unpark_prompt_id);
                            // A scheduled fire never finishes the unpark: it waits (off the loop) until no park entry is left.
                            if crate::extensions::session_park::is_scheduled_fire_id(&unpark_prompt_id) {
                                session.wake_scheduled_rows_after_park(completion_tx.clone());
                            }
                            // An unsettled cancel means another finalization owns the turn; its release will re-kick the queue.
                            let settled = if cancel_for_send_now {
                                session
                                    .cancel_turn_for_send_now(&mut replay_buffer)
                                    .await
                                    .settled
                            } else {
                                true
                            };
                            if settled {
                                SessionActor::maybe_start_running_task(session.clone(), completion_tx.clone()).await;
                            }
                        }
                        SessionCommand::ParentAgentMessage {
                            delivery,
                            receipt_sink,
                            parent_telemetry_ctx,
                            respond_to,
                        } => {
                            session
                                .admit_parent_agent_message(
                                    delivery,
                                    receipt_sink,
                                    parent_telemetry_ctx,
                                    respond_to,
                                    completion_tx.clone(),
                                )
                                .await;
                        }
                        SessionCommand::PeerMessage { envelope, origin, respond_to, slot: _slot, probe } => {
                            let outcome = if probe && origin.is_some() {
                                crate::session::peer_admission::PeerSubmit::Invalid
                            } else if probe {
                                session.probe_peer_watch(*envelope).await
                            } else {
                                session.submit_peer_message_with_origin(*envelope, origin, completion_tx.clone()).await
                            };
                            let _ = respond_to.send(outcome);
                        }
                        SessionCommand::PeerAdmission { cmd, respond_to } => {
                            let reply = session.handle_peer_admin(cmd, completion_tx.clone()).await;
                            let _ = respond_to.send(reply);
                        }
                        SessionCommand::SessionMode { session_mode, responds_to } => {
                            session.handle_session_mode(session_mode).await;
                            let _ = responds_to.send(());
                        }
                        SessionCommand::SetSessionModel { sampling_config, use_concise, is_family_switch, apply_prompt_override, skip_prompt_rewrite, auto_compact_threshold, context_window_selection, supported_context_windows, auto, origin_auto, catalog_key, responds_to } => {
                            let updated_model_id = session.handle_set_session_model(sampling_config, use_concise, is_family_switch, apply_prompt_override, skip_prompt_rewrite, auto_compact_threshold, crate::session::ContextWindowSwitch { selection: context_window_selection, supported: supported_context_windows, auto, origin_auto }, catalog_key).await;
                            let _ = responds_to.send(updated_model_id);
                        }
                        // Off the actor loop: a switch hook may run up to its timeout, and cancels must still land.
                        SessionCommand::PreModelSwitch { switch, responds_to } => {
                            let session = session.clone();
                            tokio::task::spawn_local(async move {
                                let _ = responds_to.send(session.handle_pre_model_switch(switch).await);
                            });
                        }
                        SessionCommand::PostModelSwitch { switch } => {
                            let session = session.clone();
                            tokio::task::spawn_local(async move { session.handle_post_model_switch(switch).await });
                        }
                        SessionCommand::SetReasoningEffort { effort, stands_in, catalog_key, responds_to } => {
                            let result = session.handle_set_reasoning_effort(effort, stands_in, catalog_key).await;
                            let _ = responds_to.send(result);
                        }
                        SessionCommand::RebuildAgentForDefinition { definition, responds_to } => {
                            let outcome = session.handle_rebuild_agent_for_definition(definition).await
                                .map(|()| crate::session::agent_rebuild::reported_tool_names(
                                    session.agent.borrow().tool_bridge(),
                                    session.rebuild_spec.mcp_configured.load(std::sync::atomic::Ordering::Relaxed),
                                ));
                            let _ = responds_to.send(outcome);
                        }
                        SessionCommand::OverrideModelName { model_name, extra_headers, context_window } => {
                            // Update the actor's SamplingConfig model, headers, and context window
                            if let Some(mut cfg) = session.chat_state_handle.get_sampling_config().await {
                                tracing::info!(
                                    target: SESSION_LOG,
                                    session_id = %session.session_info.id,
                                    old_model = %cfg.model,
                                    new_model = %model_name,
                                    extra_header_count = extra_headers.len(),
                                    old_context_window = cfg.context_window.get(),
                                    new_context_window = ?context_window.map(|cw| cw.get()),
                                    "OVERRIDE_MODEL: changing model name in sampling config"
                                );
                                // Update signals so primaryModelId and modelsUsed reflect the override, not the agent default (e.g. "grok-4.5").
                                // set_primary_model also adds to models_used.
                                session.signals_handle().set_primary_model(&model_name);
                                session.invalidate_model_state();
                                cfg.model = model_name.clone();
                                session.compaction.density.take();
                                // The lifetime belongs to the model entry, not to the session.
                                cfg.prompt_cache_ttl = session
                                    .models_manager
                                    .catalog_entry(&model_name)
                                    .and_then(|entry| entry.prompt_cache_ttl);
                                cfg.extra_headers.extend(extra_headers);
                                if let Some(cw) = context_window
                                    && session.compaction.context_window_override.is_none()
                                {
                                    cfg.context_window = cw;
                                }
                                session.chat_state_handle.update_sampling_config(cfg);

                                let existing = session.chat_state_handle.get_credentials().await;
                                if let Some(r) = crate::agent::config::try_resolve_model_credentials(model_name.as_str(), existing.api_key.as_deref()) {
                                    session.chat_state_handle.update_credentials(fuigo_chat_state::Credentials {
                                        api_key: r.api_key,
                                        auth_type: r.auth_type,
                                        alpha_test_key: existing.alpha_test_key,
                                        client_version: existing.client_version,
                                    });
                                }
                            }
                        }
                        SessionCommand::ReplaceApiKey { old, new } => {
                            let model = session.chat_state_handle.get_sampling_config().await.map(|c| c.model);
                            let mut credentials = session.chat_state_handle.get_credentials().await;
                            // The same string can also be a model's own key, which stays.
                            if credentials.api_key.as_deref() == Some(old.as_str())
                                && !model.is_some_and(|m| crate::agent::config::model_keeps_own_key(&m))
                            {
                                credentials.api_key = Some(new);
                                session.chat_state_handle.update_credentials(credentials);
                                session.invalidate_model_state();
                            }
                        }
                        SessionCommand::GetCurrentModel { responds_to } => {
                            let model = session.chat_state_handle.get_sampling_config().await
                                .map(|c| c.model)
                                .unwrap_or_default();
                            let _ = responds_to.send(model);
                        }
                        SessionCommand::GetCurrentPromptMode { responds_to } => {
                            let mode = *session.current_prompt_mode.lock();
                            let _ = responds_to.send(mode);
                        }
                        SessionCommand::GetModelMetadata { responds_to } => {
                            let id = session.chat_state_handle.get_last_model_metadata().await;
                            let _ = responds_to.send(id);
                        }
                        SessionCommand::GetSessionInfo { responds_to } => {
                            let info = session.build_session_info().await;
                            let _ = responds_to.send(info);
                        }
                        SessionCommand::BackgroundForegroundCommand { tool_call_id, respond_to } => {
                            let result = session.tool_bridge_handle()
                                .background_foreground_command(&tool_call_id)
                                .await;
                            let _ = respond_to.send(result);
                        }
                        SessionCommand::KillBackgroundTask { task_id, source, park, respond_to } => {
                            // A park's kill queued before an unpark/withdraw is dropped, not run late.
                            let stale = park
                                .as_ref()
                                .is_some_and(|p| !crate::session::quiesce::run_if_current(p, || {}));
                            if stale {
                                let _ = respond_to.send(Err("park no longer current".to_string()));
                            } else {
                                let result = session.tool_bridge_handle()
                                    .kill_background_task(&task_id, source)
                                    .await
                                    .map_err(|e| e.to_string());
                                let _ = respond_to.send(result);
                            }
                        }
                        SessionCommand::ControlScheduler { action, respond_to } => {
                            let result = if session.startup_hints.is_subagent {
                                Err("scheduler controls require the owning session".into())
                            } else if let crate::extensions::task::SchedulerControl::ReleaseFileFire { id } = &action {
                                session.release_file_fire(id).await;
                                Ok(String::new())
                            } else {
                                action.execute(session.scheduler_handle_live.clone()).await
                            };
                            let _ = respond_to.send(result);
                        }
                        SessionCommand::DeleteScheduledTask { task_id, respond_to } => {
                            let result = session.tool_bridge_handle()
                                .delete_scheduled_task(&task_id)
                                .await
                                .map_err(|e| e.to_string());
                            let _ = respond_to.send(result);
                        }
                        SessionCommand::ListTasks { respond_to } => {
                            let result = session.tool_bridge_handle()
                                .list_tasks()
                                .await;
                            let _ = respond_to.send(result);
                        }
                        SessionCommand::GetHooksList { respond_to } => {
                            let hooks = crate::extensions::hooks::current_hook_infos(
                                session.hook_registry.borrow().as_deref(),
                                &session.session_info.id.0,
                                &session.hook_resolved_workspace_root,
                            );

                            // Report the folder-trust verdict so the flag matches the gated registry built above
                            let project_trusted =
                                crate::agent::folder_trust::project_scope_allowed(
                                    &session.session_info.cwd_path(),
                                );

                            let _ = respond_to.send(fuigo_hooks_plugins_types::HooksListResponse {
                                hooks,
                                project_trusted,
                                load_errors: session.hook_load_errors.borrow().clone(),
                            });
                        }
                        SessionCommand::HooksAction { action, respond_to } => {
                            let outcome = session.handle_hooks_action(action).await;
                            let _ = respond_to.send(outcome);
                        }
                        SessionCommand::NotifyPluginUpdates { updates } => {
                            session
                                .send_fuigo_notification(
                                    FuigoSessionUpdate::PluginUpdatesInstalled { updates },
                                )
                                .await;
                        }
                        SessionCommand::PluginsAction { action, respond_to } => {
                            let outcome = session.handle_plugins_action(action).await;
                            let _ = respond_to.send(outcome);
                        }
                        SessionCommand::PluginsList { respond_to } => {
                            let _ = respond_to.send(session.plugin_registry.borrow().clone());
                        }
                        SessionCommand::DispatchNotificationHook {
                            notification_type,
                            message,
                            title,
                            level,
                        } => {
                            session
                                .dispatch_notification_hook(
                                    &notification_type,
                                    message,
                                    title,
                                    level,
                                )
                                .await;
                        }
                        SessionCommand::DropMonitorNotifications { task_id } => {
                            // Discard this task's pending and mid-turn-buffered monitor events
                            // A TaskCompleted auto-wake is then the sole signal the model sees for a natural exit
                            {
                                let mut state = session.state.lock().await;
                                state.pending_notifications.retain(|n| {
                                    !matches!(
                                        &n.source,
                                        NotificationSource::MonitorEvent { task_id: tid }
                                            if tid == &task_id
                                    )
                                });
                            }
                            if let Some(buffer) = &session.tool_context.monitor_event_buffer {
                                let dropped = buffer.drain_matching(|e| e.task_id == task_id);
                                if !dropped.is_empty() {
                                    tracing::debug!(
                                        task_id = %task_id,
                                        dropped = dropped.len(),
                                        "dropped buffered monitor events after TaskCompleted auto-wake"
                                    );
                                }
                            }
                        }
                        SessionCommand::QueueChangedFiles { task_id, prompt, paths } => {
                            // A "run now" fire has no paths and no reminder, but its run still ends with its turn.
                            let reminder = super::reminders::changed_files_reminder(&paths);
                            session.queue_changed_files_reminder(reminder, Some((task_id, prompt))).await;
                        }
                        SessionCommand::InjectNotification { prompt_id, prompt_blocks, priority, source } => {
                            let is_turn_active = session
                                .session_turn_active
                                .load(std::sync::atomic::Ordering::SeqCst);

                            if is_turn_active && priority == NotificationPriority::Next {
                                // Mid-turn and `Next` priority: push to the shared buffer for the turn loop's `inject_pending_monitor_events`
                                if let Some(buffer) = &session.tool_context.monitor_event_buffer {
                                    let non_text_count = prompt_blocks.iter().filter(|b| !matches!(b, acp::ContentBlock::Text(_))).count();
                                    if non_text_count > 0 {
                                        tracing::debug!(
                                            non_text_count,
                                            "Non-text content blocks dropped in mid-turn monitor event routing"
                                        );
                                    }

                                    let event_text = prompt_blocks
                                        .iter()
                                        .filter_map(|b| {
                                            if let acp::ContentBlock::Text(t) = b {
                                                Some(t.text.clone())
                                            } else {
                                                None
                                            }
                                        })
                                        .collect::<Vec<_>>()
                                        .join("\n");

                                    let task_id = source.task_id().to_owned();

                                    // Cap to prevent unbounded growth during long tool calls.
                                    const MAX_BUFFER_EVENTS: usize = 50;
                                    buffer.push_capped(
                                        fuigo_tools::implementations::fuigo_build::monitor::types::MonitorEventNotification {
                                            task_id: task_id.clone(),
                                            event_text,
                                            // Tag with this session's id so the shared (leader-mode) buffer drains show it only here
                                            // The bridge guard guarantees this event is owned by this session
                                            owner_session_id: Some(
                                                session.session_info.id.0.to_string(),
                                            ),
                                        },
                                        MAX_BUFFER_EVENTS,
                                    );

                                    tracing::debug!(
                                        task_id = %task_id,
                                        "Routed monitor event to mid-turn buffer"
                                    );
                                }
                            } else {
                                {
                                    let mut state = session.state.lock().await;
                                    SessionActor::push_pending_notification(
                                        &mut state,
                                        PendingNotification {
                                            prompt_id,
                                            prompt_blocks,
                                            priority,
                                            source,
                                        },
                                    );
                                }
                                SessionActor::maybe_drain_notifications(session.clone(), completion_tx.clone()).await;
                            }
                        }
                        SessionCommand::RecordGoalTurnTaskIds { task_ids } => {
                            session.record_reparented_goal_turn_task_ids(task_ids);
                        }
                        SessionCommand::RemoveQueuedPrompt { id, expected_version, owner } => {
                            // Releases below are gated on the handler reporting a real mutation: a stale/foreign no-op is not re-engagement
                            if session.handle_remove_queued_prompt(&id, expected_version, owner.as_deref()).await {
                                session.release_hook_block_hold("queue_remove").await;
                            }
                            // Re-kick: delete-while-editing keeps the hold until remove clears it.
                            SessionActor::maybe_start_running_task(session.clone(), completion_tx.clone()).await;
                        }
                        SessionCommand::ReorderQueue { ordered_ids } => {
                            if session.handle_reorder_queue(&ordered_ids).await {
                                session.release_hook_block_hold("queue_reorder").await;
                            }
                            SessionActor::maybe_start_running_task(session.clone(), completion_tx.clone()).await;
                        }
                        SessionCommand::ResumeStoppedQueue => {
                            let mut state = session.state.lock().await;
                            if state.hook_block_hold == HookBlockHold::Stopped {
                                state.hook_block_hold = HookBlockHold::Ready;
                                state.notifications_suppressed = false;
                                if let Some(gate) = &session.tool_context.task_wake_suppressed {
                                    gate.set(false);
                                }
                                session.broadcast_queue_changed(&state);
                                drop(state);
                                SessionActor::maybe_start_running_task(session.clone(), completion_tx.clone()).await;
                            }
                        }
                        SessionCommand::ClearQueue { owner } => {
                            if session.handle_clear_queue(owner.as_deref()).await {
                                session.release_hook_block_hold("queue_clear").await;
                            }
                            SessionActor::maybe_start_running_task(session.clone(), completion_tx.clone()).await;
                        }
                        SessionCommand::EditQueuedPrompt { id, new_text, editor } => {
                            // Re-kick so a previously held front can start.
                            if session.handle_edit_queued_prompt(&id, new_text, editor.as_deref()).await {
                                session.release_hook_block_hold("queue_edit").await;
                            }
                            SessionActor::maybe_start_running_task(session.clone(), completion_tx.clone()).await;
                        }
                        SessionCommand::HoldEdit { id } => {
                            // insert (not entry/or_insert): re-entering edit after a dropped release must refresh the TTL stamp
                            session.handle_hold_edit(id).await;
                        }
                        SessionCommand::ReleaseEdit { id } => {
                            // No hook-hold release: ReleaseEdit also fires on a cancelled editor, and a peek is not re-engagement
                            // The save path (EditQueuedPrompt) releases.
                            session.handle_release_edit(&id).await;
                            // Unblocks an editable front that was parked under edit hold.
                            SessionActor::maybe_start_running_task(session.clone(), completion_tx.clone()).await;
                        }
                        SessionCommand::InterjectQueuedPrompt { id, expected_version, owner, new_text } => {
                            // Send-now: the handler promoted the row; cancel the running turn and start it.
                            let send_now = session.handle_interject_queued_prompt(&id, expected_version, owner.as_deref(), new_text).await;
                            // An unsettled cancel means another finalization owns the turn; its release will re-kick the queue.
                            let settled = if send_now.cancel_running_turn {
                                session
                                    .cancel_turn_for_send_now(&mut replay_buffer)
                                    .await
                                    .settled
                            } else {
                                true
                            };
                            if settled && send_now.mutated {
                                session.release_hook_block_hold("queue_interject").await;
                            }
                            if settled {
                                SessionActor::maybe_start_running_task(session.clone(), completion_tx.clone()).await;
                            }
                        }
                        SessionCommand::Cancel(options) => {
                            // Flush the actor-owned replay buffer before tearing down the running turn
                            // Chunks still pending at cancel (notably AgentThoughtChunk reasoning text) then get committed to updates.jsonl
                            // A long reasoning stream's tail can sit in the buffer when the user hits Ctrl+C
                            // It must reach disk before the trace upload snapshots the session directory
                            // Mirrors the pattern in `FlushComplete` below.
                            if let Some(notification) = replay_buffer.flush() {
                                session.emit_buffered(notification).await;
                            }
                            let mut stopped = session.pending_interjections.drain_all();
                            stopped.retain(|entry| entry.stopped_row.is_some());
                            // Do not abort turn summary here
                            // Summaries spawn only after a successful turn, so a summary call still running describes that prior success
                            // Cancel targets the current turn; the prior summary line shows until replaced, so it should still finish
                            // New real prompts and rewind abort separately
                            let is_rewind = matches!(
                                &options.history,
                                crate::session::CancelHistoryDisposition::RewindIfNoOutput { .. }
                            );
                            let discard_buffered_rows = options.kill_background_tasks;
                            let cancel = session.cancel_running_task(options).await;
                            if cancel.turn_stopped {
                                // An aborted drain restores its older batch first.
                                let mut restored = session
                                    .pending_interjections
                                    .drain_matching(|entry| entry.stopped_row.is_some());
                                restored.append(&mut stopped);
                                session.hold_stopped_interjections(restored).await;
                            } else if cancel.settled && discard_buffered_rows {
                                for entry in stopped {
                                    if let Some(item) = entry.stopped_row {
                                        SessionActor::respond_removed_prompt(item.respond_to);
                                    }
                                }
                            } else {
                                session.pending_interjections.restore_front(stopped);
                            }
                            // A rewind settles on its own rail (`settled` stays false), so it still gets the post-cancel kick.
                            // An unsettled non-rewind cancel lost the finalization claim; the owner's release re-kicks the queue.
                            if cancel.settled || is_rewind {
                                // Auto-pause the active goal so timers stop and the pager shows "paused" instead of "active"
                                // Shared with the doom-loop and back-off paths via `auto_pause_goal_if_active`
                                session
                                    .auto_pause_goal_if_active(
                                        crate::session::goal_tracker::GoalPauseReason::User,
                                    )
                                    .await;
                                // Kick any already-queued prompt; the aborted task can't send the completion message it would otherwise wait for
                                SessionActor::maybe_start_running_task(session.clone(), completion_tx.clone()).await;
                                // An armed barrier must outlive the cancel; only a clear one lets queued notifications drain
                                if cancel.barrier == super::cancel::WakeBarrier::Clear {
                                    SessionActor::maybe_drain_notifications(
                                        session.clone(),
                                        completion_tx.clone(),
                                    )
                                    .await;
                                }
                                if cancel.turn_stopped {
                                    session.emit_session_idle_if_idle().await;
                                }
                            }
                        }
                        SessionCommand::CompactSession { user_context, respond_to } => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                let compact_session = s.run_user_compact(user_context).await;
                                let _ = respond_to.send(compact_session);
                            });
                        }
                        SessionCommand::ReloadPlugins { registry } => {
                            // Eager fan-out: a plugin was added/removed/reloaded in another session
                            // Adopt the pushed snapshot so this session's hooks, MCP, skills, and the client's slash-command catalog match
                            // This is the same refresh the originating session gets, so switching here needs no lazy refetch
                            // Subagents inherit the parent registry
                            if !session.startup_hints.is_subagent {
                                // Fan-outs rebuild without per-session `_meta.pluginDirs`; re-merge this session's own dirs before adopting
                                let registry = session.preserve_session_plugin_dirs(registry);
                                session.apply_plugin_registry_snapshot(registry).await;
                            }
                        }
                        SessionCommand::ReloadHooks => {
                            // Re-discover the session's project hooks on the now-flipped folder-trust verdict (e.g. after a trust grant).
                            // Reuses the same path as `/hooks reload`; subagents inherit via the parent
                            // Run INLINE on the serialized command loop (not a spawned task) like `ReloadPlugins`
                            // `reload_hooks_impl` mutates `hook_registry`
                            // Spawning would race turn tasks; inline on the loop it is serialized with every other command
                            if !session.startup_hints.is_subagent {
                                let _ = session.reload_hooks_impl().await;
                            }
                        }
                        SessionCommand::RefreshSkillBaseline => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                let cwd = s.tool_context.cwd.key();
                                let skills_config = crate::util::config::load_config().await.skills;
                                let pr = s.plugin_registry.borrow().clone();
                                let project_trusted = crate::agent::folder_trust::project_scope_allowed(
                                    s.tool_context.cwd.as_path(),
                                );
                                let new_skills = fuigo_agent::prompt::skills::list_skills_with_plugins(
                                    Some(&cwd),
                                    &skills_config,
                                    pr.as_deref(),
                                    s.rebuild_spec.compat,
                                    project_trusted,
                                )
                                .await;
                                tracing::info!(skills = new_skills.len(), "refreshed skill baseline after bundle sync");
                                let bridge = s.agent.borrow().tool_bridge().clone();
                                bridge.update_skill_baseline(new_skills).await;
                                if let Some(effects) = bridge.apply_pending_skill_update().await {
                                    s.apply_skill_update_effects(effects).await;
                                }
                            });
                        }
                        SessionCommand::FlushMemory { respond_to } => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                if s.memory.is_enabled() {
                                    let did_flush = s.run_memory_flush("user_requested", None).await;
                                    let _ = respond_to.send(Ok(did_flush));
                                } else {
                                    let _ = respond_to.send(Err(
                                        crate::acp_error::invalid_request("memory is not enabled for this session".to_string())
                                    ));
                                }
                            });
                        }
                        SessionCommand::SetSwitchAuto { auto } => {
                            session.last_switch_auto.set(auto);
                            if auto {
                                session.cap_window_for_auto_switch().await;
                            }
                        }
                        SessionCommand::SetYoloMode { enabled } => {
                            tracing::info!("Session received SetYoloMode: {}", enabled);
                            session.apply_yolo_mode(enabled).await;
                        }
                        SessionCommand::SetAutoMode { enabled } => {
                            tracing::info!("Session received SetAutoMode: {}", enabled);
                            session.apply_auto_mode(enabled).await;
                        }
                        SessionCommand::ApplyStoredPermissionMode => {
                            // A foreign load started this actor in its default without storing it; the
                            // owner's load runs the stored mode. Read here, behind every mode change queued before.
                            if session.startup_hints.foreign_start
                                && let Some(mode) = crate::session::persistence::restorable_permission_mode(
                                    crate::session::persistence::stored_permission_mode(&session.session_info)
                                        .await
                                        .as_deref(),
                                )
                            {
                                session.apply_yolo_mode(mode == "always-approve").await;
                                session.apply_auto_mode(mode == "auto").await;
                            }
                        }
                        SessionCommand::StorePermissionMode { yolo, auto } => {
                            session.apply_yolo_mode(yolo).await;
                            session.apply_auto_mode(auto).await;
                            session.set_permission_mode(Some(PermissionModeChange::FromCli)).await;
                        }
                        SessionCommand::GetPermissionMode { respond_to } => {
                            let _ = respond_to.send(crate::session::persistence::effective_permission_mode(
                                &session.permissions,
                            ));
                        }
                        SessionCommand::ResetPermissionState => {
                            session.permissions.reset_state();
                            tracing::info!(
                                session_id = %session.session_info.id,
                                "Permission state reset via notification"
                            );
                        }
                        SessionCommand::Rewind { request, respond_to } => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                let result = s.handle_rewind(request).await;
                                let _ = respond_to.send(result);
                            });
                        }
                        SessionCommand::RepairHistory { dry_run, respond_to } => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                let result = s.handle_repair_history(dry_run).await;
                                let _ = respond_to.send(result);
                            });
                        }
                        SessionCommand::GetRewindPoints { respond_to } => {
                            let response = session.get_rewind_points().await;
                            let _ = respond_to.send(response);
                        }
                        SessionCommand::RewindUndo { run, respond_to } => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                let _ = respond_to.send(s.handle_rewind_undo(run).await);
                            });
                        }
                        SessionCommand::GetRewindFileCounts { respond_to } => {
                            let _ = respond_to.send(session.rewind_file_counts().await);
                        }
                        SessionCommand::ReconcileRewindTracker { target_prompt_index } => {
                            session.merge_rewind_tracker_from(target_prompt_index).await;
                        }
                        SessionCommand::AcquireImageStripRewrite { respond_to } => {
                            let guard = session.image_strip_rewrite_barrier.lock_rewind().await;
                            let _ = respond_to.send(guard);
                        }
                        SessionCommand::InvalidateImageStripsForRewind { respond_to } => {
                            session.cancel_active_sampling_requests();
                            session.cancel_pending_image_strips_for_rewind();
                            let _ = respond_to.send(());
                        }
                        SessionCommand::FuigoSessionNotification { notification } => {
                            session.handle_fuigo_session_notification(notification).await;
                        }
                        SessionCommand::RecordSubagentUsage {
                            by_model,
                            parent_prompt_id,
                            incomplete,
                            respond_to,
                        } => {
                            session
                                .handle_record_subagent_usage_command(
                                    &by_model,
                                    parent_prompt_id.as_deref(),
                                    incomplete,
                                    respond_to,
                                )
                                .await;
                        }
                        SessionCommand::MarkSubagentUsageNotApplied {
                            parent_prompt_id,
                            respond_to,
                        } => {
                            session
                                .handle_mark_subagent_usage_not_applied_command(
                                    parent_prompt_id.as_deref(),
                                    respond_to,
                                )
                                .await;
                        }
                        SessionCommand::ErrorPathUsageFallback {
                            prompt_id,
                            respond_to,
                        } => {
                            let pid = prompt_id.or_else(|| {
                                session
                                    .current_prompt_id
                                    .lock()
                                    .ok()
                                    .and_then(|g| g.clone())
                            });
                            let usage = match pid.as_deref() {
                                Some(id) => session.error_path_usage_fallback(id).await,
                                None => {
                                    match session.chat_state_handle.try_get_prompt_usage().await {
                                        Ok(ledger) => {
                                            crate::extensions::notification::PromptUsage::for_error_path(
                                                ledger.as_ref(),
                                                false,
                                            )
                                        }
                                        Err(()) => {
                                            crate::extensions::notification::PromptUsage::for_error_path(
                                                None, true,
                                            )
                                        }
                                    }
                                }
                            };
                            let _ = respond_to.send(usage);
                        }
                        SessionCommand::SetNextTraceTurn {
                            next_trace_turn,
                            request_id,
                        } => {
                            let _ =
                                session.notifications.persistence_tx.send(PersistenceMsg::NextTraceTurn {
                                    next_trace_turn,
                                    request_id,
                                });
                        }
                        SessionCommand::NoteInterruptedTurn { turn } => {
                            session.push_or_queue_system_reminder(&turn.model_reminder());
                            tracing::info!(
                                trace_turn = ?turn.trace_turn,
                                prompt_id = %turn.prompt_id,
                                "Injected interrupted-turn reminder for the model"
                            );
                        }
                        SessionCommand::NotifyHistoryRepaired { notice } => {
                            session
                                .send_fuigo_notification(FuigoSessionUpdate::HistoryRepaired {
                                    message: notice,
                                })
                                .await;
                        }
                        SessionCommand::NotifyConfigNotice { notice } => {
                            // Not persisted: each session start announces what is refused now, so a replayed
                            // transcript never carries (and re-announces) a stale copy.
                            session.mcp_merge.told.borrow_mut().insert(notice.clone());
                            session.send_fuigo_notification_transient(FuigoSessionUpdate::ConfigNotice {
                                message: notice,
                            });
                        }
                        SessionCommand::NotifyConfigNoticeIfNew { notice } => {
                            session.tell_config_notice(notice);
                        }
                        SessionCommand::ForgetConfigNotice { notice } => {
                            session.mcp_merge.told.borrow_mut().remove(&notice);
                        }
                        SessionCommand::WriteSubagentRecord { rel, bytes } => {
                            crate::agent::subagent::write_routed_subagent_record(
                                session.rebuild_spec.session_writer.as_ref(),
                                &rel,
                                &bytes,
                            );
                        }
                        SessionCommand::CopyFile { respond_to } => {
                            // Flush the actor-owned replay buffer first
                            // Buffered notifications must reach updates.jsonl before the persistence task snapshots the session directory
                            // Reasoning chunks streamed during sampler teardown after a cancel are one such case
                            // `PersistenceMsg` is FIFO on `persistence_tx`, so the `Update` from `emit_buffered` lands before `CopyFile`
                            // `flush_and_sync` on the persistence side then sees it on disk
                            if let Some(notification) = replay_buffer.flush() {
                                session.emit_buffered(notification).await;
                            }
                            let _ = session
                                .notifications.persistence_tx
                                .send(PersistenceMsg::CopyFile { one_shot: respond_to });
                        }
                        SessionCommand::IsBusy { respond_to } => {
                            // "Any work pending?" means a running turn or queued inputs
                            // Consulted by the leader's idle-unload decision
                            // Cheap: a single state lock
                            let busy = {
                                let state = session.state.lock().await;
                                state_is_busy(&state)
                            };
                            let _ = respond_to.send(busy);
                        }
                        SessionCommand::Quiesce { op, stop, respond_to } => {
                            let report = session.quiesce_probe(&op, stop).await;
                            let _ = respond_to.send(report);
                        }
                        SessionCommand::QuiesceRelease { op, owed, reopen_spawns, kick, reminder } => {
                            if let Some(reminder) = reminder {
                                session.push_or_queue_system_reminder(&reminder);
                            }
                            // A DIFFERENT park holds the session now (this release is stale): its
                            // owed work moves to that park and nothing is reopened, compacted or kicked.
                            let Err(owed) = crate::session::quiesce::hand_over_owed(
                                session.session_info.id.0.as_ref(),
                                op,
                                owed,
                            ) else {
                                continue;
                            };
                            let family_compact = owed.family_switch_compact.is_some();
                            session.quiesce_release(owed, reopen_spawns);
                            if family_compact {
                                // Owed by a `set_model` while parked; the entry is Unparking, so the model gate is open.
                                if session.history_has_model_minted_items().await {
                                    session.run_family_switch_compact().await;
                                }
                            }
                            if kick {
                                // Deferred wakes run in queue order, then the idle drain batches held notifications
                                SessionActor::maybe_start_running_task(session.clone(), completion_tx.clone()).await;
                                SessionActor::maybe_drain_notifications(session.clone(), completion_tx.clone()).await;
                            }
                        }
                        SessionCommand::FlushComplete { respond_to } => {
                            // Flush the actor-owned replay buffer inline
                            // This branch already runs inside `run_session()`
                            // Sending a replay flush event to `event_tx` would deadlock waiting for the same loop to process its own mailbox
                            if let Some(notification) = replay_buffer.flush() {
                                session.emit_buffered(notification).await;
                            }
                            // Chain through the persistence actor: signal only after flush_pending() completes on disk
                            // That makes FlushComplete a true sync barrier
                            let _ = session
                                .notifications.persistence_tx
                                .send(PersistenceMsg::FlushAndAck { respond_to });
                        }
                        #[cfg(test)]
                        SessionCommand::InjectTurnCompletion {
                            prompt_id,
                            epoch,
                            result,
                            elapsed_ms,
                            processed,
                        } => {
                            let task_identity = session
                                .state
                                .lock()
                                .await
                                .running_task
                                .as_ref()
                                .map(|task| task.identity.clone())
                                .unwrap_or_else(|| super::turn_task::TaskIdentity::new(()));
                            let _ = completion_tx.send(super::turn_task::TurnCompletionMsg {
                                prompt_id,
                                epoch,
                                task_identity,
                                result: *result,
                                elapsed_ms,
                                completed_by_peer: false,
                                processed: Some(processed),
                            });
                        }
                        SessionCommand::UpdateAttachPolicy { startup_hints } => {
                            session.apply_attach_policy(&startup_hints);
                            session.sync_ask_user_question_attachment().await;
                        }
                        SessionCommand::SetClientMcpSeed { seed } => {
                            session.set_client_mcp_seed(seed);
                            if session.screen.is_some() && session.host_controls_screen() {
                                session.finish_screen(true).await;
                            }
                        }
                        SessionCommand::FolderTrustChanged => {
                            session.follow_folder_trust().await;
                        }
                        SessionCommand::ReloadMcpServers => {
                            session.reseed_mcp_output_cap().await;
                            // The merge can wait for the approvals store and the new servers for their handshakes:
                            // beside the loop, so a Cancel is answered meanwhile. `McpMergeState::turn` keeps the order.
                            session.reload_mcp_servers_beside();
                        }
                        SessionCommand::UpdateMcpServers { mcp_servers, respond_to } => {
                            if session.startup_hints.is_subagent {
                                // Children own only their agent's declarations, never the parent's full merge.
                                session.remerge_child_servers(mcp_servers).await;
                                let _ = respond_to.send(Ok(()));
                                continue;
                            }
                            let _turn = session.mcp_merge.turn.lock().await;
                            // The pushed merge is disk + client servers; the agent definition's own servers go back on top.
                            let mut mcp_servers = mcp_servers;
                            for notice in crate::session::agent_mcp::apply_agent_mcp_overlay(
                                &mut mcp_servers,
                                session.agent.borrow().definition(),
                                &session.session_info.cwd_path(),
                            ) {
                                session.tell_config_notice(notice);
                            }
                            tracing::info!(
                                "Updating MCP servers for session '{}' ({} servers)",
                                session.session_info.id.0,
                                mcp_servers.len()
                            );

                            // Re-seed the session-scoped MCP output cap
                            // (repo `[mcp] max_output_bytes`) BEFORE the
                            // unchanged-diff early-exit below: this command
                            // also fires for `<cwd>/.fuigo/config.toml` edits,
                            // and a cap-only edit changes no server configs.
                            session.reseed_mcp_output_cap().await;

                            // Capture the dispatcher's event sender alongside the diff
                            // `McpClientEvent::ConfigDiff` can then fan out right after the in-memory swap
                            // The emit happens without holding the `mcp_state` lock
                            // MC-03: only admitted servers are installed; a changed one is held (its old process stops).
                            // The gate's file I/O runs before the state lock, off the reactor.
                            let admission = crate::session::mcp_admission::admit_off_reactor(
                                session.session_info.id.0.to_string(),
                                mcp_servers,
                            )
                            .await;
                            let (diff, dispatch_event_tx) = {
                                let mut mcp_state = session.mcp_state.lock().await;
                                let diff = mcp_state.update_configs_diff(session.installable_mcp_servers(admission.servers()));
                                session.notifications.client_caps.update_child_mcp_servers(&mcp_state.configs);
                                let tx = mcp_state.client_event_tx();
                                (diff, tx)
                            };
                            for notice in admission.notices {
                                session.tell_config_notice(notice);
                            }

                            let Some(diff) = diff else {
                                tracing::debug!(
                                    "MCP configs unchanged for session '{}', skipping re-initialization",
                                    session.session_info.id.0
                                );
                                let _ = respond_to.send(Ok(()));
                                continue;
                            };

                            // Emit one `ConfigDiff` so the `StatusDispatcher` fans out per-server `mcp/server_status`
                            // The reason is `ConfigAdded` or `ConfigRemoved`
                            // Best-effort: a dropped dispatcher means `mcp.liveness_watchers` is off or the session has shut down
                            // The tool-bridge tear-down and re-init below still happen
                            if (!diff.added.is_empty() || !diff.removed.is_empty())
                                && let Some(tx) = &dispatch_event_tx
                            {
                                let _ = tx.send(
                                    fuigo_mcp::servers::McpClientEvent::ConfigDiff {
                                        added: diff.added.clone(),
                                        removed: diff.removed.clone(),
                                    },
                                );
                            }

                            for name in &diff.removed {
                                let prefix = format!(
                                    "{}{}",
                                    name,
                                    crate::session::mcp_servers::MCP_TOOL_NAME_DELIMITER
                                );
                                let removed_count = session
                                    .agent
                                    .borrow()
                                    .tool_bridge()
                                    .unregister_tools_by_prefix(&prefix);
                                tracing::info!(
                                    server = name.as_str(),
                                    tools_removed = removed_count,
                                    "Unregistered tools for removed MCP server"
                                );
                            }

                            let session_for_mcp = session.clone();
                            tokio::task::spawn_local(async move {
                                session_for_mcp.ensure_mcp_tools_initialized().await;
                                let _ = respond_to.send(Ok(()));
                            });
                        }
                        SessionCommand::ToggleMcpServer { server_name, enabled, server_config, respond_to } => {
                            session.events.emit(fuigo_session_events::Event::McpServerToggled {
                                server_name: server_name.clone(),
                                enabled,
                            });
                            let _turn = session.mcp_merge.turn.lock().await;
                            let mut configs = session.mcp_state.lock().await.configs.clone();

                            if enabled {
                                if let Some(config) = server_config {
                                    // Replace any prior entry so enabling after setup can swap an unresolved placeholder for a resolved URL
                                    configs.retain(|c| {
                                        crate::session::mcp_servers::mcp_server_name(c)
                                            != server_name
                                    });
                                    configs.push(config);
                                } else {
                                    let already_present = configs.iter().any(|c| {
                                        crate::session::mcp_servers::mcp_server_name(c)
                                            == server_name
                                    });
                                    if already_present {
                                        let _ = respond_to.send(Ok(()));
                                        continue;
                                    }
                                    let _ = respond_to.send(Err(crate::acp_error::invalid_params(format!("server '{}' not found in config", server_name))));
                                    continue;
                                }
                            } else {
                                configs.retain(|c| crate::session::mcp_servers::mcp_server_name(c) != server_name);
                            }

                            // MC-03: the toggled-on object passes the gate like any other install, on the blocking pool
                            // before the state lock. The merge turn held above keeps anything else from
                            // rewriting `configs` between the copy above and the install below.
                            let admission = crate::session::mcp_admission::admit_off_reactor(
                                session.session_info.id.0.to_string(),
                                configs,
                            )
                            .await;
                            let (diff, dispatch_event_tx) = {
                                let mut mcp_state = session.mcp_state.lock().await;
                                let diff = mcp_state.update_configs_diff(session.installable_mcp_servers(admission.servers()));
                                // Snapshot the dispatcher sender under the lock so the emit below survives any later mutation
                                (diff, mcp_state.client_event_tx())
                            };
                            // Turned on but still held is not success.
                            let outcome: Result<(), acp::Error> =
                                crate::session::mcp_admission::toggle_outcome(&admission, &server_name, enabled)
                                    .map_err(crate::acp_error::invalid_params);
                            for notice in admission.notices {
                                session.send_fuigo_notification_transient(FuigoSessionUpdate::ConfigNotice {
                                    message: notice,
                                });
                            }

                            let Some(diff) = diff else {
                                let _ = respond_to.send(outcome);
                                continue;
                            };

                            // ToggleMcpServer mirrors UpdateMcpServers: fan out per-server status via the dispatcher
                            // The reason codes on `mcp/server_status` are `ConfigAdded` and `ConfigRemoved`
                            if (!diff.added.is_empty() || !diff.removed.is_empty())
                                && let Some(tx) = &dispatch_event_tx
                            {
                                let _ = tx.send(
                                    fuigo_mcp::servers::McpClientEvent::ConfigDiff {
                                        added: diff.added.clone(),
                                        removed: diff.removed.clone(),
                                    },
                                );
                            }

                            for name in &diff.removed {
                                let prefix = format!(
                                    "{}{}",
                                    name,
                                    crate::session::mcp_servers::MCP_TOOL_NAME_DELIMITER
                                );
                                let removed_count = session
                                    .agent
                                    .borrow()
                                    .tool_bridge()
                                    .unregister_tools_by_prefix(&prefix);
                                tracing::info!(
                                    server = name.as_str(),
                                    tools_removed = removed_count,
                                    "Unregistered tools for toggled MCP server"
                                );
                            }

                            let session_for_mcp = session.clone();
                            let sname = server_name.clone();
                            let session_cwd = session.session_info.cwd_path();
                            tokio::task::spawn_local(async move {
                                session_for_mcp.ensure_mcp_tools_initialized().await;
                                // This delayed save never records an approval of what is on disk NOW
                                // (it may have changed during init); turning off still withdraws one.
                                let approval = if enabled {
                                    crate::util::config::CampaignApproval::Keep
                                } else {
                                    crate::util::config::CampaignApproval::Clear
                                };
                                if let Err(e) = crate::util::config::save_mcp_server_enabled_in(
                                    &sname,
                                    enabled,
                                    &session_cwd,
                                    approval,
                                )
                                .await
                                {
                                    tracing::warn!(
                                        server = sname.as_str(),
                                        error = %e,
                                        "Failed to persist server enabled state to config"
                                    );
                                }
                                let _ = respond_to.send(outcome);
                            });
                        }
                        SessionCommand::ToggleMcpTool { server_name, tool_name, enabled, is_managed_gateway, respond_to } => {
                            if is_managed_gateway {
                                let mut disabled_tools = crate::util::config::get_all_mcp_disabled_tools(&session.session_info.cwd_path());
                                if tool_name.is_empty() {
                                    let set = disabled_tools
                                        .entry(crate::util::config::MANAGED_GATEWAY_DISABLED_CONNECTORS_KEY.to_string())
                                        .or_default();
                                    if enabled {
                                        set.remove(&server_name);
                                    } else {
                                        set.insert(server_name.clone());
                                    }
                                    if set.is_empty() {
                                        disabled_tools.remove(crate::util::config::MANAGED_GATEWAY_DISABLED_CONNECTORS_KEY);
                                    }
                                } else if enabled {
                                    if let Some(set) = disabled_tools.get_mut(&server_name) {
                                        set.remove(&tool_name);
                                        if set.is_empty() {
                                            disabled_tools.remove(&server_name);
                                        }
                                    }
                                } else {
                                    disabled_tools
                                        .entry(server_name.clone())
                                        .or_default()
                                        .insert(tool_name.clone());
                                }

                                session
                                    .refresh_mcp_snapshot_and_schedule_reminder_with_disabled(
                                        &disabled_tools,
                                    )
                                    .await;
                                session.refresh_goal_harness_enabled().await;

                                let disabled_vec: Vec<String> = if tool_name.is_empty() {
                                    disabled_tools
                                        .get(crate::util::config::MANAGED_GATEWAY_DISABLED_CONNECTORS_KEY)
                                        .map(|s| s.iter().cloned().collect())
                                        .unwrap_or_default()
                                } else {
                                    disabled_tools
                                        .get(&server_name)
                                        .map(|s| s.iter().cloned().collect())
                                        .unwrap_or_default()
                                };
                                let notifications = session.notifications.gateway.clone();
                                let session_id = session.session_info.id.0.clone();
                                let server_for_persist = if tool_name.is_empty() {
                                    crate::util::config::MANAGED_GATEWAY_DISABLED_CONNECTORS_KEY.to_string()
                                } else {
                                    server_name.clone()
                                };
                                tokio::task::spawn_local(async move {
                                    if let Err(e) = crate::util::config::save_mcp_disabled_tools(
                                        &server_for_persist,
                                        &disabled_vec,
                                    ).await {
                                        tracing::warn!(
                                            server = server_for_persist.as_str(),
                                            error = %e,
                                            "Failed to persist disabled_tools to config"
                                        );
                                    }
                                    let payload = crate::extensions::mcp::McpToolsChanged {
                                        session_id: session_id.to_string(),
                                        server_name: String::new(),
                                        tools: Vec::new(),
                                    };
                                    if let Ok(params) = serde_json::value::to_raw_value(&payload) {
                                        notifications.forward_fire_and_forget(acp::ExtNotification::new("fuigo/mcp/tools_changed", params.into()));
                                    }
                                    let _ = respond_to.send(Ok(()));
                                });
                                continue;
                            }
                            let qualified = format!(
                                "{}{}{}",
                                server_name,
                                crate::session::mcp_servers::MCP_TOOL_NAME_DELIMITER,
                                tool_name,
                            );
                            let mut mcp_state = session.mcp_state.lock().await;

                            if enabled {
                                // Re-enable: remove from disabled set, re-register from stashed registration.
                                if let Some(set) = mcp_state.disabled_tools.get_mut(&server_name) {
                                    set.remove(&tool_name);
                                    if set.is_empty() {
                                        mcp_state.disabled_tools.remove(&server_name);
                                    }
                                }
                                if let Some(reg) = mcp_state.disabled_tool_registrations.remove(&qualified)
                                    && reg.model_visible
                                {
                                    let bridge = session.agent.borrow().tool_bridge().clone();
                                    if let Err(e) = bridge
                                        .register_mcp_tools(reg.name, reg.tool, Some(reg.input_schema))
                                        .await
                                    {
                                        tracing::warn!(
                                            tool = qualified.as_str(),
                                            error = %e,
                                            "Failed to re-register toggled MCP tool"
                                        );
                                    }
                                }
                            } else {
                                // Disable: stash a registration so the tool can be re-enabled without a full re-init, then unregister
                                let bridge = session.agent.borrow().tool_bridge().clone();
                                let tool_def = bridge
                                    .tool_definitions()
                                    .await
                                    .into_iter()
                                    .find(|d| d.function.name == qualified);
                                if let Some(def) = tool_def {
                                    let meta = mcp_state.mcp_tool_meta.get(&qualified).cloned();
                                    let schema = def.function.parameters.clone();
                                    let mcp_tool = crate::session::mcp_servers::McpTool::new(
                                        tool_name.clone(),
                                        def.function.description.clone().unwrap_or_default(),
                                        server_name.clone(),
                                        session.mcp_state.clone(),
                                        schema,
                                        meta,
                                    );
                                    if let Ok(reg) = mcp_tool.into_registration() {
                                        mcp_state
                                            .disabled_tool_registrations
                                            .insert(qualified.clone(), reg);
                                    }
                                }
                                bridge.unregister_tool_by_name(&qualified);
                                mcp_state
                                    .disabled_tools
                                    .entry(server_name.clone())
                                    .or_default()
                                    .insert(tool_name.clone());
                            }

                            // Collect the new disabled set for this server before dropping lock.
                            let disabled_vec: Vec<String> = mcp_state
                                .disabled_tools
                                .get(&server_name)
                                .map(|s| s.iter().cloned().collect())
                                .unwrap_or_default();
                            drop(mcp_state);

                            session.refresh_mcp_snapshot_and_schedule_reminder().await;
                            session.refresh_goal_harness_enabled().await;

                            // Persist to config and emit notification in background.
                            let notifications = session.notifications.gateway.clone();
                            let session_id = session.session_info.id.0.clone();
                            let server_for_persist = server_name.clone();
                            tokio::task::spawn_local(async move {
                                if let Err(e) = crate::util::config::save_mcp_disabled_tools(
                                    &server_for_persist,
                                    &disabled_vec,
                                ).await {
                                    tracing::warn!(
                                        server = server_for_persist.as_str(),
                                        error = %e,
                                        "Failed to persist disabled_tools to config"
                                    );
                                }
                                // Emit the typed McpToolsChanged shape with `sessionId` populated so the pager can route via `find_session_match`
                                // The toggle-tool path is not server-scoped
                                // The disable mask applies to one server, but the pager refetches the full catalog
                                // So `server_name` / `tools` stay empty, and skip-if-empty drops them from the wire
                                let payload = crate::extensions::mcp::McpToolsChanged {
                                    session_id: session_id.to_string(),
                                    server_name: String::new(),
                                    tools: Vec::new(),
                                };
                                if let Ok(params) =
                                    serde_json::value::to_raw_value(&payload)
                                {
                                    notifications.forward_fire_and_forget(acp::ExtNotification::new(crate::extensions::mcp::mcp_methods::TOOLS_CHANGED
                                            , params.into()));
                                }
                                let _ = respond_to.send(Ok(()));
                            });
                        }
                        SessionCommand::SnapshotMcpPool { respond_to } => {
                            let pool = crate::session::mcp_servers::SharedMcpPool::snapshot(&session.mcp_state).await;
                            let _ = respond_to.send(pool);
                        }
                        SessionCommand::SnapshotClientHooks { respond_to } => {
                            let _ = respond_to.send(session.client_hooks.borrow().clone());
                        }
                        SessionCommand::SnapshotToolDefinitions { respond_to } => {
                            // Verbatim mirrors inherit the parent schema for radix-cache reuse
                            // Root-only ActiveAgentMessage tools are stripped, the same strip a rebuilt child gets
                            let defs = session.prepare_tool_definitions_inner().await;
                            let specs = session.turn_base_tool_specs(&defs);
                            let bridge = session.agent.borrow().tool_bridge().clone();
                            let specs = child_tool_projection::child_safe_tool_specs(
                                specs,
                                child_tool_projection::ChildToolProjection::VerbatimMirror,
                                |name| bridge.tool_kind(name),
                            );
                            let _ = respond_to.send(specs);
                        }
                        SessionCommand::SetClientHooks { hooks } => {
                            *session.client_hooks.borrow_mut() = hooks;
                        }
                        SessionCommand::GetMcpStatus { respond_to } => {
                            let mcp_state = session.mcp_state.clone();
                            let tool_bridge = session.agent.borrow().tool_bridge().clone();
                            let writer = session.events.writer();
                            tokio::task::spawn_local(async move {
                                let snapshot = crate::extensions::mcp::build_mcp_status(
                                    &mcp_state,
                                    &tool_bridge,
                                    Some(&writer),
                                ).await;
                                let _ = respond_to.send(snapshot);
                            });
                        }
                        SessionCommand::CallMcpTool { server_name, server_url, tool_name, arguments, respond_to } => {
                            let mcp_state = session.mcp_state.clone();
                            tokio::task::spawn_local(async move {
                                let result = crate::extensions::mcp::call_mcp_tool(
                                    &mcp_state,
                                    &server_name,
                                    server_url.as_deref(),
                                    &tool_name,
                                    arguments,
                                ).await;
                                let _ = respond_to.send(result);
                            });
                        }
                        SessionCommand::ReadMcpResource { server_name, uri, respond_to } => {
                            let mcp_state = session.mcp_state.clone();
                            tokio::task::spawn_local(async move {
                                let result = crate::extensions::mcp::read_mcp_resource(
                                    &mcp_state,
                                    &server_name,
                                    &uri,
                                ).await;
                                let _ = respond_to.send(result);
                            });
                        }
                        SessionCommand::McpAuthStatus { respond_to } => {
                            let mcp_state = session.mcp_state.clone();
                            tokio::task::spawn_local(async move {
                                let state = mcp_state.lock().await;
                                let entries: Vec<_> = state.auth_required.iter().map(|name| {
                                    crate::extensions::mcp::McpAuthStatusEntry {
                                        server_name: name.clone(),
                                        status: "needs_auth",
                                    }
                                }).collect();
                                let _ = respond_to.send(entries);
                            });
                        }
                        SessionCommand::McpAuthTrigger { server_name, request_id, respond_to } => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                let result = s.handle_mcp_auth_trigger(&server_name, request_id).await;
                                let _ = respond_to.send(result);
                            });
                        }
                        SessionCommand::GetManagedGatewayDisabledTools { respond_to } => {
                            let disabled_tools = crate::util::config::get_all_mcp_disabled_tools(
                                &session.session_info.cwd_path(),
                            );
                            let _ = respond_to.send(disabled_tools);
                        }
                        SessionCommand::RetryAuthRequiredServers { respond_to } => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                s.retry_auth_required_servers().await;
                                s.retry_unreachable_servers().await;
                                let _ = respond_to.send(());
                            });
                        }
                        SessionCommand::RefreshMcpSearchIndex => {
                            session.refresh_mcp_snapshot_and_schedule_reminder().await;
                        }
                        SessionCommand::TriggerTestFeedback { tier, mode, respond_to } => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                let request = s.feedback_manager.force_feedback_request(tier, mode).await;
                                let notification = crate::extensions::notification::FeedbackRequestNotification::from(request.clone());
                                s.send_feedback_notification(request).await;
                                let resp = ExtMethodResult::success(notification).to_ext_response();
                                let _ = respond_to.send(resp);
                            });
                        }
                        SessionCommand::PersistFeedback(entry) => {
                            let _ = session
                                .notifications.persistence_tx
                                .send(PersistenceMsg::Feedback(*entry));
                        }
                        SessionCommand::AdvertiseCommands => {
                            session.send_available_commands_update().await;
                        }
                        SessionCommand::GetWorkflowCatalogState { respond_to } => {
                            let tool_names = session.registered_tool_names().await;
                            let has_runs = !session.workflow_tracker().await.lock().list().is_empty();
                            let availability =
                                session.build_command_availability(&tool_names, has_runs);
                            let _ = respond_to
                                .send((availability.workflows, availability.workflow_management));
                        }
                        SessionCommand::ListAvailableCommands { respond_to } => {
                            let skills = session.slash_skills_for_resolve().await;
                            let tool_names = session.registered_tool_names().await;
                            let has_runs = !session.workflow_tracker().await.lock().list().is_empty();
                            let availability =
                                session.build_command_availability(&tool_names, has_runs);
                            let (_, workflows) = session.named_workflow_snapshot();
                            let commands = slash_commands::available_commands(
                                &skills,
                                availability,
                                &workflows,
                            );
                            let _ = respond_to.send(slash_commands::ListCommandsResponse {
                                commands,
                                tools: Some(tool_names),
                            });
                        }
                        SessionCommand::GetLiveSamplerConfig { respond_to } => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                let _ = respond_to.send(s.reconstruct_full_config(crate::session::acp_session::CallRole::Side).await);
                            });
                        }
                        SessionCommand::ReloadSkills => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                s.reload_skills_from_disk().await;
                            });
                        }
                        SessionCommand::DispatchSessionStartHook { source } => {
                            // Observe hooks cannot gate; don't hold session/new on the command loop.
                            if !deferred_start.cancel.is_cancelled() {
                                let s = session.clone();
                                let cancel = deferred_start.cancel.clone();
                                // A top-level session with a SessionStart hook holds its first turn for the hook's context, briefly.
                                let (context_tx, context_rx) = tokio::sync::oneshot::channel();
                                if !session.startup_hints.is_subagent
                                    && session.hook_registry.borrow().as_ref().is_some_and(|registry| {
                                        registry.has_enabled_hooks_for_canonical(
                                            fuigo_hooks::event::HookEventName::SessionStart,
                                        )
                                    })
                                {
                                    *session.session_start_context.borrow_mut() = Some((
                                        tokio::time::Instant::now()
                                            + crate::session::acp_session::SESSION_START_CONTEXT_WAIT,
                                        context_rx,
                                    ));
                                }
                                let handle = tokio::task::spawn_local(async move {
                                    let run = async {
                                        if cancel.is_cancelled() {
                                            return;
                                        }
                                        // Config failures (a placeholder that is not set, a program that is not found) are known
                                        // before the first prompt, and told once.
                                        s.check_hooks_after_load().await;
                                        let envelope = s.fire_hook(
                                            fuigo_hooks::event::HookEventName::SessionStart,
                                            None,
                                            fuigo_hooks::event::HookPayload::SessionStart {
                                                source,
                                                model_id: None,
                                                agent_type: None,
                                            },
                                        );
                                        let Some(registry) = s.hook_registry.borrow().clone() else {
                                            return;
                                        };
                                        let generation = s.hook_watch.borrow_mut().begin(false);
                                        let (results, context) = s.run_change_hooks(&registry, &envelope, generation).await;
                                        if cancel.is_cancelled() {
                                            return;
                                        }
                                        let _ = context_tx.send(context);
                                        s.send_hook_execution("session_start", None, None, None, &results)
                                            .await;
                                    };
                                    tokio::select! {
                                        biased;
                                        _ = cancel.cancelled() => {}
                                        _ = run => {}
                                    }
                                });
                                deferred_start.arm(handle);
                            }
                        }
                        SessionCommand::GetFeedbackContext { turn_number, responds_to } => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                use prod_mc_cli_chat_proxy_types::feedback_types::FeedbackToolOutcome;

                                // When the client provided a turn_number, look up THAT turn's user/assistant text
                                // A turn_number means per-turn feedback on a specific assistant message in the chat history
                                let turn_idx =
                                    turn_number.and_then(|n| usize::try_from(n).ok());
                                let (last_user_message, last_assistant_message) = match turn_idx {
                                    Some(n) => {
                                        let conv = s.chat_state_handle.get_conversation_for_model().await;
                                        turn_texts_for_feedback(&conv, n)
                                    }
                                    None => {
                                        tokio::join!(
                                            s.chat_state_handle.get_last_user_query_text(),
                                            s.chat_state_handle.get_last_assistant_text(),
                                        )
                                    }
                                };

                                let sh = s.signals_handle();
                                let (signals, tool_outcomes) = tokio::join!(
                                    sh.snapshot(),
                                    sh.last_turn_tool_outcomes(),
                                );
                                let signals = signals.unwrap_or_default();

                                let ctx = FeedbackContext {
                                    last_user_message,
                                    last_assistant_message,
                                    tool_outcomes: tool_outcomes
                                        .into_iter()
                                        .map(|o| FeedbackToolOutcome {
                                            tool_name: o.tool_name,
                                            calls: o.successes + o.failures,
                                            failures: o.failures,
                                        })
                                        .collect(),
                                    compaction_count: signals.compaction_count as i64,
                                    context_window_usage: signals.context_window_usage,
                                    context_tokens_used: signals.context_tokens_used,
                                    context_window_tokens: signals.context_window_tokens,
                                    session_cwd: s.tool_context.cwd.as_path().to_string_lossy().to_string(),
                                };
                                let _ = responds_to.send(ctx);
                            });
                        }
                        SessionCommand::GetActiveAgent { responds_to } => {
                            let agent_type = session.active_agent_type.lock().clone();
                            let _ = responds_to.send(agent_type);
                        }
                        SessionCommand::SideQuestion { question, images, respond_to } => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                let mut respond_to = respond_to;
                                // The requester went away (`fuigo/btw/cancel`, or a dropped connection): stop the model call
                                let result = tokio::select! {
                                    biased;
                                    () = respond_to.closed() => return,
                                    result = s.handle_side_question(&question, images) => result,
                                };
                                let _ = respond_to.send(result);
                            });
                        }
                        SessionCommand::Recap { auto } => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                s.handle_recap(auto).await;
                            });
                        }
                        SessionCommand::AISuggest { prefix, cwd, model_override, respond_to } => {
                            let s = session.clone();
                            let task = tokio::task::spawn_local(async move {
                                let mut respond_to = respond_to;
                                // The requester stopped waiting (its short timeout, or a dropped connection): stop the model call
                                let result = tokio::select! {
                                    result = s.handle_ai_suggest(&prefix, &cwd, model_override.as_deref()) => result,
                                    () = respond_to.closed() => return,
                                };
                                let _ = respond_to.send(result);
                            });
                            if let Some(superseded) = ai_suggest.replace(task) {
                                superseded.abort();
                            }
                        }
                        SessionCommand::SuggestPrompt { model_override, respond_to } => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                let result = s.handle_suggest_prompt(model_override.as_deref()).await;
                                let _ = respond_to.send(result);
                            });
                        }
                        SessionCommand::RewriteMemoryNote { raw_text, context_summary, respond_to } => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                // A rewrite is a memory feature: with memory off (`--no-memory`) it must not send the note to the model
                                let result = if s.memory.is_enabled() {
                                    s.handle_rewrite_memory_note(&raw_text, &context_summary)
                                        .await
                                        .map_err(crate::acp_error::internal_error)
                                } else {
                                    Err(crate::acp_error::invalid_request(
                                        "memory is not enabled for this session",
                                    ))
                                };
                                let _ = respond_to.send(result);
                            });
                        }
                        SessionCommand::SaveMemoryNote { text, respond_to } => {
                            let s = session.clone();
                            tokio::task::spawn_local(async move {
                                let _ = respond_to.send(s.save_memory_note(&text).await);
                            });
                        }
                        SessionCommand::Interject { text, id, images } => {
                            // Broadcast to every attached client so every pane viewing this session renders the interjection block
                            // The originator dedups this echo by `id` against its optimistic local block; viewers render it
                            session.broadcast_interjection(&text.text, id.as_deref());
                            // Telemetry at enqueue (not drain) so it is recorded even when a cancel clears the buffer before the next drain point
                            session.events.emit(crate::session::events::Event::Interjected {
                                source: crate::session::events::InterjectionSource::Direct,
                                image_count: images.len() as u32,
                                redirect_kind: crate::session::events::RedirectKind::Interjection,
                            });
                            // Buffer only into an actually-running turn; only the turn loop drains the buffer
                            // The pager's running-state check races turn end, so an interjection can arrive while idle
                            // Buffered then, it would strand forever and silently drop the user's message; run it as its own prompt turn instead
                            let turn_running = session
                                .current_prompt_id
                                .lock()
                                .ok()
                                .and_then(|g| g.clone())
                                .is_some();
                            if turn_running {
                                session.buffer_interjection(PendingInterjection {
                                    text,
                                    attachments: images,
                                    ..Default::default()
                                });
                                tracing::info!("Queued mid-turn interjection");
                            } else {
                                session
                                    .queue_interjection_fallback_prompt(
                                        PendingInterjection { text, attachments: images, ..Default::default() },
                                        true,
                                    )
                                    .await;
                                SessionActor::maybe_start_running_task(
                                    session.clone(),
                                    completion_tx.clone(),
                                )
                                .await;
                            }
                        }
                        SessionCommand::GoalSummaryTurn { prompt_text } => {
                            // Queue a synthetic prompt so the model gets a turn to print a visible progress summary
                            // Mirrors the pattern used by `maybe_drain_notifications`
                            let prompt_id = format!("goal-summary-{}", uuid::Uuid::now_v7());
                            let prompt_blocks = vec![acp::ContentBlock::Text(acp::TextContent::new(prompt_text))];
                            let (respond_to, _) = tokio::sync::oneshot::channel();
                            {
                                let mut state = session.state.lock().await;
                                state.pending_inputs.push_back(InputItem {
                                    prompt_id,
                                    prompt_blocks,
                                    prompt_mode: crate::session::plan_mode::PromptMode::Agent,
                                    trace_gcs_config: None,
                                    artifact_tracker: None,
                                    client_identifier: None,
                                    screen_mode: None,
                                    verbatim: true,
                                    json_schema: None,
                                    input_origin: InputOrigin::new(super::PromptOrigin::GoalSummary),
                                    task_wake_fallback: None,
                                    tool_overrides_update: None,
                                    respond_to,
                                    persist_ack: None,
                                    parsed_prompt_tx: None,
                                    initial_child_prompt_ready: None,
                                    queue_meta: None,
                                    queue_mutation_policy: QueueMutationPolicy::hidden(),
                                    send_now: false,
                                    traceparent: None,
                                });
                            }
                            SessionActor::maybe_start_running_task(session.clone(), completion_tx.clone()).await;
                        }
                        SessionCommand::WorkflowCompletionTurn { run_id, revision, origin_prompt_id } => {
                            let state_suppressed = session.state.lock().await.notifications_suppressed;
                            let wake_suppressed = state_suppressed
                                || session.goal_loop_active()
                                || session
                                    .tool_context
                                    .task_wake_suppressed
                                    .as_ref()
                                    .is_some_and(|gate| gate.get());
                            let should_wake = if wake_suppressed {
                                false
                            } else {
                                let tracker = session.workflow_tracker().await;
                                tracker.lock().is_unreported_completion(&run_id, revision)
                            };
                            if !should_wake {
                                continue;
                            }
                            let prompt_id = format!("workflow-completed-{run_id}-{revision}");
                            let prompt_text = "A background workflow stopped. Review the workflow completion reminder, report the result to the user, and take any appropriate next action.";
                            let (respond_to, _) = tokio::sync::oneshot::channel();
                            {
                                let mut state = session.state.lock().await;
                                let scopes = &session.tool_context.prompt_scope;
                                let queued_wake = state.pending_inputs.iter().find(|item| {
                                    matches!(
                                        item.input_origin.as_prompt_origin(),
                                        super::PromptOrigin::WorkflowCompleted { .. }
                                    )
                                });
                                if let Some(item) = queued_wake {
                                    scopes.join_internal_origin(&item.prompt_id, origin_prompt_id);
                                    continue;
                                }
                                scopes.set_internal_origin(&prompt_id, origin_prompt_id);
                                state.pending_inputs.push_back(InputItem {
                                    prompt_id,
                                    prompt_blocks: vec![acp::ContentBlock::Text(acp::TextContent::new(prompt_text))],
                                    prompt_mode: crate::session::plan_mode::PromptMode::Agent,
                                    trace_gcs_config: None,
                                    artifact_tracker: None,
                                    client_identifier: None,
                                    screen_mode: None,
                                    verbatim: true,
                                    json_schema: None,
                                    input_origin: InputOrigin::new(super::PromptOrigin::WorkflowCompleted {
                                        completion_id: format!("{run_id}-{revision}"),
                                    }),
                                    task_wake_fallback: None,
                                    tool_overrides_update: None,
                                    respond_to,
                                    persist_ack: None,
                                    parsed_prompt_tx: None,
                                    initial_child_prompt_ready: None,
                                    queue_meta: None,
                                    queue_mutation_policy: QueueMutationPolicy::hidden(),
                                    send_now: false,
                                    traceparent: None,
                                });
                            }
                            SessionActor::maybe_start_running_task(session.clone(), completion_tx.clone()).await;
                        }
                        SessionCommand::TakeTurnMessages { respond_to } => {
                            let result = session.chat_state_handle.take_turn_messages().await;
                            let _ = respond_to.send(result);
                        }
                        SessionCommand::TakeHarnessTraceTurns { respond_to } => {
                            let result = session.chat_state_handle.take_harness_trace_turns().await;
                            let _ = respond_to.send(result);
                        }
                        SessionCommand::TakeStreamingCapture { prompt_id, respond_to } => {
                            // Out-of-band: never touches `chat_state`
                            // The live slot is the only source of truth; there is no stash
                            // A queued prompt's `StreamStarted` racing this take resets the slot to the new prompt-id
                            // We then log a tripwire before returning `None`
                            let taken = {
                                let mut cap = session.streaming_turn_capture.lock();
                                if cap.prompt_id.as_deref() == Some(prompt_id.as_str()) {
                                    Some(std::mem::take(&mut *cap))
                                } else {
                                    // Race: the live slot now belongs to a different turn
                                    // Drop this take rather than misattribute the partial
                                    // The warn! is a production tripwire: if it ever fires in real traffic, add a per-prompt stash
                                    if !cap.is_empty() {
                                        tracing::warn!(
                                            requested_prompt_id = %crate::session::cron_fire_tickets::loggable_prompt_id(&prompt_id),
                                            slot_prompt_id = ?cap.prompt_id,
                                            "streaming_capture race: live slot belongs to a different prompt; \
                                             dropping streaming_partial.json for the requested turn",
                                        );
                                    }
                                    None
                                }
                            };
                            // Consolidate outside the lock: `finalize_for_upload` builds an up-to-8MB joined string
                            // It must not run while sampler events for a racing same-session turn contend for the mutex
                            // Keep only uncommitted generations; if the capture is empty afterwards there is nothing to upload
                            let result = taken.and_then(|mut cap| {
                                cap.finalize_for_upload();
                                (!cap.is_empty()).then_some(cap)
                            });
                            let _ = respond_to.send(result);
                        }
                        SessionCommand::EmitBackgroundTasksSnapshot {
                            respond_to,
                            pending,
                        } => {
                            session.emit_background_tasks_snapshot(pending).await;
                            if let Some(respond_to) = respond_to {
                                let _ = respond_to.send(());
                            }
                        }
                        SessionCommand::PersistResumeStatus { respond_to } => {
                            session.persist_resume_status().await;
                            let _ = respond_to.send(());
                        }
                        SessionCommand::PersistGitHead { commit, branch } => {
                            let _ = session.notifications.persistence_tx.send(
                                PersistenceMsg::GitHead { commit, branch },
                            );
                        }
                        SessionCommand::Shutdown(kind) => {
                            session.hook_watch.borrow_mut().stop();
                            session.finish_screen(true).await;
                            // A running idle compaction stops here and none starts later; nothing waits for it
                            session.close_idle_compaction();
                            let end_timer = session_end::SessionEndTimer::new_shared();
                            shutdown_workflows(&session, &end_timer).await;
                            // Flush the actor-owned replay buffer so streamed chunks still pending at shutdown are committed to updates.jsonl
                            // That covers reasoning text from a sampler stream racing a CLI exit or harness teardown
                            // The commit must precede the session-directory snapshot for trace upload
                            // Mirrors the same flush in the Cancel, CopyFile, and FlushComplete arms
                            if let Some(notification) = replay_buffer.flush() {
                                session.emit_buffered(notification).await;
                            }
                            // Session is ending: do not leave a side-call holding an Arc into this actor
                            session.abort_turn_summary();
                            session.abort_title_refresh();
                            // This arm returns; an unanswered turn would race teardown and report `EndTurn` for unfinished work
                            if kind == crate::session::ShutdownKind::CancelRunningTurn {
                                // Shutdown is not a stop gesture: the session-end `Stop` reports this teardown
                                let _ = session
                                    .cancel_running_task(crate::session::CancelOptions {
                                        cancel_subagents: true,
                                        kill_background_tasks: true,
                                        history: crate::session::CancelHistoryDisposition::Keep,
                                        trigger: Some(crate::session::CancelTrigger::Shutdown),
                                        user_initiated: false,
                                    })
                                    .await;
                            }
                            // Drop any queued synthetic auto-wake prompts and pending notifications before running hooks
                            // A synthetic prompt can slip through the per-tool-result sweep
                            // A later persistence path would then flush it to chat_history.jsonl
                            // That leaves a trailing `<system-reminder>` with no assistant reply
                            // Placed BEFORE hook dispatch so the cleanup runs even if hooks abort
                            session.drop_pending_synthetic_items().await;

                            // ── session_end (shutdown path) ────────────
                            // Hooks fire BEFORE memory auto-save
                            turn_end_queue.flush().await;
                            fire_session_end_hooks(&session, "shutdown", &end_timer, &mut deferred_start).await;
                            session
                                .run_session_end_memory_pipeline(
                                    "session summary saved",
                                    &end_timer,
                                )
                                .await;
                            log_session_ended(&session).await;
                            turn_end_queue.drain().await;
                            finish_session_exit_feedback(&session, &end_timer).await;
                            emit_session_end_timings(&end_timer, session.startup_hints.is_subagent)
                                .await;
                            deliver_queued_retry_status_mirrors(
                                &session,
                                &mut event_rx,
                                &mut replay_buffer,
                            )
                            .await;
                            return;
                        }
                    }
            }
                // Prefer cmd_rx when both are already waiting so a queued hold/edit can land before the turn-end promotion (biased select)
                maybe_completion = completion_rx.recv() => {
                    let Some(super::turn_task::TurnCompletionMsg {
                        prompt_id,
                        epoch,
                        task_identity,
                        result,
                        elapsed_ms,
                        #[cfg(test)]
                        processed,
                        completed_by_peer,
                    }) = maybe_completion
                    else {
                        session.hook_watch.borrow_mut().stop();
                        session.finish_screen(true).await;
                        // Completion channel closed: full feedback teardown so the final signal sync and upload drain still run
                        // Cancel alone does not force-sync; shutdown owns that
                        // No session-end hooks here, but the flush still precedes `shutdown_workflows`, which makes a queued report's entry durable
                        let end_timer = session_end::SessionEndTimer::new_shared();
                        turn_end_queue.flush().await;
                        shutdown_workflows(&session, &end_timer).await;
                        turn_end_queue.drain().await;
                        finish_session_exit_feedback(&session, &end_timer).await;
                        emit_session_end_timings(&end_timer, session.startup_hints.is_subagent)
                            .await;
                        deliver_queued_retry_status_mirrors(
                            &session,
                            &mut event_rx,
                            &mut replay_buffer,
                        )
                        .await;
                        return;
                    };
                    // Flush any buffered turn deltas before `handle_completion` emits the durable `TurnCompleted`
                    // `TurnCompleted` then lands in updates.jsonl strictly after the turn's last `session/update` delta
                    // Mirrors the Cancel / Shutdown / FlushComplete arms
                    if let Some(notification) = replay_buffer.flush() {
                        session.emit_buffered(notification).await;
                    }
                    let (turn_succeeded, suppress_goal_continuation, infra_pause_message) =
                        SessionActor::post_turn_goal_degradation_plan(&result);
                    let goal_turn_activity = SessionActor::goal_turn_activity(&result);
                    // A `RemovedFromQueue` completion never started a turn, so there is nothing to summarize below
                    let turn_ran = !matches!(
                        &result,
                        Ok(PromptTurnOk {
                            completion_kind: PromptCompletionKind::RemovedFromQueue,
                            ..
                        })
                    );
                    let completed_prompt_id = prompt_id.clone();
                    let completed_by_peer_turn = completed_by_peer;
                    if !session
                        .handle_completion(prompt_id, epoch, &task_identity, result, elapsed_ms)
                        .await
                    {
                        #[cfg(test)]
                        if let Some(processed) = processed {
                            let _ = processed.send(());
                        }
                        continue;
                    }
                    #[cfg(test)]
                    if let Some(processed) = processed {
                        let _ = processed.send(());
                    }
                    // Drain monitor events that were routed to the mid-turn buffer but arrived after the turn ended
                    // The is_turn_active check races the buffer push
                    session.drain_monitor_buffer_to_pending().await;
                    if let Some(message) = infra_pause_message {
                        session.apply_infra_pause_after_turn_err(message).await;
                    }
                    // A goal that is continued again and again without ever calling a tool pauses here,
                    // before the turn end below would queue yet another continuation
                    if turn_succeeded {
                        session
                            .note_goal_turn_activity(&completed_prompt_id, goal_turn_activity)
                            .await;
                    }
                    // Goal continuation (success) or back-off (non-success).
                    // Owns the streak-tracking and reminder-injection path.
                    session
                        .handle_turn_end(turn_succeeded, suppress_goal_continuation)
                        .await;
                    // Interjections that arrived during turn-end bookkeeping raced past the turn's final drain and have no turn left to merge into
                    // Convert them to front-of-queue prompt turns so the message runs instead of stranding
                    //
                    // INVARIANT: this flush must only ever see interjections aimed at the turn that just completed
                    // This arm runs in the same serialized actor loop as `SessionCommand::Interject`, so no live turn's buffer is stolen mid-stream
                    // Both cancel paths drain the buffer before their completion arrives
                    let flushed_interjections = session.flush_stranded_interjections().await;
                    if flushed_interjections > 0 {
                        tracing::info!("Flushed stranded interjection(s) into prompt turns");
                        // Typed before the block verdict was visible, so they stay under the hook-block hold instead of auto-running
                        // The notice keeps them from being parked silently
                        if session.state.lock().await.hook_block_held() {
                            session
                                .send_hook_annotation(&format!(
                                    "\u{26a0} {flushed_interjections} interjection(s) joined the held queue. Send a prompt to resume."
                                ))
                                .await;
                        }
                    }
                    SessionActor::maybe_start_running_task(session.clone(), completion_tx.clone()).await;
                    // If no user prompt started, check for pending notifications
                    SessionActor::maybe_drain_notifications(session.clone(), completion_tx.clone()).await;
                    session.emit_session_idle_if_idle().await;
                    // Layer-3 LazinessDetector: spawn an idle-triggered classifier dispatch
                    // The method is a no-op when the per-model `laziness_detector.enabled = false` (the v1 default for every model)
                    // No classification cost is incurred without explicit opt-in
                    // Spawned via `spawn_local` so the actor loop can continue accepting commands while the classifier idle-waits
                    {
                        let s = session.clone();
                        tokio::task::spawn_local(async move {
                            s.maybe_fire_laziness_check().await;
                        });
                    }
                    // Per-turn dashboard summary (display-only side-call); spawned so the actor loop keeps accepting commands
                    // `turn_succeeded` keeps cancelled/errored/refused turns from triggering a fresh model call
                    // A user who hit Ctrl+C wants model activity to stop
                    // Stale completions already `continue`d above, so a turn the Cancel path finalized never reaches this summary
                    if turn_ran && turn_succeeded {
                        // A peer-message turn is not the user conversing: it never advances the title-refresh checkpoints.
                        let completed_by_peer = completed_by_peer_turn;
                        session.restart_turn_summary(completed_prompt_id);
                        // Early-session auto-title refresh (turns 3 and 6), then frozen
                        // Same success gating as the turn summary
                        if !completed_by_peer {
                            session.maybe_refresh_title();
                        }
                    }
                }
        }
    }
}
/// Extract the user query text and assistant response text for the `turn_number`-th turn (0-based) of a conversation snapshot.
/// Used by the `GetFeedbackContext` handler when a client supplies a `turn_number` (per-turn thumbs button on a specific assistant message).
pub(super) fn turn_texts_for_feedback(
    conversation: &[fuigo_sampling_types::ConversationItem],
    turn_number: usize,
) -> (Option<String>, Option<String>) {
    use fuigo_sampling_types::ConversationItem;
    let Some(start) = conversation
        .iter()
        .enumerate()
        .filter(|(_, item)| matches!(item, ConversationItem::User(_)))
        .nth(turn_number)
        .map(|(i, _)| i)
    else {
        return (None, None);
    };
    let raw = conversation[start].text_content();
    let extracted = fuigo_chat_state::compaction_utils::extract_user_query(&raw);
    let user_text = (!extracted.is_empty()).then_some(extracted);
    let assistant_text = conversation
        .iter()
        .skip(start + 1)
        .take_while(|item| !matches!(item, ConversationItem::User(_)))
        .find_map(|item| {
            if let ConversationItem::Assistant(a) = item
                && !a.content.trim().is_empty()
            {
                Some(a.content.as_ref().to_owned())
            } else {
                None
            }
        });
    (user_text, assistant_text)
}
