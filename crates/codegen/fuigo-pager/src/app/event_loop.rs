//! Main event loop.
//!
//! A thin `tokio::select!` loop. All input routing, rendering, and state management is delegated to [`AppView`].
//! The event loop only handles IO: terminal events, the ACP channel, spawned task results, animation ticks, and hot-reloadable config changes.

use fuigo_shell::sampling::error::acp_error_text;
use std::time::Duration;

use anyhow::Context as _;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until};

use crate::appearance::ConfigWatcher;
use crate::client_identity::{PAGER_CLIENT_TYPE, PAGER_CLIENT_VERSION};
use crate::theme::system_appearance::{self, SystemAppearanceWatcher};
use crate::theme::{Theme, ThemeKind, cache as theme_cache};

use agent_client_protocol as acp;
use fuigo_acp_lib::{AcpClientMessage, acp_send};

use super::actions::{Action, Effect, TaskResult};
use super::app_view::{
    ActiveView, AppView, AuthState, InputOutcome, PasteProvenance, TrustState, VoiceState,
};
use super::reader_thread::ReaderThread;
use super::{PagerArgs, PagerTerminal, acp_handler, dispatch, effects};

/// During a continuous terminal drag, dozens of resize events fire per second, and each would rebuild the layout of every entry.
/// One deferred draw runs after the size stabilizes instead.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(16);

/// A resize queues a forced status-line re-run, and the script is told the width the debounced draw recorded.
const _: () = assert!(
    RESIZE_DEBOUNCE.as_millis() < crate::app::app_view::SLOW_TICK_INTERVAL.as_millis(),
    "the debounced draw must record the new width before the forced re-run reads it"
);

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TimedInputEvent {
    pub(super) event: Event,
    pub(super) arrived_at: std::time::Instant,
}

impl TimedInputEvent {
    pub(super) fn now(event: Event) -> Self {
        Self {
            event,
            arrived_at: std::time::Instant::now(),
        }
    }
}

/// Whether an event carries genuine typing that belongs in the composer.
/// Terminal noise (mouse/focus/resize reports, cursor/device-attribute replies) and control keys do not.
///
/// Text is what the live composer's [`is_text_input_key`](crate::input::key::is_text_input_key) accepts, plus Backspace and bracketed Paste.
/// Shift+Enter / Alt+Enter are kept so the live composer inserts a newline; a bare Enter is handled separately
/// by [`is_startup_submission_enter`] and only submits after non-empty typed text.
/// Arrows, Esc, function keys, control characters and true chording modifiers are dropped.
/// Reusing that predicate keeps startup type-ahead consistent with what the composer accepts once the reader thread is live.
/// A terminal query reply (DA2/OSC) that leaks as raw key events decodes as an Esc followed by printable bytes.
/// The Esc is non-text, and [`filter_startup_typeahead`] truncates the batch at the first Esc key, so such residue is unlikely to reach the composer.
fn is_typeahead_event(event: &Event) -> bool {
    match event {
        // Repeat is kept alongside Press so a held key typed during startup is not silently dropped; Release events carry no text
        Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
            (crate::input::key::is_text_input_key(key)
                && !matches!(key.code, KeyCode::Char(character) if character.is_control()))
                || key.code == KeyCode::Backspace
                || (key.code == KeyCode::Enter
                    && key
                        .modifiers
                        .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT))
        }
        Event::Paste(_) => true,
        _ => false,
    }
}

/// A bare Enter press: the submit gesture typed ahead of the composer.
/// Kept by [`filter_startup_typeahead`] and then resolved by [`normalize_startup_submissions`].
fn is_startup_submission_enter(event: &Event) -> bool {
    matches!(event, Event::Key(key)
        if key.kind == KeyEventKind::Press
            && key.code == KeyCode::Enter
            && key.modifiers.is_empty())
}

/// Apply the type-ahead policy to one ordered drain batch: keep only genuine typing (see [`is_typeahead_event`]), truncating at the first Esc key.
/// A terminal query reply (DA2/OSC) leaks as an Esc followed by printable bytes.
/// After `EnableMouseCapture`/`EnableFocusChange` it is often prefixed by mouse/focus reports in the same drain, so the Esc is not necessarily first.
/// Dropping from the Esc onward discards the printable tail the per-event filter would keep as ghost text, while keeping typing that came before it.
/// The leading reports are dropped by the per-event filter regardless.
/// Pure, so ordering and filtering are unit-testable without touching the tty.
fn filter_startup_typeahead(batch: Vec<TimedInputEvent>) -> Vec<TimedInputEvent> {
    let cutoff = batch
        .iter()
        .position(|e| matches!(&e.event, Event::Key(key) if key.code == KeyCode::Esc))
        .unwrap_or(batch.len());
    batch
        .into_iter()
        .take(cutoff)
        .filter(|event| {
            is_typeahead_event(&event.event) || is_startup_submission_enter(&event.event)
        })
        .collect()
}

/// Resolve the bare Enters kept by [`filter_startup_typeahead`].
/// An Enter that follows non-empty typed text is a submit: it is kept and everything after it
/// replays verbatim (the user is typing the next message). Every other bare Enter, including a
/// leading one typed at an empty composer, is dropped so a stray Return cannot submit an empty
/// prompt or split the draft.
pub(super) fn normalize_startup_submissions(events: &mut Vec<TimedInputEvent>) {
    let mut draft = String::new();
    let mut activated = false;
    events.retain(|event| {
        if activated {
            return true;
        }
        if is_typeahead_event(&event.event) {
            match &event.event {
                Event::Paste(text) => draft.push_str(text),
                Event::Key(key) if key.code == KeyCode::Backspace => {
                    draft.pop();
                }
                Event::Key(key) if key.code == KeyCode::Enter => draft.push('\n'),
                Event::Key(key) => {
                    if let KeyCode::Char(character) = key.code
                        && !character.is_control()
                    {
                        draft.push(character);
                    }
                }
                _ => {}
            }
            true
        } else if is_startup_submission_enter(&event.event) {
            activated = !draft.trim().is_empty();
            activated
        } else {
            false
        }
    });
}

/// Poll-drain the terminal input queue, returning the events `keep` selects and discarding the rest.
/// `poll_timeout` bounds each individual `poll` (not the total time spent draining).
/// One shared loop serves both disposal rules.
/// Startup type-ahead capture keeps typing (see [`capture_startup_typeahead`]); the teardown/handoff drains keep nothing.
fn drain_deadline_reached(poll_timeout: Duration, deadline: std::time::Instant) -> bool {
    !poll_timeout.is_zero() && std::time::Instant::now() >= deadline
}

/// Shared drain loop. With `absolute_deadline` the whole drain is bounded by `poll_timeout`
/// measured from entry, instead of restarting the quiet window after every event: a terminal
/// still delivering type-ahead can no longer hold startup open indefinitely, and a keystroke
/// split across two polls is still collected inside the one window.
fn drain_pending_events_with(
    poll_timeout: Duration,
    absolute_deadline: bool,
    mut map: impl FnMut(Event) -> Option<TimedInputEvent>,
) -> Vec<TimedInputEvent> {
    let deadline = std::time::Instant::now() + poll_timeout;
    let mut kept = Vec::new();
    loop {
        let remaining = if absolute_deadline && !poll_timeout.is_zero() {
            deadline.saturating_duration_since(std::time::Instant::now())
        } else {
            poll_timeout
        };
        if !crossterm::event::poll(remaining).unwrap_or(false) {
            break;
        }
        match crossterm::event::read() {
            Ok(event) => kept.extend(map(event)),
            Err(_) => break,
        }
        if absolute_deadline && drain_deadline_reached(poll_timeout, deadline) {
            break;
        }
    }
    kept
}

pub(super) fn drain_pending_events(
    poll_timeout: Duration,
    keep: impl Fn(&Event) -> bool,
) -> Vec<TimedInputEvent> {
    drain_pending_events_with(poll_timeout, false, |event| {
        keep(&event).then(|| TimedInputEvent::now(event))
    })
}

/// Capture keyboard type-ahead pending in the terminal input queue.
///
/// Keeps genuine typing (printable keys, Backspace, Paste) and drops terminal noise (mouse/focus/resize reports, query replies, control keys).
/// A batch that begins with an Esc is dropped whole.
/// [`run`] replays the captured events into the composer when it is already the active consumer at launch (authed and trusted).
/// A prompt typed while the app was still loading is therefore not lost.
/// If a login/trust/paywall screen is still up, [`run`] drops the events rather than let that screen swallow (or be answered by) the keys.
/// Terminals that do not report a keypad/delete key as `Backspace` send the raw control byte.
/// Normalise it before the type-ahead filter so a correction typed during startup deletes a
/// character instead of arriving as ghost text.
fn normalize_startup_event(event: Event) -> Event {
    match event {
        Event::Key(mut key) if matches!(key.code, KeyCode::Char('\u{0008}' | '\u{007f}')) => {
            key.code = KeyCode::Backspace;
            key.modifiers = KeyModifiers::NONE;
            Event::Key(key)
        }
        event => event,
    }
}

pub(super) fn capture_startup_typeahead(poll_timeout: Duration) -> Vec<TimedInputEvent> {
    let captured =
        filter_startup_typeahead(drain_pending_events_with(poll_timeout, true, |event| {
            Some(TimedInputEvent::now(normalize_startup_event(event)))
        }));
    if !captured.is_empty() {
        crate::unified_log::debug(
            "startup type-ahead captured",
            None,
            Some(serde_json::json!({ "count": captured.len() })),
        );
    }
    captured
}

/// Replay captured startup type-ahead into the input channel, in order, before the reader thread starts, so it lands ahead of live keystrokes.
/// Drains `pending` and logs the count (no contents).
fn replay_startup_typeahead(
    input_tx: &tokio::sync::mpsc::UnboundedSender<TimedInputEvent>,
    pending: &mut Vec<TimedInputEvent>,
) {
    if pending.is_empty() {
        return;
    }
    let count = pending.len();
    for event in pending.drain(..) {
        let _ = input_tx.send(event);
    }
    crate::unified_log::debug(
        "startup type-ahead replayed",
        None,
        Some(serde_json::json!({ "count": count })),
    );
}

/// Values resolved before `init_terminal` and consumed by the event loop.
///
/// All fields must be computed while stdin is still in cooked mode and crossterm has not yet taken it over.
pub(crate) struct TerminalState {
    pub is_control_mode: bool,
    pub screen_mode: super::ScreenMode,
    /// One-shot `/minimal` re-exec (env override already consumed).
    pub relaunched_into_minimal: bool,
    /// One-shot `/fullscreen` re-exec (env override already consumed).
    pub relaunched_into_fullscreen: bool,
    /// Do NOT re-resolve via `theme::cache::resolve_initial_theme()` here: its OSC 11 fallback reads stdin and competes with the input reader.
    pub initial_theme: ThemeKind,
    /// Type-ahead captured by `init_terminal` AFTER raw mode was enabled (the one field here computed post-takeover).
    /// Replayed into the composer by [`run`] when it is the active consumer at launch, else dropped; see [`capture_startup_typeahead`].
    pub startup_typeahead: Vec<TimedInputEvent>,
}

/// Result of the event loop run.
pub(crate) struct RunResult {
    pub exit_info: Option<super::ExitInfo>,
    pub quit_for_update: bool,
    /// When set, the process should re-exec into the other screen mode after terminal restore.
    /// See `/minimal` and `/fullscreen`.
    pub relaunch: Option<super::app_view::ScreenModeRelaunch>,
}

/// In-flight reconnect re-initialization, tied to the agents whose reload windows it opened.
/// Completion lands on them even if the user switches views (or closes one) while the re-init runs.
struct ReconnectReinit {
    rx: tokio::sync::mpsc::UnboundedReceiver<ReconnectProgress>,
    /// Agents being reloaded, active tab first; empty when the reconnect happened with no open sessions (init/auth are still re-run).
    agent_ids: Vec<super::agent::AgentId>,
    /// Reconnect generation that opened the reload windows.
    generation: u64,
}

enum ReconnectProgress {
    Loaded(AgentLoadOutcome),
    Finished(ReinitOutcome),
}

/// Result of a reconnect re-initialization task.
struct ReinitOutcome {
    /// Whether initialize/authenticate succeeded; when false no load was attempted and `loads` is empty (every window finalizes as failed).
    init_ok: bool,
    loads: Vec<AgentLoadOutcome>,
}

fn reconnect_auth_method(init: &acp::InitializeResponse) -> acp::AuthMethodId {
    if fuigo_shell::auth::is_launch_run()
        && let Some(method) = crate::acp::parse_default_auth_method_id(init.meta.as_ref())
    {
        return method;
    }
    acp::AuthMethodId::new(crate::obf::auth::CACHED_TOKEN!())
}

fn completed_load_agent(result: &TaskResult) -> Option<super::agent::AgentId> {
    match result {
        TaskResult::SessionLoaded { agent_id, .. }
        | TaskResult::SessionLoadFailed { agent_id, .. }
        | TaskResult::FolderTrustLoaded { agent_id, .. } => Some(*agent_id),
        TaskResult::FolderTrustReloadOwed { loaded } => completed_load_agent(loaded),
        _ => None,
    }
}

/// Per-agent `session/load` outcome from the re-init task.
#[derive(Clone)]
struct AgentLoadOutcome {
    agent_id: super::agent::AgentId,
    success: bool,
    /// `fuigo/runningPromptId` from the reload response: the turn another client is driving mid-reconnect.
    /// Adopted at finalize (mirrors the `SessionLoaded` adoption in `dispatch.rs`).
    running_prompt_id: Option<String>,
    /// `fuigo/schedulerBackgroundLoops` from the reload response.
    /// A reconnect re-spawns the session actor, which re-pins the fire mode, so the pre-reconnect value can be stale.
    /// Adopt the reloaded one or `/loop` describes a runtime the new actor will not use.
    scheduler_background_loops: Option<bool>,
    /// The mode the shell reports the session runs in, when the reconnect load asked for it.
    reported_permission_mode: Option<super::actions::PermissionModeKind>,
    /// `fuigo/planReviewRestoring` from the reload response (see `TaskResult::SessionLoaded::plan_review_restoring`).
    plan_review_restoring: bool,
    /// `fuigo/folderTrustReload` owed on the reload response: a trust grant made while the connection was down.
    reload_owed: bool,
}

/// Fields of the reconnect `session/load`, derived from the agent being reloaded.
/// `None` when the agent has no session yet.
pub(super) struct ReconnectLoadPlan {
    pub(super) session_id: acp::SessionId,
    /// The session's own cwd (its on-disk storage key), falling back to the pager cwd only when unset.
    /// The pager cwd only matches sessions started in it; worktree/cross-cwd sessions would fail to reload.
    pub(super) cwd: std::path::PathBuf,
    /// `yoloMode` plus the optional reconnect `cursor`.
    /// The agent replays only the post-cursor tail (as live updates) when it finds the eventId, and full-replays when it doesn't.
    pub(super) meta: serde_json::Value,
}

fn restore_dashboard_peek_before_reload(
    dashboard: &mut Option<crate::views::dashboard::DashboardState>,
    agents: &mut indexmap::IndexMap<super::agent::AgentId, super::agent_view::AgentView>,
) {
    if let Some(dashboard) = dashboard.as_mut() {
        dashboard.restore_peek_viewport(agents);
    }
}

pub(super) fn plan_reconnect_load(
    agent: &super::agent_view::AgentView,
    fallback_cwd: &std::path::Path,
) -> Option<ReconnectLoadPlan> {
    let session_id = agent.session.session_id.clone()?;
    let cwd = if agent.session.cwd.as_os_str().is_empty() {
        fallback_cwd.to_path_buf()
    } else {
        agent.session.cwd.clone()
    };
    let yolo = agent.session.is_yolo();
    // Set BOTH yoloMode and autoMode explicitly
    // The leader's capability injection only fills ABSENT keys
    // Omitting autoMode would let a stale launch-time `ClientCapabilities.auto_mode` re-enable Auto after the user left it (e.g. Shift+Tab to Ask).
    // Auto is per-agent (symmetric with yolo)
    // Derive it from this agent's own `auto_mode` so a background tab reconnects with ITS mode, not the active tab's global `current_ui` mirror
    let auto = super::dispatch::effective_auto(yolo, agent.session.is_auto());
    let mut meta = serde_json::json!({
        "yoloMode": yolo,
        "autoMode": auto,
        (fuigo_shell::leader::protocol::PAGER_REPLAY_META): true,
    });
    if let Some(ref cursor) = agent.last_seen_event_id {
        meta["cursor"] = serde_json::Value::String(cursor.clone());
    }
    // The reconnect makes a resume still in flight stale, so its report of the session's mode would be lost:
    // ask the shell again.
    if agent.mode_report_owed {
        meta[effects::RESTORE_PERMISSION_MODE_META] = serde_json::Value::Bool(true);
    } else {
        // The actor may have applied a loosening whose reply and rollback were both lost.
        meta[fuigo_shell::leader::protocol::RECONNECT_PERMISSION_MODE_KEY] =
            serde_json::Value::Bool(true);
        // Older leaders only lower a running session's mode for an explicit flag.
        meta["fuigo/permissionModeFromCli"] = serde_json::Value::Bool(true);
    }
    Some(ReconnectLoadPlan {
        session_id,
        cwd,
        meta,
    })
}

async fn reload_reconnected_tabs(
    plans: Vec<(
        super::agent::AgentId,
        ReconnectLoadPlan,
        Option<tokio::sync::oneshot::Receiver<()>>,
    )>,
    acp_tx: fuigo_acp_lib::AcpAgentTx,
    deadline: Instant,
    progress: &tokio::sync::mpsc::UnboundedSender<ReconnectProgress>,
) -> Vec<AgentLoadOutcome> {
    let mut pending = JoinSet::new();
    for (agent_id, plan, mode_change) in plans {
        let tx = acp_tx.clone();
        pending.spawn(async move {
            // Only this tab must wait for its rollback before reclaiming ownership.
            if let Some(ended) = mode_change {
                let _ = ended.await;
            }
            let servers = effects::discover_mcp_servers(plan.cwd.clone()).await;
            let load = acp::LoadSessionRequest::new(plan.session_id, plan.cwd)
                .mcp_servers(servers)
                .meta(plan.meta.as_object().cloned());
            let response = acp_send(load, &tx).await;
            if let Err(e) = &response {
                tracing::error!(error = %acp_error_text(e), "reconnect: reload session failed");
            }
            let meta = response.as_ref().ok().and_then(|resp| resp.meta.as_ref());
            AgentLoadOutcome {
                agent_id,
                success: response.is_ok(),
                running_prompt_id: effects::parse_session_load_running_prompt_id(meta),
                scheduler_background_loops: effects::parse_session_scheduler_background_loops(meta),
                reported_permission_mode: effects::reported_permission_mode(meta),
                plan_review_restoring: effects::plan_review_restoring(meta),
                reload_owed: super::folder_trust_reload::owed_in_meta(meta),
            }
        });
    }
    let mut loads = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        match tokio::time::timeout_at(deadline, pending.join_next()).await {
            Ok(Some(Ok(load))) => {
                let _ = progress.send(ReconnectProgress::Loaded(load.clone()));
                loads.push(load);
            }
            Ok(Some(Err(e))) => tracing::error!(error = %e, "reconnect: reload task failed"),
            Ok(None) => break,
            Err(_) => {
                tracing::error!("reconnect: session reload timed out");
                break;
            }
        }
    }
    loads
}

/// Resolve the two post-reconnect restore outcomes from the per-agent `session/load` results.
///
/// - `all_restored` (AND across every reloaded tab, plus `init_ok`) drives the user-facing toast: it reports whether the WHOLE reconnect came back.
/// - `active_restored` is per-agent: the ACTIVE tab's OWN reload succeeded.
///   It gates that tab's post-reconnect queue drain.
///   Gating the drain on `all_restored` would let one failed background tab strand prompts queued on a healthy active tab.
///   The drain (`dispatch_drain_queue`) only ever touches the active agent, so a background failure has no bearing on it.
///
fn reconnect_restore_outcome(
    init_ok: bool,
    pending_agent_ids: &[super::agent::AgentId],
    load_ok: impl Fn(&super::agent::AgentId) -> bool,
    active_agent_id: Option<super::agent::AgentId>,
) -> (bool, bool) {
    let all_restored = init_ok && pending_agent_ids.iter().all(&load_ok);
    let active_restored = init_ok
        && active_agent_id.is_some_and(|aid| pending_agent_ids.contains(&aid) && load_ok(&aid));
    (all_restored, active_restored)
}

fn finish_reconnect_tab(app: &mut AppView, generation: u64, load: AgentLoadOutcome) {
    let AgentLoadOutcome {
        agent_id: id,
        success: ok,
        running_prompt_id,
        scheduler_background_loops,
        reported_permission_mode,
        plan_review_restoring,
        reload_owed,
    } = load;
    let Some(agent) = app.agents.get(&id) else {
        return;
    };
    if agent
        .session_reload
        .as_ref()
        .is_none_or(|reload| reload.generation != generation)
    {
        return;
    }
    if !ok && let Some(session_id) = agent.session.session_id.as_ref() {
        crate::acp::leader_bridge::abandon_load(&app.acp_tx, session_id);
    }
    restore_dashboard_peek_before_reload(&mut app.dashboard, &mut app.agents);
    let agent = &mut app.agents[&id];
    if let Some(mode) = scheduler_background_loops {
        agent.scheduler_background_loops = Some(mode);
    }
    if ok && plan_review_restoring {
        agent.hold_for_restoring_plan_review(true);
    }
    agent.rearm_plan_resume_hold(running_prompt_id.as_deref());
    let failed_with_live = !ok && !agent.buffered_load_updates.is_empty();
    let reloaded = if failed_with_live {
        agent.finish_session_reload(generation, false);
        agent.load_failed = true;
        false
    } else {
        agent.finalize_reload_and_maybe_adopt(generation, ok, running_prompt_id)
            && ok
            && !app.screen_mode.is_minimal()
    };
    app.pending_effects.append(&mut agent.pending_effects);
    if reloaded {
        app.pending_effects
            .extend(dispatch::notes::fetch_btw_history_after_load(agent));
    }
    acp_handler::flush_buffered_load_updates(app, id);
    if failed_with_live && let Some(agent) = app.agents.get_mut(&id) {
        dispatch::fail_agent_after_failed_reconnect(agent);
    }
    if reloaded && app.active_view != ActiveView::Agent(id) {
        let effects = dispatch::notes::release_held_btw_after_load(app, id);
        app.pending_effects.extend(effects);
    }
    if reported_permission_mode.is_some() {
        dispatch::apply_reported_permission_mode(app, id, reported_permission_mode);
    }
    if ok
        && reload_owed
        && let Some(session_id) = app
            .agents
            .get(&id)
            .and_then(|agent| agent.session.session_id.clone())
    {
        super::folder_trust_reload::mark_owed(app, id, &session_id);
    }
}

fn finish_reconnect(
    app: &mut AppView,
    generation: u64,
    agent_ids: &[super::agent::AgentId],
    outcome: ReinitOutcome,
) -> Vec<super::actions::Effect> {
    app.reconnect_pending = false;
    let mut loads: std::collections::HashMap<_, _> = outcome
        .loads
        .into_iter()
        .map(|load| (load.agent_id, load))
        .collect();
    let active_agent_id = match app.active_view {
        ActiveView::Agent(id) => Some(id),
        _ => None,
    };
    let (restored, active_restored) = reconnect_restore_outcome(
        outcome.init_ok,
        agent_ids,
        |id| loads.get(id).is_some_and(|load| load.success),
        active_agent_id,
    );
    for &id in agent_ids {
        let load = loads.remove(&id).unwrap_or(AgentLoadOutcome {
            agent_id: id,
            success: false,
            running_prompt_id: None,
            scheduler_background_loops: None,
            reported_permission_mode: None,
            plan_review_restoring: false,
            reload_owed: false,
        });
        finish_reconnect_tab(app, generation, load);
    }
    let owed = super::folder_trust_reload::poll(app);
    app.pending_effects.extend(owed);

    if agent_ids.is_empty() {
        // Nothing was reloaded (no open sessions at reconnect).
        app.show_toast("Reconnected.");
    } else if restored {
        app.show_toast("Session restored. In-progress tools and terminals were lost.");
    } else {
        app.show_toast("Session restore failed. Kept the existing transcript.");
    }

    // Re-trigger the queue drain suppressed during the outage
    // Every normal trigger (PromptResponse, DrainQueue, send-prompt, session-created) early-returns while `reconnect_pending` is set
    // They defer here, and the agent was just force-idled above
    // Gate on the active tab's own restore (see `reconnect_restore_outcome`)
    // A failed active restore suppresses the drain, since sending into an unrestored session would be wrong
    if active_restored {
        dispatch::dispatch(Action::DrainQueue, app)
    } else {
        vec![]
    }
}

#[cfg(test)]
pub(super) fn finish_test_reconnect(
    app: &mut AppView,
    id: super::agent::AgentId,
    reported_permission_mode: Option<super::actions::PermissionModeKind>,
) -> Vec<Effect> {
    finish_reconnect(
        app,
        1,
        &[id],
        ReinitOutcome {
            init_ok: true,
            loads: vec![AgentLoadOutcome {
                agent_id: id,
                success: true,
                running_prompt_id: None,
                scheduler_background_loops: None,
                reported_permission_mode,
                plan_review_restoring: false,
                reload_owed: false,
            }],
        },
    )
}

/// Compute the folder-trust decision for the session cwd and seed [`AppView::trust_state`] (u35 t1: the one decision,
/// [`fuigo_workspace::folder_trust::decide`], covering the folder's settings and its shell commands).
///
/// `Prompt` (an undecided or pre-1.0.35 folder, with a TTY stdin to answer on) becomes `TrustState::Pending` showing the
/// trust key; everything else becomes `TrustState::Done`. The pager prompts with its own rendered question and keyboard
/// (it redirects native stderr at startup), so interactivity here is stdin alone.
/// The folder the trust question is about (75.B4): the folder a resumed or forked session was recorded in when that
/// is known at startup and still exists, otherwise the launch folder. Enforcement already judges each session by its
/// own cwd; this keeps the question in step with it, so resuming a session of another folder asks about that folder.
fn trust_question_cwd(
    launch: &std::path::Path,
    recorded: Option<&std::path::Path>,
) -> std::path::PathBuf {
    match recorded {
        Some(dir) if !dir.as_os_str().is_empty() && dir.is_dir() => dir.to_path_buf(),
        _ => launch.to_path_buf(),
    }
}

fn seed_trust_state(
    app: &mut AppView,
    remote: Option<&fuigo_shell::util::config::RemoteSettings>,
    session_cwd: Option<&std::path::Path>,
) {
    use fuigo_workspace::folder_trust::{PromptReason, TrustDecision, decide};
    use std::io::IsTerminal;
    let _ = remote;
    // The launch cwd is the process cwd, which is `app.cwd` (set at construction), matching the `--trust` grant's `std::env::current_dir()`
    let cwd = trust_question_cwd(&app.cwd, session_cwd);
    match decide(&cwd, std::io::stdin().is_terminal()) {
        TrustDecision::Prompt(reason) => match fuigo_workspace::trust::trust_key(&cwd) {
            Ok(key) => {
                app.set_trust_state(TrustState::Pending {
                    workspace: key,
                    upgrade: reason == PromptReason::Upgrade,
                    painted_at: None,
                });
            }
            Err(_) => app.set_trust_state(TrustState::Done),
        },
        TrustDecision::Untrusted(reason) => {
            app.set_trust_state(TrustState::Done);
            // u35 t1 (design d2 §5.1): no question at home or root, one dim line instead.
            if reason.unrecordable() {
                app.show_toast("Home or root folder: settings not loaded, every command asks.");
            }
        }
        TrustDecision::Trusted => {
            app.set_trust_state(TrustState::Done);
            // u35 t1 (D2): the user switched folder trust off; say so once.
            if fuigo_workspace::folder_trust::folder_trust_disabled() {
                app.show_toast(fuigo_workspace::folder_trust::DISABLED_WARNING);
            }
        }
    }
}

/// Must run before the first render, or the startup-intent block opens a session behind the gate and the first frame shows the normal welcome.
pub(crate) fn seed_consent_state_from_gate(
    app: &mut AppView,
    gate: Option<&fuigo_shell::util::config::ConsentGate>,
) {
    use crate::app::consent::{ConsentInputs, consent_verdict};
    let stored = fuigo_shell::config::load_from_disk()
        .ok()
        .map(|root| fuigo_shell::util::config::load_config_from_toml(&root).consent)
        .unwrap_or_default();
    app.set_consent_state(consent_verdict(&ConsentInputs {
        gate,
        answered_this_run: app
            .consent_answered
            .as_ref()
            .map(|(id, version)| (id.as_str(), *version)),
        answers: &stored.answers,
        account: app.account_email.as_deref(),
        minimal: app.screen_mode.is_minimal(),
    }));
}

/// Pause terminal input and wait up to `timeout` for the reader to acknowledge.
/// Returns with the pause still asserted; the handoff owner resumes the reader.
pub(super) fn park_input_reader(
    input_paused: &std::sync::atomic::AtomicBool,
    reader_parked: &std::sync::atomic::AtomicBool,
    timeout: Duration,
) -> bool {
    use std::sync::atomic::Ordering;
    // Storing `reader_parked = false` before `input_paused = true` is intentionally ordered to prevent accepting a stale parked acknowledgement
    reader_parked.store(false, Ordering::Release);
    input_paused.store(true, Ordering::Release);
    let deadline = std::time::Instant::now() + timeout;
    while !reader_parked.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    reader_parked.load(Ordering::Acquire)
}

/// Suspend the TUI, let a blocking child own the tty, then restore it.
///
/// Input is parked before the asynchronous frame writer is drained with a bounded wait, so neither the reader nor a queued frame can race the child.
/// A park or drain timeout returns without starting the child; the caller keeps the request pending and retries it later.
fn suspend_for_child(
    screen_mode: crate::app::ScreenMode,
    terminal: &mut PagerTerminal,
    input_paused: &std::sync::atomic::AtomicBool,
    reader_parked: &std::sync::atomic::AtomicBool,
    input_rx: &mut tokio::sync::mpsc::UnboundedReceiver<TimedInputEvent>,
    run_child: impl FnOnce(),
) -> std::io::Result<Option<(u16, u16)>> {
    use std::sync::atomic::Ordering;
    if !park_input_reader(input_paused, reader_parked, Duration::from_millis(500)) {
        input_paused.store(false, Ordering::Release);
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "terminal input reader did not park before suspend",
        ));
    }
    let writer_sync = terminal.backend_mut().writer_mut().writer_sync().clone();
    match writer_sync.wait_drained(Duration::from_millis(750)) {
        Ok(crate::render::draw::WriterDrain::Drained) => {}
        Ok(crate::render::draw::WriterDrain::TimedOut) => {
            input_paused.store(false, Ordering::Release);
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "terminal writer did not drain before suspend",
            ));
        }
        Err(error) => {
            input_paused.store(false, Ordering::Release);
            return Err(error);
        }
    }

    // Pre-child cursor probe (minimal only; minimal's startup already proved this terminal answers CPR)
    // Reader is parked, so the reply is ours
    let pre_cursor = screen_mode
        .is_minimal()
        .then(|| crossterm::cursor::position().ok())
        .flatten();
    // Fullscreen stays on the alternate screen
    // A full-screen child (editor / pager) draws over it directly, so the primary screen (the user's shell) never flashes while the child spawns
    // The child's own alt-screen exit may land back on the primary screen, so the return path re-enters without probing and the caller repaints
    // Quiesce input reporting before leaving raw mode
    // The Kitty protocol and focus/mouse reporting stay on through the cooked-mode window before the child raws the tty
    // Reports arriving there (the Ctrl+G key *releases*, a focus event) are echoed as visible escape codes
    let kitty_pushed = crate::app::kitty_flags_pushed();
    let mouse_captured = crate::app::MOUSE_CAPTURE_ENABLED.load(Ordering::Acquire);
    fuigo_shell::util::with_locked_stderr(|stderr| {
        if kitty_pushed {
            let _ = crossterm::execute!(stderr, crossterm::event::PopKeyboardEnhancementFlags);
        }
        if !screen_mode.is_reader() {
            let _ = crossterm::execute!(stderr, crossterm::event::DisableFocusChange);
        }
        let _ = crossterm::execute!(stderr, crossterm::event::DisableBracketedPaste);
        if mouse_captured {
            let _ = crossterm::execute!(stderr, crossterm::event::DisableMouseCapture);
        }
    });
    let _ = crossterm::terminal::disable_raw_mode();
    run_child();
    let _ = crossterm::terminal::enable_raw_mode();
    if screen_mode.is_fullscreen() {
        fuigo_shell::util::with_locked_stderr(|stderr| {
            let _ = crossterm::execute!(stderr, crossterm::terminal::EnterAlternateScreen);
        });
    }
    // Re-arm everything quiesced above, plus whatever the child reset on its own exit (vim disables mouse, focus and bracketed paste)
    // Losing bracketed paste turns the next paste into raw keystrokes
    fuigo_shell::util::with_locked_stderr(|stderr| {
        if kitty_pushed {
            let _ = crossterm::execute!(
                stderr,
                crossterm::event::PushKeyboardEnhancementFlags(
                    crate::terminal::pushed_kitty_flags()
                )
            );
        }
        if !screen_mode.is_reader() {
            let _ = crossterm::execute!(stderr, crossterm::event::EnableFocusChange);
        }
        let _ = crossterm::execute!(stderr, crossterm::event::EnableBracketedPaste);
        if mouse_captured {
            let _ = crossterm::execute!(stderr, crossterm::event::EnableMouseCapture);
        }
    });
    // Discard child-exit ANSI query replies (DA/DSR/cursor reports) the terminal buffered
    // Reader is parked, so the main thread is the only crossterm caller
    while crossterm::event::poll(Duration::from_millis(0)).unwrap_or(false) {
        let _ = crossterm::event::read();
    }
    // Post-child cursor probe: `Some` iff the child left the cursor somewhere other than where it found it
    // restore_after_child uses that to re-anchor minimal mode after main-screen output
    let moved_cursor = pre_cursor.and_then(|pre| {
        let post = crossterm::cursor::position().ok()?;
        (post != pre).then_some(post)
    });
    // Only the pre-park race can reach this channel; later input stays in the tty.
    while input_rx.try_recv().is_ok() {}
    input_paused.store(false, Ordering::Release);
    Ok(moved_cursor)
}

/// Coalesces draw requests, gates in-flight frames, and owns draw cadence.
#[derive(Debug)]
struct Presenter {
    dirty: bool,
    force_full_repaint: bool,
    /// W-TUI-36: the next draw rewrites every cell in place (no clear, no image upload).
    rewrite_in_place: bool,
    in_flight_target: Option<u64>,
    last_draw_at: Instant,
    draw_scheduled_at: Option<Instant>,
}

impl Presenter {
    fn new() -> Self {
        Self {
            dirty: false,
            force_full_repaint: false,
            rewrite_in_place: false,
            in_flight_target: None,
            last_draw_at: Instant::now(),
            draw_scheduled_at: None,
        }
    }

    fn acknowledge(&mut self, sequence: u64) {
        if self
            .in_flight_target
            .is_some_and(|target| sequence >= target)
        {
            self.in_flight_target = None;
        }
    }

    fn try_present(
        &mut self,
        queued_before: u64,
        draw: impl FnOnce(bool),
        queued_after: impl FnOnce() -> u64,
    ) -> bool {
        if self.in_flight_target.is_some() || !self.dirty {
            return false;
        }
        let force_full_repaint = std::mem::take(&mut self.force_full_repaint);
        self.dirty = false;
        draw(force_full_repaint);
        let target = queued_after();
        if target > queued_before {
            self.in_flight_target = Some(target);
        }
        true
    }

    fn request(&mut self, force_full_repaint: bool) {
        self.dirty = true;
        self.force_full_repaint |= force_full_repaint;
    }

    /// W-TUI-36: a tool or a turn ended, and what ran may have written over the screen. Asks for no draw of its own: the
    /// next one, whatever requests it, rewrites every cell. Several ends before that draw cost one rewrite.
    fn rewrite_on_next_draw(&mut self) {
        self.rewrite_in_place = true;
    }

    /// W-TUI-22: the resize debounce settled. A resize that ends at the size it started from never autoresize-clears, and
    /// tmux may have moved rows meanwhile, so this draw repaints every cell, once.
    fn request_after_resize(&mut self) {
        self.request(true);
    }

    /// Request now when cadence permits; otherwise schedule the earliest draw.
    fn request_throttled(&mut self, now: Instant, min_draw_interval: Duration) -> bool {
        if now.duration_since(self.last_draw_at) < min_draw_interval {
            if self.draw_scheduled_at.is_none() {
                self.draw_scheduled_at = Some(self.last_draw_at + min_draw_interval);
            }
            return false;
        }
        self.request(false);
        true
    }

    fn mark_drawn(&mut self, now: Instant) {
        self.last_draw_at = now;
        self.draw_scheduled_at = None;
    }

    fn present_if_dirty(&mut self, app: &mut AppView, terminal: &mut PagerTerminal) {
        let sync = terminal.backend_mut().writer_mut().writer_sync().clone();
        let queued_before = sync.queued();
        let rewrite = self.rewrite_in_place;
        let drew = self.try_present(
            queued_before,
            |force| {
                if app.screen_mode.is_reader() {
                    app.draw(terminal);
                    return;
                }
                if force {
                    app.note_screen_disturbed();
                    let _ = terminal.clear();
                    // terminal.clear() rewrote every cell, erasing iTerm2
                    // inline pixels; drop overlay ownership so the next
                    // preview frame re-emits instead of taking the keep path.
                    crate::terminal::overlay::reset_owner();
                    // ESC[2J also drops Kitty image data in some terminals (Ghostty):
                    // forget what was transmitted so the next frame re-uploads.
                    app.forget_transmitted_inline_media();
                } else if rewrite && !iterm_pixels_on_screen(app) {
                    terminal.invalidate_back_buffer();
                }
                app.draw(terminal);
            },
            || sync.queued(),
        );
        if drew {
            self.rewrite_in_place = false;
            self.mark_drawn(Instant::now());
        }
    }

    fn request_presentation(
        &mut self,
        app: &mut AppView,
        terminal: &mut PagerTerminal,
        force_full_repaint: bool,
    ) {
        self.request(force_full_repaint);
        self.present_if_dirty(app, terminal);
    }
}

/// iTerm2 images are pixels in the cells, so writing a cell erases them and an in-place rewrite would need a new upload.
fn iterm_pixels_on_screen(app: &AppView) -> bool {
    use crate::terminal::image::{GraphicsProtocol, prompt_preview_graphics_protocol};
    prompt_preview_graphics_protocol() == GraphicsProtocol::ITerm2
        && (crate::terminal::overlay::has_committed_owner()
            || app.agents.values().any(|agent| {
                agent.inline_media_active
                    || agent
                        .subagent_views
                        .values()
                        .any(|child| child.inline_media_active)
            }))
}

/// Handle one ACP message. A tool that ended in what is on screen makes the next draw rewrite the screen (W-TUI-36).
fn handle_acp(msg: AcpClientMessage, app: &mut AppView, presenter: &mut Presenter) -> bool {
    let tool_ended = matches!(
        &msg,
        AcpClientMessage::SessionNotification(notif) if matches!(
            &notif.request.update,
            acp::SessionUpdate::ToolCallUpdate(update) if matches!(
                update.fields.status,
                Some(acp::ToolCallStatus::Completed | acp::ToolCallStatus::Failed)
            )
        )
    );
    let changed = acp_handler::handle(msg, app);
    if app.screen_mode.is_reader() {
        presenter.request(false);
    }
    if tool_ended && changed {
        presenter.rewrite_on_next_draw();
    }
    changed
}

fn writer_event_sequence(
    event: crate::render::draw::WriterEvent,
) -> std::io::Result<(u64, std::time::Instant)> {
    match event {
        crate::render::draw::WriterEvent::Written {
            sequence,
            flushed_at,
        } => Ok((sequence, flushed_at)),
        crate::render::draw::WriterEvent::Failed(error) => Err(error),
    }
}

/// Collection can await terminal-reply fragments while the writer flushes a question.
/// Apply every completed receipt before routing input; the gates compare the input's
/// arrival time with the matching frame's flush time, independent of select order.
fn drain_writer_receipts(
    writer_event_rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::render::draw::WriterEvent>,
    app: &mut AppView,
    presenter: &mut Presenter,
) -> anyhow::Result<()> {
    while let Ok(event) = writer_event_rx.try_recv() {
        let (sequence, flushed_at) =
            writer_event_sequence(event).context("terminal output failed")?;
        app.welcome_frame_written(sequence, flushed_at);
        presenter.acknowledge(sequence);
    }
    Ok(())
}

/// Re-assert mouse capture through the writer queue; an inline stderr write here deadlocks the
/// event loop when the terminal has stopped reading (the writer thread holds the lock).
fn reassert_mouse_capture_on_focus(escape_writer: &crate::render::draw::EscapeWriter) {
    if crate::app::MOUSE_CAPTURE_ENABLED.load(std::sync::atomic::Ordering::Acquire) {
        escape_writer.emit_command(crossterm::event::EnableMouseCapture);
    }
}
const SUSPEND_RETRY_DELAY: Duration = Duration::from_millis(250);

fn suspend_retry_ready(retry_after: Option<Instant>, now: Instant) -> bool {
    retry_after.is_none_or(|deadline| now >= deadline)
}

#[derive(Debug, Default)]
struct SuspendWaitReports {
    editor_reported: bool,
    pager_reported: bool,
}

impl SuspendWaitReports {
    fn reset_missing(&mut self, editor_pending: bool, pager_pending: bool) {
        if !editor_pending {
            self.editor_reported = false;
        }
        if !pager_pending {
            self.pager_reported = false;
        }
    }
}

/// Arm the deferred retry and return whether this pending handoff needs feedback.
fn defer_suspend_retry(
    retry_after: &mut Option<Instant>,
    wait_reported: &mut bool,
    now: Instant,
) -> bool {
    debug_assert!(retry_after.is_none());
    *retry_after = Some(now + SUSPEND_RETRY_DELAY);
    let should_report = !*wait_reported;
    *wait_reported = true;
    should_report
}

const EDITOR_SUSPEND_WAIT: &str = "Editor is waiting for a safe terminal handoff";
const TRANSCRIPT_SUSPEND_WAIT: &str = "Transcript is waiting for a safe terminal handoff";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SuspendWaitSink {
    Toast,
    SystemBlock,
}

fn suspend_wait_sink(screen_mode: crate::app::ScreenMode) -> SuspendWaitSink {
    if screen_mode.is_minimal() {
        SuspendWaitSink::SystemBlock
    } else {
        SuspendWaitSink::Toast
    }
}

/// Report a handoff wait through the sink visible in the current screen mode.
/// The caller deduplicates reports across retries per handoff request.
fn report_suspend_wait(app: &mut AppView, message: &str) {
    match suspend_wait_sink(app.screen_mode) {
        SuspendWaitSink::Toast => app.show_toast(message),
        SuspendWaitSink::SystemBlock => {
            if let ActiveView::Agent(id) = app.active_view
                && let Some(agent) = app.agents.get_mut(&id)
            {
                let block = crate::scrollback::block::RenderBlock::system(message);
                if let Some(child_sid) = agent.active_subagent.clone()
                    && let Some(child) = agent.subagent_views.get_mut(&child_sid)
                {
                    child.scrollback.push_block(block);
                } else {
                    agent.scrollback.push_block(block);
                }
            }
        }
    }
}

fn requeue_after_suspend_timeout<T>(pending: &mut Option<T>, request: T) {
    // The child never started, so preserve the one-shot request.
    *pending = Some(request);
}

/// Restore presentation after a child releases the tty.
///
/// A cat-style child leaves minimal mode's cursor below appended main-screen output, so re-anchor the live viewport there.
/// An alternate-screen child restores the original cursor and needs no re-anchor.
/// The caller then requests a full repaint because the child's writes bypassed ratatui's diff.
fn restore_after_child(
    terminal: &mut PagerTerminal,
    screen_mode: crate::app::ScreenMode,
    moved_cursor: Option<(u16, u16)>,
) {
    use ratatui::backend::Backend as _;
    if let Some((_x, y)) = moved_cursor
        && screen_mode.is_minimal()
    {
        let screen = terminal.last_known_area();
        let cur = terminal.viewport_area();
        let vh = cur.height.max(1).min(screen.height.max(1));
        // Buffered append stays ordered before the gated repaint.
        let _ = terminal.backend_mut().append_lines(vh.saturating_sub(1));
        let available = screen.height.saturating_sub(y).saturating_sub(1);
        let top = y.saturating_sub(vh.saturating_sub(1).saturating_sub(available));
        terminal.set_viewport_area(ratatui::layout::Rect {
            y: top,
            height: vh,
            ..cur
        });
    }
}

/// Consume a pending `$EDITOR` / `$PAGER` suspend request, if any.
///
/// Runs at the top of every event-loop iteration: any select arm can queue one of these requests, including transcript completion during a draw.
/// Each attempt uses a bounded safe-handoff wait.
/// A timeout leaves the one-shot request pending and reports once.
/// It also gates the next attempt behind a deferred timer so the feedback frame cannot trigger an immediate blocking retry.
#[allow(clippy::too_many_arguments)]
fn run_pending_suspends(
    app: &mut AppView,
    terminal: &mut PagerTerminal,
    input_paused: &std::sync::atomic::AtomicBool,
    reader_parked: &std::sync::atomic::AtomicBool,
    input_rx: &mut tokio::sync::mpsc::UnboundedReceiver<TimedInputEvent>,
    presenter: &mut Presenter,
    suspend_retry_after: &mut Option<Instant>,
    suspend_wait_reports: &mut SuspendWaitReports,
) -> anyhow::Result<()> {
    let editor_pending = app.pending_editor.is_some();
    let pager_pending = app.pending_pager_path.is_some();
    suspend_wait_reports.reset_missing(editor_pending, pager_pending);
    if !suspend_retry_ready(*suspend_retry_after, Instant::now()) {
        return Ok(());
    }
    // The gate is consumed before any blocking park/drain attempt
    // A timeout must arm a fresh deadline before this function returns
    if !editor_pending && !pager_pending {
        *suspend_retry_after = None;
        return Ok(());
    }
    *suspend_retry_after = None;
    if app.screen_mode.is_reader() {
        super::reader::invalidate(app);
        let writer = terminal.backend_mut().writer_mut();
        super::reader::end_input(app, writer)?;
        std::io::Write::write_all(writer, b"Notice Opening external program.\r\n")?;
        std::io::Write::flush(writer)?;
    }

    // $EDITOR suspend: disable raw mode, spawn the editor, wait for exit, then restore
    // Preparation writes prompt drafts out only immediately before this safe terminal handoff
    if let Some(request) = app.pending_editor.take() {
        let retry_request = request.clone();
        match crate::app::external_editor::prepare(app, request) {
            Ok(Some(prepared)) => {
                let launch = prepared.launch();
                let mut editor_result = Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "invalid editor command",
                ));
                let moved_cursor = match suspend_for_child(
                    app.screen_mode,
                    terminal,
                    input_paused,
                    reader_parked,
                    input_rx,
                    || {
                        editor_result = crate::app::external_editor::user_program_command(
                            &launch.argv[0],
                            &launch.argv[1..],
                            &launch.path,
                        )
                        .status();
                    },
                ) {
                    Ok(moved_cursor) => moved_cursor,
                    Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                        drop(prepared);
                        requeue_after_suspend_timeout(&mut app.pending_editor, retry_request);
                        let first_timeout = defer_suspend_retry(
                            suspend_retry_after,
                            &mut suspend_wait_reports.editor_reported,
                            Instant::now(),
                        );
                        if first_timeout {
                            report_suspend_wait(app, EDITOR_SUSPEND_WAIT);
                            presenter.request_presentation(app, terminal, false);
                        }
                        return Ok(());
                    }
                    Err(error) => return Err(error.into()),
                };
                crate::app::external_editor::finish(app, prepared, editor_result);
                if app.screen_mode.is_reader() {
                    app.show_toast("Returned from external editor");
                }
                // The child owned the screen; re-anchor if it printed inline
                // Repaint the full viewport rather than diffing against a screen state we can no longer vouch for
                restore_after_child(terminal, app.screen_mode, moved_cursor);
                app.note_screen_disturbed();
                presenter.request_presentation(app, terminal, true);
                suspend_wait_reports.editor_reported = false;
            }
            Ok(None) => {
                presenter.request_presentation(app, terminal, false);
                suspend_wait_reports.editor_reported = false;
            }
            Err(error) => {
                crate::app::external_editor::finish_prepare_error(app, error);
                presenter.request_presentation(app, terminal, false);
                suspend_wait_reports.editor_reported = false;
            }
        }
    }

    // /transcript suspend: open the rendered transcript in $PAGER, then restore and delete the temp file
    // Shares the editor's suspend/restore dance (reader park, raw mode)
    if let Some(path) = app.pending_pager_path.take() {
        let ansi = std::mem::take(&mut app.pending_pager_ansi);
        let pager = std::env::var("PAGER")
            .ok()
            .filter(|p| !p.trim().is_empty())
            .unwrap_or_else(|| "less".to_string());
        let moved_cursor = match suspend_for_child(
            app.screen_mode,
            terminal,
            input_paused,
            reader_parked,
            input_rx,
            || {
                // $PAGER may carry flags (e.g. "less -R"); split on whitespace so program and args are both honored.
                let mut parts = pager.split_whitespace();
                if let Some(prog) = parts.next() {
                    let mut args: Vec<String> = parts.map(str::to_string).collect();
                    // An ANSI transcript (minimal full view) needs `less` to interpret raw control codes, else the colors show as literal escapes
                    // Add `-R` when using less and it isn't already requested
                    let is_less = std::path::Path::new(prog)
                        .file_name()
                        .and_then(|n| n.to_str())
                        == Some("less");
                    if ansi
                        && is_less
                        && !args.iter().any(|a| {
                            matches!(
                                a.as_str(),
                                "-R" | "-r" | "--RAW-CONTROL-CHARS" | "--raw-control-chars"
                            )
                        })
                    {
                        args.push("-R".to_string());
                    }
                    // Open the transcript at its END
                    // Minimal's prompt sits at the bottom, so the pager starts where the user already is (`g` jumps back to the top)
                    // less-only like `-R`: other $PAGERs may not understand `+G`
                    if ansi && is_less && !args.iter().any(|a| a == "+G") {
                        args.push("+G".to_string());
                    }
                    let _ = crate::app::external_editor::user_program_command(prog, &args, &path)
                        .status();
                }
            },
        ) {
            Ok(moved_cursor) => moved_cursor,
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                app.pending_pager_ansi = ansi;
                requeue_after_suspend_timeout(&mut app.pending_pager_path, path);
                let first_timeout = defer_suspend_retry(
                    suspend_retry_after,
                    &mut suspend_wait_reports.pager_reported,
                    Instant::now(),
                );
                if first_timeout {
                    report_suspend_wait(app, TRANSCRIPT_SUSPEND_WAIT);
                    presenter.request_presentation(app, terminal, false);
                }
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let _ = std::fs::remove_file(&path);
        if app.screen_mode.is_reader() {
            app.show_toast("Returned from external pager");
        }
        // The pager owned the screen
        // Re-anchor if it printed inline (cat) and repaint the full viewport rather than diffing against a screen state we can no longer vouch for
        restore_after_child(terminal, app.screen_mode, moved_cursor);
        app.note_screen_disturbed();
        presenter.request_presentation(app, terminal, true);
        suspend_wait_reports.pager_reported = false;
    }
    Ok(())
}

/// The refresh timer's period: set only while a row is drawn.
pub(crate) fn status_line_refresh_arming(app: &AppView) -> Option<Duration> {
    if !app.screen_mode.is_reader() && super::status_line::draws_a_row(app.status_line_config()) {
        app.status_line_refresh_interval()
    } else {
        None
    }
}

/// Consume a pending in-process switch between `/minimal` and `/fullscreen`.
/// Returns `true` when the caller must quit (exec fallback armed on `app.relaunch`).
#[allow(clippy::too_many_arguments)]
fn run_pending_mode_switch(
    app: &mut AppView,
    terminal: &mut PagerTerminal,
    minimal_live_rows: u16,
    input_paused: &std::sync::atomic::AtomicBool,
    reader_parked: &std::sync::atomic::AtomicBool,
    input_rx: &mut tokio::sync::mpsc::UnboundedReceiver<TimedInputEvent>,
    presenter: &mut Presenter,
    tasks: &mut JoinSet<TaskResult>,
    progress_tx: &tokio::sync::mpsc::UnboundedSender<effects::RestoreProgressMsg>,
    status_line_refresh_interval: &mut Option<Duration>,
    status_line_refresh_at: &mut Option<Instant>,
) -> bool {
    let Some(target) = app.pending_screen_mode_switch.take() else {
        return false;
    };
    let from = app.screen_mode;
    if from.is_reader() {
        super::reader::invalidate(app);
        let writer = terminal.backend_mut().writer_mut();
        let _ = super::reader::end_input(app, writer);
        let line = format!("Notice Switching to {}.\r\n", target.meta_label());
        let _ = std::io::Write::write_all(writer, line.as_bytes());
        let _ = std::io::Write::flush(writer);
    }
    if target == from {
        return false;
    }
    match crate::app::mode_switch::transition_terminal(
        terminal,
        from,
        target,
        minimal_live_rows,
        input_paused,
        reader_parked,
        input_rx,
    ) {
        crate::app::mode_switch::ModeSwitchOutcome::Switched => {
            crate::app::mode_switch::reseed_screen_mode(app, target);
            // Re-armed so the switch cannot fire a stale deadline.
            *status_line_refresh_interval = status_line_refresh_arming(app);
            *status_line_refresh_at = status_line_refresh_interval.map(|iv| Instant::now() + iv);
            if target.is_minimal() {
                crate::theme::reset_cursor_color();
                crate::app::mode_switch::dismiss_fullscreen_only_surfaces(app);
                super::MINIMAL_SHOW_SWITCH_BACK_TO_FULLSCREEN
                    .store(true, std::sync::atomic::Ordering::Release);
                // A committed block, not a toast: toasts never render in minimal.
                if let ActiveView::Agent(id) = app.active_view
                    && let Some(agent) = app.agents.get_mut(&id)
                {
                    crate::app::mode_switch::push_block_behind_live_stream(
                        &mut agent.scrollback,
                        crate::scrollback::block::RenderBlock::system(
                            "Switched to minimal mode · /fullscreen to go back",
                        ),
                    );
                }
            } else {
                crate::theme::apply_cursor_color();
                super::MINIMAL_SHOW_SWITCH_BACK_TO_FULLSCREEN
                    .store(false, std::sync::atomic::Ordering::Release);
                // Capture is back on: clear the mouse-off banner like the toggle-on path.
                for agent in app.agents.values_mut() {
                    agent.set_sticky_toast_recursive(None);
                }
                // Not `screen_mode_switch_hint`: it only shows on switch_to_agent
                if let ActiveView::Agent(id) = app.active_view
                    && let Some(agent) = app.agents.get_mut(&id)
                {
                    agent.show_toast("Switched to fullscreen mode · /minimal to go back");
                }
            }
            tracing::info!(
                from = from.meta_label(),
                to = target.meta_label(),
                "in-process screen-mode switch"
            );
            let preserve_main_screen = from.is_reader() && target.is_minimal();
            if preserve_main_screen {
                presenter.force_full_repaint = false;
                presenter.rewrite_in_place = false;
            }
            presenter.request_presentation(app, terminal, !preserve_main_screen);
            false
        }
        crate::app::mode_switch::ModeSwitchOutcome::Aborted(reason) => {
            tracing::warn!(%reason, "screen-mode switch aborted; staying in current mode");
            if from.is_reader() {
                app.show_toast(&format!(
                    "Could not switch to {}. Screen reader resumed. {reason}",
                    target.meta_label()
                ));
            } else if let ActiveView::Agent(id) = app.active_view
                && let Some(agent) = app.agents.get_mut(&id)
            {
                // An abort can land mid-turn in minimal too; same stream hazard.
                crate::app::mode_switch::push_block_behind_live_stream(
                    &mut agent.scrollback,
                    crate::scrollback::block::RenderBlock::system(format!(
                        "Couldn't switch to {} mode: {reason}",
                        target.meta_label()
                    )),
                );
            }
            presenter.request_presentation(app, terminal, true);
            false
        }
        crate::app::mode_switch::ModeSwitchOutcome::NeedsExecFallback(reason) => {
            tracing::error!(%reason, "screen-mode switch failed; falling back to exec relaunch");
            if let Some(session_id) = app.active_session_id().map(str::to_owned) {
                app.relaunch = Some(crate::app::app_view::ScreenModeRelaunch {
                    minimal: target.is_minimal(),
                    session_id,
                });
            }
            let effs: Vec<super::actions::Effect> = app
                .agents
                .values()
                .filter_map(|a| {
                    a.session.session_id.as_ref().map(|sid| {
                        super::actions::Effect::UnregisterActiveSession {
                            session_id: sid.clone(),
                        }
                    })
                })
                .collect();
            let _ = process_effects(effs, tasks, app, progress_tx);
            true
        }
    }
}

/// Minimal mode opens an empty session after the welcome branch (now, or post-auth via the deferred drain), so that session create ends startup.
fn minimal_will_open_session(term_state: &TerminalState, app: &AppView) -> bool {
    term_state.screen_mode.is_minimal()
        && matches!(app.active_view, ActiveView::Welcome)
        && !app.is_zdr_blocked()
}

/// Backlog fence in front of the stale-state timer handlers.
///
/// The cancel-resend and the turn-end reconcile read state that an already-buffered ACP message (a `prompt_complete`)
/// would change. When one of them first becomes due, the fence captures a finite boundary FOR THAT REQUEST (round 4:
/// the key is the request's identity, see `StaleRequestKey`): the number of ACP messages processed so far plus the
/// number buffered right now (receiver queue plus the peeked one). It holds that handler back until that many
/// messages have actually been PROCESSED (`note_processed` counts progress, never attempts), while every unrelated
/// timer keeps running. Messages that arrive after the capture are not waited on, so a flood cannot extend the wait.
///
/// Round 4: the time cap NEVER releases the handler (a timeout cannot prove that a buffered completion is
/// absent). At `CAP` the loop ESCALATES instead (`escalated`): ACP gets priority over input until the boundary is
/// reached. The fence releases only when the boundary is reached, nothing is buffered (queue empty or closed), or the
/// request is gone. A request that is re-issued (new key) gets a fresh boundary; a resolved one is dropped.
#[derive(Debug, Default)]
struct StaleStateFence {
    processed: u64,
    armed: std::collections::HashMap<dispatch::StaleRequestKey, (std::time::Instant, u64)>,
}

impl StaleStateFence {
    /// Time after the first due observation at which the loop escalates ACP over input (state: 2 s).
    const CAP: Duration = Duration::from_secs(2);

    /// One ACP message was handled by the ACP arm.
    fn note_processed(&mut self) {
        self.processed += 1;
    }

    /// True while a due handler must wait for already-buffered ACP messages. `due` is the set of requests due now.
    fn hold_requests(
        &mut self,
        now: std::time::Instant,
        due: &[dispatch::StaleRequestKey],
        buffered: usize,
    ) -> bool {
        self.armed.retain(|k, _| due.contains(k));
        let processed = self.processed;
        let mut held = false;
        for k in due {
            let (_, boundary) = *self
                .armed
                .entry(k.clone())
                .or_insert((now, processed + buffered as u64));
            held |= buffered > 0 && processed < boundary;
        }
        held
    }

    /// Aggregate-boolean form kept for the unit tests: one anonymous request.
    #[cfg(test)]
    fn hold(&mut self, now: std::time::Instant, due: bool, buffered: usize) -> bool {
        let key = dispatch::StaleRequestKey {
            kind: dispatch::StaleKind::TurnEnd,
            agent: 0,
            subagent: None,
            at: self.anon_at(),
        };
        let keys = if due { vec![key] } else { Vec::new() };
        self.hold_requests(now, &keys, buffered)
    }

    #[cfg(test)]
    fn anon_at(&self) -> std::time::Instant {
        use std::sync::OnceLock;
        static AT: OnceLock<std::time::Instant> = OnceLock::new();
        *AT.get_or_init(std::time::Instant::now)
    }

    /// True when a captured boundary is still owed, messages are buffered, and `CAP` has passed since capture: ACP
    /// must then be served ahead of input until `processed >= boundary` (a finite count fixed at capture).
    fn escalated(&self, now: std::time::Instant, buffered: usize) -> bool {
        buffered > 0
            && self.armed.values().any(|&(since, boundary)| {
                self.processed < boundary && now.saturating_duration_since(since) >= Self::CAP
            })
    }
}

/// Reverse-fairness bound: after `MAX` consecutive timer wins the next pass disables
/// the timer arms so ACP, task results and input are polled first. A lowest-priority always-ready arm in `run()` then
/// restores the timers if nothing else was ready, so a due timer is delayed by at most one pass.
#[derive(Debug, Default)]
struct TimerStreak {
    wins: u8,
}

impl TimerStreak {
    const MAX: u8 = 8;

    /// Record how the previous pass ended.
    fn note(&mut self, timer_won: bool) {
        self.wins = if timer_won {
            self.wins.saturating_add(1)
        } else {
            0
        };
    }

    fn timers_enabled(&self) -> bool {
        self.wins < Self::MAX
    }
}

/// Wheel-stream fairness: continuous input must not keep the scroll clock off forever.
/// After one input batch has been processed the scroll clock may advance even if more input is already queued.
#[derive(Debug, Default)]
struct ScrollGate {
    batches: u8,
}

impl ScrollGate {
    fn note_input_batch(&mut self) {
        self.batches = self.batches.saturating_add(1);
    }

    fn note_scroll_advanced(&mut self) {
        self.batches = 0;
    }

    /// May the scroll clock run now? True when no input waits, or a batch has been processed since it last ran.
    fn scroll_ok(&mut self, input_empty: bool) -> bool {
        if input_empty {
            self.batches = 0;
        }
        input_empty || self.batches >= 1
    }
}

/// Whether a cancel-resend or a turn-end reconcile is due: the two handlers that read state a buffered ACP message
/// (a `prompt_complete`) would change, so both go through the [`StaleStateFence`].
pub(crate) fn stale_state_due(app: &AppView) -> bool {
    dispatch::cancel_resend_due(app) || dispatch::turn_end_reconcile_due(app)
}

/// Smallest animation tick interval: `1000 / fps` is 0 ms for fps > 1000, which would make the timer always due.
const MIN_TICK_INTERVAL: Duration = Duration::from_millis(1);

/// What the contested head of the main `select!` woke on.
enum PriorityWake<T> {
    ScrollTick,
    DeferredDraw,
    AnimationTick,
    ResizeDebounce,
    StatusLineRefresh,
    Acp(Option<T>),
}

/// Which contested arms of the main select may fire this pass.
#[derive(Clone, Copy)]
struct WakeGates {
    /// No terminal input is queued (gates resize and ACP).
    input_empty: bool,
    /// The scroll clock may run (see [`ScrollGate`]).
    scroll_ok: bool,
    /// The timer arms may run (see [`TimerStreak`]).
    timers: bool,
    /// The stale-state fence escalated: ACP is served even though input is queued (see [`StaleStateFence`]).
    acp_escalated: bool,
}

/// The contested arms of the main `biased` select, in priority order: scroll clock (input-gated), deferred draw,
/// animation tick (lost-cancel / lost-response recovery), resize debounce (input-gated), status-line refresh, then ACP
/// (input-gated). Timers precede ACP so an ACP firehose cannot starve them. Mechanically extracted from `run()` so the
/// ordering is testable; the arms' bodies stay in `run()`.
async fn priority_wake_with<T>(
    scroll_tick: impl std::future::Future<Output = ()>,
    deferred_draw: impl std::future::Future<Output = ()>,
    animation_tick: impl std::future::Future<Output = ()>,
    resize_debounce: impl std::future::Future<Output = ()>,
    status_line_refresh: impl std::future::Future<Output = ()>,
    gates: WakeGates,
    acp: impl std::future::Future<Output = Option<T>>,
) -> PriorityWake<T> {
    tokio::select! {
        biased;
        _ = scroll_tick, if gates.scroll_ok && gates.timers => PriorityWake::ScrollTick,
        _ = deferred_draw, if gates.timers => PriorityWake::DeferredDraw,
        _ = animation_tick, if gates.timers => PriorityWake::AnimationTick,
        _ = resize_debounce, if gates.input_empty && gates.timers => PriorityWake::ResizeDebounce,
        _ = status_line_refresh, if gates.timers => PriorityWake::StatusLineRefresh,
        msg = acp, if gates.input_empty || gates.acp_escalated => PriorityWake::Acp(msg),
        // Every branch is disabled exactly when `!timers && !input_empty && !acp_escalated`. Without this arm the
        // select panics; staying pending hands the pass to the outer input arm or the timer-restore arm.
        else => std::future::pending::<PriorityWake<T>>().await,
    }
}

/// [`priority_wake_with`] with the original single input gate and the timers enabled (test convenience).
#[cfg(test)]
async fn priority_wake<T>(
    scroll_tick: impl std::future::Future<Output = ()>,
    deferred_draw: impl std::future::Future<Output = ()>,
    animation_tick: impl std::future::Future<Output = ()>,
    resize_debounce: impl std::future::Future<Output = ()>,
    status_line_refresh: impl std::future::Future<Output = ()>,
    input_empty: bool,
    acp: impl std::future::Future<Output = Option<T>>,
) -> PriorityWake<T> {
    priority_wake_with(
        scroll_tick,
        deferred_draw,
        animation_tick,
        resize_debounce,
        status_line_refresh,
        WakeGates {
            input_empty,
            scroll_ok: input_empty,
            timers: true,
            acp_escalated: false,
        },
        acp,
    )
    .await
}

/// Run the main event loop until quit.
///
/// Returns a [`RunResult`] with optional exit info (for the resume hint) and a flag for restarting the binary to pick up a downloaded update.
///
/// The initial theme MUST come from `term_state.initial_theme`; see [`TerminalState::initial_theme`] for why.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run(
    terminal: &mut PagerTerminal,
    connection: crate::acp::AcpConnection,
    pending_startup: fuigo_telemetry::startup::PendingStartup,
    tracing_handle: crate::tracing::TracingHandle,
    config_watcher: &mut ConfigWatcher,
    args: &PagerArgs,
    session_cwd: Option<std::path::PathBuf>,
    remote_settings: Option<fuigo_shell::util::config::RemoteSettings>,
    mut term_state: TerminalState,
    materialized: crate::app::session_startup::MaterializedStartup,
    bg_update_rx: Option<
        tokio::sync::oneshot::Receiver<Option<fuigo_update::auto_update::UpdateAvailable>>,
    >,
    mut writer_event_rx: tokio::sync::mpsc::UnboundedReceiver<crate::render::draw::WriterEvent>,
    reader_thread: &mut ReaderThread,
) -> anyhow::Result<RunResult> {
    crate::unified_log::init(connection.tx.clone());
    crate::unified_log::info("pager started", None, None);
    fuigo_telemetry::startup::enter(fuigo_telemetry::startup::StartupPhase::AppInit);
    // Live handle onto the writer thread's queue: every mid-session out-of-band escape goes
    // through it instead of taking the stderr lock on this thread (see `EscapeWriter`)
    let escape_writer = terminal.backend_mut().writer_mut().escape_writer();
    let mut app = AppView::new(
        connection.tx,
        connection.models,
        connection.available_commands,
        escape_writer,
    );
    app.pending_startup = Some(pending_startup);
    app.tracing_rx = Some(tracing_handle.rx);
    // Startup terminal height for the auto-compact derivation; kept fresh by `Event::Resize` from here on
    // 0 (probe failure) never forces compact
    app.last_known_terminal_rows = crossterm::terminal::size().map(|(_, r)| r).unwrap_or(0);
    // Leader mode: a live `leader_status_rx` means the pager is connected via a leader
    // The dashboard itself is NOT gated on this flag (it renders local sessions regardless)
    // `leader_mode` only controls whether we additionally poll the leader roster (see the roster-poll arm below)
    app.leader_mode = connection.leader_status_rx.is_some();
    let leader_flag_notes = connection.leader_flag_notes;
    app.screen_mode = term_state.screen_mode;
    // `AppView::new` precedes the terminal's resolved screen mode
    // Rebuild the registry at this I/O boundary; the later config-aware rebuild preserves this mode while adding the optional mouse-reporting action
    app.registry = crate::actions::ActionRegistry::defaults_for(term_state.screen_mode);
    // Agent/dashboard prompts pick the mode up at their creation sites (`apply_app_scoped_gates` / `ensure_dashboard_state`)
    // The welcome prompt already exists, so inject here
    app.welcome_prompt.set_screen_mode(term_state.screen_mode);
    if app.screen_mode.is_minimal() && term_state.relaunched_into_minimal {
        app.minimal_state.welcome_pending = true;
    }
    if term_state.relaunched_into_minimal && app.screen_mode.is_minimal() {
        app.screen_mode_switch_hint = Some("Switched to minimal mode · /fullscreen to go back");
    } else if term_state.relaunched_into_fullscreen && !app.screen_mode.is_minimal() {
        app.screen_mode_switch_hint = Some("Switched to fullscreen mode · /minimal to go back");
    }
    let remote_permission_mode = remote_settings
        .as_ref()
        .and_then(|s| s.permission_mode.as_deref());
    let launch_yolo = fuigo_shell::util::config::effective_yolo_for_launch(
        args.yolo,
        args.permission_mode_flag.as_deref(),
        remote_permission_mode,
    );
    app.default_yolo = launch_yolo.yolo;
    // `--permission-mode plan` starts the first session in plan mode (applied in `handle_session_created`)
    app.launch_plan_mode = args.permission_mode_flag.as_deref() == Some("plan");
    // Hoisted so it can be re-applied after `load_initial_ui_config()` replaces `current_ui` below
    let launch_auto = fuigo_shell::util::config::effective_auto_for_launch(
        args.yolo,
        args.permission_mode_flag.as_deref(),
        remote_permission_mode,
        fuigo_shell::util::config::default_interactive_permission_mode(),
    );
    if launch_auto {
        app.current_ui.permission_mode = Some("auto".into());
    }
    // One effective-config read for launch-mode ownership, the display resolve below, and the plugin-CTA marketplace key
    // The launch resolvers above keep their own internal read
    let launch_effective_config = fuigo_shell::config::load_effective_config().ok();
    use std::io::IsTerminal as _;
    if args
        .client_identifier
        .as_deref()
        .is_none_or(|id| id == PAGER_CLIENT_TYPE)
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal()
        && let Some(raw) = launch_effective_config.as_ref()
    {
        let memory = fuigo_shell::config::MemoryConfig::resolve_with_override(
            args.memory_enabled_override(),
            raw,
            remote_settings.as_ref(),
        );
        if memory.enabled && (memory.dream.insights || memory.dream.pager_insights_default) {
            app.dream_notice = Some(super::app_view::DreamNotice::new(fuigo_config::fuigo_home()));
        }
    }
    let launch_effective_ui = launch_effective_config
        .as_ref()
        .and_then(|root| root.get("ui").cloned());
    // Soft-default owns the mode only when neither CLI nor effective TOML claimed it; while owned, `settings/update` pushes may re-arm it
    let cli_owns_mode = args.yolo || args.permission_mode_flag.is_some();
    let toml_owns_mode = launch_effective_ui
        .as_ref()
        .and_then(fuigo_shell::util::config::permission_mode_from_ui_if_set)
        .is_some();
    app.permission_mode_from_soft_default = !cli_owns_mode && !toml_owns_mode;
    app.permission_mode_from_cli = cli_owns_mode;
    // Cached pin snapshot gating dispatch's runtime always-approve toggles
    // A mid-session pin change is missed here, but only cosmetically: the agent's permission manager re-clamps yolo authoritatively at decision time
    app.yolo_policy_block = launch_yolo.policy_block;
    if let Some(warning) = launch_yolo.blocked_warning {
        tracing::warn!("{warning}");
        crate::unified_log::warn(warning, None, None);
        // Consumed by `switch_to_agent` once the first agent view opens.
        app.yolo_launch_block_notice = Some(warning);
    }
    app.require_plan_approval = fuigo_shell::util::config::load_require_plan_approval();
    app.plan_mode = !args.no_plan;
    app.subagents = !args.no_subagents;
    app.ask_user = !args.no_ask_user;
    app.chat_mode = args.chat();
    app.restore_code = args.restore_code.then_some(true);
    let mut broken_profile = None;
    if let Some(ref agent) = args.agent {
        match crate::headless::resolve_agent_arg(agent) {
            crate::headless::ResolvedAgent::FilePath(path) => {
                match fuigo_shell::agent::config::AgentDefinition::from_file(&path) {
                    Ok(def) => app.agent_override = Some(def.to_json_value()),
                    Err(_) => {
                        broken_profile = Some(path);
                        app.agent_override = Some(
                            fuigo_shell::session::tool_policy::ToolPolicy::empty(
                                "unavailable-profile",
                            )
                            .to_json_value(),
                        );
                    }
                }
            }
            crate::headless::ResolvedAgent::Name(name) => {
                app.agent_override = Some(serde_json::Value::String(name));
            }
        }
    }
    let headless_only: &[(&str, bool)] = &[
        ("--agents", args.agents_json.is_some()),
        ("--max-turns", args.max_turns.is_some()),
        ("--memory-flush", args.memory_flush),
        ("--peer", args.peer),
    ];
    for &(flag, set) in headless_only {
        if set {
            tracing::warn!("{flag} is only supported in headless mode (-p); ignored in TUI");
        }
    }
    tracing::info!(
        cli_restore_code = args.restore_code,
        mapped_restore_code = ?app.restore_code,
        worktree = ?args.worktree,
        resume = ?args.resume_session,
        "RESTORE_CODE_DEBUG: CLI args mapped"
    );
    app.cli_model_override = args
        .model
        .as_deref()
        .map(agent_client_protocol::ModelId::new);
    app.cli_effort_token = args.reasoning_effort.clone();
    app.auth_use_oauth = args.oauth;
    app.show_resolved_model = remote_settings
        .as_ref()
        .and_then(|s| s.show_resolved_model)
        .unwrap_or(true);
    app.sharing_enabled = false;
    app.privacy_notice_rollout = fuigo_config::env_bool("FUIGO_PRIVACY_NOTICE_ROLLOUT")
        .or_else(|| {
            remote_settings
                .as_ref()
                .and_then(|s| s.privacy_notice_rollout)
        })
        .unwrap_or(false);
    app.privacy_banner_reshow_days = std::env::var("FUIGO_PRIVACY_BANNER_RESHOW_DAYS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .or_else(|| {
            remote_settings
                .as_ref()
                .and_then(|s| s.privacy_banner_reshow_days)
        });
    // Local dismiss timestamp for the coding-data privacy banner.
    app.privacy_banner_acked = fuigo_shell::config::load_from_disk().ok().and_then(|root| {
        fuigo_shell::util::config::load_config_from_toml(&root)
            .privacy
            .privacy_banner_acked
    });
    app.plugin_cta_enabled = fuigo_config::env_bool("FUIGO_PLUGIN_CTA")
        .or_else(|| remote_settings.as_ref().and_then(|s| s.plugin_cta))
        .unwrap_or(false);
    app.plugin_cta_marketplace = launch_effective_config
        .as_ref()
        .and_then(plugin_cta_marketplace_from);
    app.workspace_dashboard_enabled = fuigo_config::env_bool("FUIGO_WORKSPACE_DASHBOARD")
        .or_else(|| {
            remote_settings
                .as_ref()
                .and_then(|s| s.workspace_dashboard_enabled)
        })
        .unwrap_or(false);
    // Voice is applied after auth_meta so API-key detection is accurate.
    app.session_picker_grouped = std::env::var("FUIGO_SESSION_PICKER_GROUPED")
        .ok()
        .and_then(|v| match v.as_str() {
            "1" | "true" => Some(true),
            "0" | "false" => Some(false),
            _ => None,
        })
        .or_else(|| {
            fuigo_shell::config::load_effective_config()
                .ok()
                .and_then(|cfg| cfg.get("cli")?.get("session_picker_grouped")?.as_bool())
        })
        .or_else(|| {
            remote_settings
                .as_ref()
                .and_then(|s| s.session_picker_grouped)
        })
        .unwrap_or(true);
    app.cancel_rewind_enabled = connection.cancel_rewind_enabled;
    apply_session_recap_available(&mut app, connection.session_recap_available);
    app.shell_feedback_trace_offer = connection.feedback_trace_offer;

    // Preserve auth methods so logout then re-login works without restarting
    app.auth_methods = connection.auth_methods.clone();

    // Seed auth state from ACP connection metadata.
    // --force-login overrides: show the login screen even when credentials exist.
    let force_login = args.force_login && !connection.auth_methods.is_empty();
    let needs_interactive_login = connection.needs_login || force_login;
    if needs_interactive_login {
        app.welcome_prompt_focused = false;

        if connection.needs_login {
            // Normal path: use the metadata from startup_auth_metadata()
            app.login_label = connection.login_label;
            app.login_method_id = connection.login_method_id;
            app.auth_start_mode = match connection.auth_start_mode {
                crate::acp::AuthStartMode::Pending => super::app_view::AuthMode::Pending,
                crate::acp::AuthStartMode::Command => super::app_view::AuthMode::Command,
            };
        } else {
            // --force-login: find the grok.com method from the advertised list
            let fuigo_com = connection
                .auth_methods
                .iter()
                .find(|m| m.id().0.as_ref() == "grok.com");
            if let Some(method) = fuigo_com {
                app.login_label = Some(method.name().to_string());
                app.login_method_id = Some(method.id().clone());
                let is_provider = method
                    .meta()
                    .as_ref()
                    .and_then(|v| v.get("external_provider"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                app.auth_start_mode = if is_provider {
                    super::app_view::AuthMode::Command
                } else {
                    super::app_view::AuthMode::Pending
                };
            } else {
                // No grok.com method available, use the first method as fallback
                let first = &connection.auth_methods[0];
                app.login_label = Some(first.name().to_string());
                app.login_method_id = Some(first.id().clone());
                app.auth_start_mode = super::app_view::AuthMode::Pending;
            }
        }

        // Skip the login splash screen: auto-trigger login immediately by reusing dispatch_login
        // Effects are stashed and drained after the initial render so the user sees the auth UI right away
        // Empty auth_methods (preferred_method pin with no credentials) is fail-closed: do not invent grok.com / auto-start OIDC
        tracing::info!(
            method_id = ?app.login_method_id,
            methods_empty = connection.auth_methods.is_empty(),
            "auto-triggering login at startup"
        );
    }
    // else: auth_state defaults to Done (already authenticated eagerly)
    // Effects stashed until after the initial render, so the user sees the welcome/auth UI right away
    let mut post_render_effects = if needs_interactive_login {
        if connection.auth_methods.is_empty() {
            // No advertised method. Upstream reached here only when a
            // `preferred_method` pin could not be satisfied, so it showed that
            // pin's error. For Fuigo this is now the ordinary FIRST RUN: no key
            // yet, and no interactive provider configured, because we no longer
            // advertise a vendor login nobody can use.
            //
            // `error: None` keeps it out of the error colour. The welcome menu
            // explains itself, and "Enter API key" is its first row.
            app.set_auth_state(super::app_view::AuthState::Pending { error: None });
            vec![]
        } else {
            dispatch::dispatch(Action::Login, &mut app)
        }
    } else {
        vec![]
    };

    // An explicitly set default that no connection can reach: say why and offer the usable models
    // rather than starting a session that would fail on its first prompt.
    if !needs_interactive_login {
        let explicit = fuigo_shell::config::load_agent_config_disk_only()
            .ok()
            .and_then(|c| c.models.default);
        app.open_model_pick_if_default_unusable(explicit.as_deref());
    }

    app.has_external_auth_provider =
        crate::slash::commands::usage::detect_external_auth_provider(&app.auth_methods);

    if let Some(meta) = connection.auth_meta.as_ref() {
        match serde_json::from_value::<fuigo_shell::auth::AuthMeta>(meta.clone()) {
            Ok(auth_meta) => app.apply_auth_meta(&auth_meta),
            Err(e) => tracing::warn!("failed to deserialize auth_meta: {e}"),
        }
    } else {
        // No cached session: check if the API key is the active credential
        app.is_api_key_auth = app
            .auth_methods
            .iter()
            .any(|m| m.id().0.as_ref() == fuigo_shell::agent::auth_method::FUIGO_API_KEY_METHOD_ID);
        // No AuthMeta on this path: API keys / external auth have no consumer billing surface
        // External auth also hides `/usage`
        if app.is_api_key_auth || app.has_external_auth_provider {
            app.usage_visible = false;
            app.sync_billing_surface_to_agents();
        }
    }

    // After auth so API-key and managed policy resolve correctly
    let voice_mode_enabled = crate::app::resolve_voice_mode_live(
        remote_settings.as_ref().and_then(|s| s.voice_mode_enabled),
        app.is_api_key_auth,
    );
    if !voice_mode_enabled {
        app.voice_cancel_all_dictation();
        app.voice_ui_active = false;
    }
    app.apply_voice_mode_enabled(voice_mode_enabled);

    // Fallback: prefetch may have gate info the shell's AuthMeta missed.
    // Errs on the side of blocking if stale.
    if app.gate.is_none()
        && let Some(rs) = remote_settings.as_ref()
    {
        app.gate = AppView::gate_from_settings(rs);
    }

    // Re-impose the startup gate through the chokepoint
    // Cached auth meta and the settings prefetch may be stale, so a consumer session's gate is deferred for live verification before first paint
    if let Some(gate) = app.gate.take() {
        post_render_effects.extend(app.impose_gate(gate));
    }

    // Load persisted per-ID hidden state
    app.hidden_announcement_ids = fuigo_announcements::read_hidden_announcement_ids().await;

    // Load config layers once, resolve announcements, tips, and feature flags.
    let requirements = fuigo_shell::config::load_merged_requirements();
    let user_config = fuigo_shell::config::load_from_disk().ok();
    let managed_config = fuigo_shell::config::load_managed_config().ok();

    // Full merge when every layer parses; partial merge below if any layer fails.
    let effective_config = match fuigo_shell::config::load_effective_config() {
        Ok(raw) => Some(raw),
        Err(e) => {
            tracing::debug!(error = %e, "failed to load effective config, using partial layers");
            None
        }
    };
    let compat = fuigo_shell::agent::config::resolve_compat_sessions_from_raw(
        effective_config.as_ref().ok_or(()),
        remote_settings.as_ref(),
    );
    app.foreign_session_compat = fuigo_foreign_sessions::EnabledForeignSessionSources {
        claude: compat.claude.sessions,
        codex: compat.codex.sessions,
        cursor: compat.cursor.sessions,
    };

    // Load notification config from [ui.notifications] in config.toml.
    if let Some(ref raw) = effective_config {
        app.notification_service = crate::notifications::NotificationService::new(
            crate::notifications::load_notification_config(raw),
            app.escape_writer.clone(),
        );
        if let Some(table) = raw.as_table() {
            // ConfigLayers has no project layer; the environment overlay excludes [voice].
            // Voice inherits the same resolved endpoints base as chat (config > FUIGO_API_BASE_URL env > default)
            let endpoints_base =
                fuigo_shell::agent::config::EndpointsConfig::from_config_value(raw)
                    .fuigo_api_base_url;
            app.voice_config =
                fuigo_voice::VoiceConfig::from_config_table(table, Some(&endpoints_base));
        }
    }
    // Stamp request-identity headers so the STT handshake attributes voice usage to fuigo-cli server-side (mirrors sampler / imagine)
    // Done after `from_config_table`, which yields a fresh config with these `#[serde(skip)]` fields defaulted to empty
    // Done unconditionally, so the headers apply even when there is no `[voice]` table (or no config at all)
    app.voice_config.client_identifier = crate::client_identity::HEADLESS_CLIENT_TYPE.to_string();
    app.voice_config.user_agent = crate::client_identity::client_user_agent();
    // `/voice` is un-hidden for a local STT server, known only now (auth metadata applied the tier gate earlier)
    app.reapply_tier_restrictions_for_local_stt();

    app.zdr_access_enabled = fuigo_shell::util::config::resolve_zdr_access_enabled(
        requirements.as_ref(),
        user_config.as_ref(),
        managed_config.as_ref(),
        remote_settings.as_ref(),
    );

    app.subscription_watch_interval_secs = remote_settings
        .as_ref()
        .and_then(|rs| rs.subscription_watch_interval_secs);

    // Full layered resolve (env/requirements/remote may beat plain `[ui]`).
    crate::appearance::cache::set_show_thinking_blocks(
        fuigo_shell::util::config::resolve_show_thinking_blocks(
            requirements.as_ref(),
            user_config.as_ref(),
            managed_config.as_ref(),
            remote_settings.as_ref(),
        )
        .value,
    );
    crate::appearance::cache::set_group_tool_verbs(
        fuigo_shell::util::config::resolve_group_tool_verbs(
            requirements.as_ref(),
            user_config.as_ref(),
            managed_config.as_ref(),
            remote_settings.as_ref(),
        )
        .value,
    );
    crate::appearance::cache::set_collapsed_edit_blocks(
        fuigo_shell::util::config::resolve_collapsed_edit_blocks(
            requirements.as_ref(),
            user_config.as_ref(),
            managed_config.as_ref(),
            remote_settings.as_ref(),
        )
        .value,
    );

    // Pre-arrival seed only
    // The authoritative per-session value rides the `session/new` / `session/load` response
    // But `/loop` can be reached from the session-less dashboard and from a session whose response has not landed yet; both need an answer now
    // This is the same resolver the shell runs at spawn, so the seed agrees with the flag as it stands today
    app.scheduler_background_loops_seed =
        fuigo_shell::util::config::resolve_scheduler_background_loops(
            remote_settings
                .as_ref()
                .and_then(|s| s.scheduler_background_loops),
        );

    app.usage_billing_redirect_url = remote_settings
        .as_ref()
        .and_then(|s| s.usage_billing_redirect_url.clone());

    if app.is_access_blocked() {
        app.welcome_prompt_focused = false;
    }

    {
        use fuigo_shell::util::config::{
            resolve_announcements, resolve_slash_command_tags, resolve_tips,
        };

        let remote_announcements = remote_settings
            .as_ref()
            .and_then(|s| s.announcements.as_deref());
        let announcements = resolve_announcements(
            requirements.as_ref(),
            user_config.as_ref(),
            managed_config.as_ref(),
            remote_announcements,
        );
        app.active_announcements = fuigo_announcements::filter_expired(announcements);
        if !app.active_announcements.is_empty() {
            use rand::Rng;
            let idx = rand::rng().random_range(0..app.active_announcements.len());
            app.announcement = app.active_announcements.get(idx).cloned();
        }
        app.sync_session_announcement_slash_gate();

        let remote_tips = remote_settings.as_ref().and_then(|s| s.tips.as_deref());
        app.tips = resolve_tips(
            requirements.as_ref(),
            user_config.as_ref(),
            managed_config.as_ref(),
            remote_tips,
        );

        if !app.tips.is_empty() {
            let fuigo_home = fuigo_tools::util::fuigo_home::fuigo_home();
            app.tip = fuigo_shell::util::tips::pick_and_advance(&app.tips, &fuigo_home);
        }

        // Slash-command dropdown tags: remote base, local [slash_command_tags] wins per key
        // Mutate the shared map in place so every adopter sees it
        let remote_slash_tags = remote_settings
            .as_ref()
            .and_then(|s| s.slash_command_tags.as_ref());
        let empty_toml = toml::Value::Table(Default::default());
        let tags_config = effective_config.as_ref().unwrap_or(&empty_toml);
        *app.command_tags.borrow_mut() = resolve_slash_command_tags(tags_config, remote_slash_tags);
    }

    let hints = fuigo_shell::util::config::resolve_hints(
        effective_config.as_ref(),
        requirements.as_ref(),
        user_config.as_ref(),
        managed_config.as_ref(),
    );
    // Per-tip contextual hints resolve from `[ui.contextual_hints]` (loaded into `app.current_ui` further below) and the remote tier
    // The resolve and the prompt propagation happen after `current_ui` is hydrated
    app.remote_contextual_hints = remote_settings
        .as_ref()
        .and_then(|s| s.contextual_hints.clone());
    app.new_session_worktree_mode = hints.new_session_worktree_mode.into();
    app.fork_worktree_mode = hints.fork_worktree_mode.into();
    // Ephemeral-tip seen counts are intentionally NOT hydrated: the cap is per-session (in-memory `app.tip_seen_counts`), so each run starts fresh

    // Cache whether cwd is inside a git repo (avoids repeated stat() in draw).
    app.cwd_has_git_ancestor = app.cwd.ancestors().any(|p| p.join(".git").exists());

    // Probe / auto-cadence / terminal telemetry; see `display_refresh_startup`
    let motion = if app.screen_mode.is_reader() {
        super::display_refresh_startup::MotionClocks {
            min_draw_interval: Duration::from_millis(16),
            scroll_cadence: Duration::from_millis(16),
        }
    } else {
        super::display_refresh_startup::start(
            requirements.as_ref(),
            user_config.as_ref(),
            managed_config.as_ref(),
            remote_settings.as_ref(),
        )
    };
    let min_draw_interval = motion.min_draw_interval;
    let scroll_cadence = motion.scroll_cadence;

    // Collect structured startup warnings from the terminal diagnostics engine.
    // These are stored on AppView and rendered as a dismissible in-app banner when the user enters an agent session
    {
        let ctx = crate::terminal::terminal_context();
        let query = crate::diagnostics::probes::LiveTmuxProbe;
        let snapshot = crate::diagnostics::probes::collect_startup_tui(
            ctx,
            crate::diagnostics::probes::TuiProbeEvidence {
                fullscreen_active: term_state.screen_mode.is_fullscreen(),
                kitty_flags_pushed: crate::app::kitty_flags_pushed(),
                xtversion: crate::terminal::xtversion::detected(),
            },
            term_state.is_control_mode,
            &query,
        );
        let mut warnings = crate::diagnostics::collect_startup_warnings(&snapshot);
        warnings.extend(crate::diagnostics::diagnose_wayland_data_control_from_snapshot(&snapshot));
        let notif_warnings = crate::diagnostics::collect_notification_warnings_with_method(
            &snapshot,
            app.notification_service.config().method,
            app.notification_service.protocol(),
            app.notification_service.config().condition,
        );
        // Deduplicate by category: general terminal warnings beat notification-specific ones
        // (DcsPassthrough can fire from both sources when allow-passthrough is off.)
        let mut seen = std::collections::HashSet::new();
        for w in &warnings {
            seen.insert(w.category);
        }
        let mut all_warnings = warnings;
        all_warnings.extend(
            notif_warnings
                .into_iter()
                .filter(|w| seen.insert(w.category)),
        );
        if !all_warnings.is_empty() {
            tracing::info!("Collected {} startup warnings", all_warnings.len());
        }
        // WezTerm without the Kitty keyboard protocol breaks local input (Shift+Enter can't insert newlines)
        // Its banner therefore shows directly (no SSH gate) and first; see `assemble_startup_warnings`
        // `xtversion::detected()` is structurally `None` here (the probe is only sent further down, right before the input reader thread is spawned)
        // This banner thus covers env-detected WezTerm; the SSH shape shows in /doctor once the async reply has landed
        let wezterm_warning = crate::diagnostics::wezterm_kitty_keyboard_warning(&snapshot);
        // Wayland no-data-control skips the SSH gate of `summarize_warnings`: the broken shape is local (see `assemble_startup_warnings`)
        let wayland_clipboard_warning = all_warnings
            .iter()
            .find(|w| w.category == crate::diagnostics::WarningCategory::WaylandNoDataControl);
        let sandbox_profile_warning =
            crate::diagnostics::sandbox_profile_conflict_warning(&app.cwd);
        app.startup_warnings = crate::diagnostics::assemble_startup_warnings(
            wezterm_warning.as_ref(),
            wayland_clipboard_warning,
            sandbox_profile_warning.as_ref(),
            crate::diagnostics::summarize_warnings(&all_warnings, snapshot.terminal.is_ssh)
                .into_iter()
                .collect(),
        );
        // W-SEC-13: the stderr lines about sandbox settings are gone once the TUI takes the screen. Before the terminal
        // banners, so the single banner slot shows a sandbox problem first.
        app.startup_warnings.splice(
            0..0,
            crate::diagnostics::sandbox_config_startup_warnings(
                fuigo_sandbox::sandbox_config_warnings(),
            ),
        );
        // A sandbox profile is set but this platform cannot enforce it (Windows): the pre-TUI stderr line is gone once
        // the TUI takes the screen, so show it loudly on the first screen. First, so it wins the single banner slot.
        if let Some(w) = crate::startup::sandbox_unavailable_startup_warning(
            fuigo_sandbox::unavailable_warning().as_deref(),
        ) {
            app.startup_warnings.insert(0, w);
        }
        crate::startup::add_block_outside_warning(
            &mut app.startup_warnings,
            fuigo_shell::config::block_outside_without_sandbox_now(&app.cwd).await,
        );
        // Leader mode: the stderr lines about flags the leader ignores are gone once the TUI takes the screen. Show
        // them on the welcome screen, and in the first session on screen (or after quitting) as a leader notice.
        for note in leader_flag_notes {
            app.startup_warnings.push(crate::startup::StartupWarning {
                severity: crate::startup::WarningSeverity::Warning,
                message: note.clone(),
                action: None,
            });
            app.note_leader_notice(note);
        }
        // `--deny` kept this process out of the leader: the stderr line is painted over, so say it here too.
        app.startup_warnings
            .extend(crate::app::leader_skipped_by_deny_warning());
        // An explicit default that needs Flux Router while only a subscription is connected: say why.
        if let Some(explicit) = fuigo_shell::config::load_agent_config_disk_only()
            .ok()
            .and_then(|config| config.models.default)
        {
            let route_kind = app
                .models
                .available
                .iter()
                .find(|(id, info)| id.0.as_ref() == explicit || info.name == explicit)
                .and_then(|(_, info)| crate::app::default_check::route_kind_of(info));
            if let Some(note) = crate::app::default_check::unusable_default_note(
                &app.sign_in_status,
                Some(&explicit),
                route_kind,
            ) {
                app.startup_warnings.push(crate::startup::StartupWarning {
                    severity: crate::startup::WarningSeverity::Warning,
                    message: note,
                    action: None,
                });
            }
        }
        // A stale `fuigo` earlier on PATH runs instead of this one; say so, naming both paths.
        let current_exe = std::env::current_exe().unwrap_or_default();
        if let Some(other) = crate::install_check::other_installs_on_path().first() {
            app.startup_warnings.push(crate::startup::StartupWarning {
                severity: crate::startup::WarningSeverity::Warning,
                message: crate::install_check::warning_text(
                    &current_exe,
                    fuigo_version::VERSION,
                    other,
                ),
                action: Some("Run `fuigo doctor` for details.".to_string()),
            });
        }
    }

    if let Some(path) = broken_profile {
        app.startup_warnings.push(crate::startup::StartupWarning {
            severity: crate::startup::WarningSeverity::Warning,
            message: format!(
                "Could not load agent profile '{}'. Starting without tools.",
                fuigo_config::config_override::tidy_note_text(&path.to_string_lossy(), 160)
            ),
            action: None,
        });
    }

    // Apply initial config (may come from existing ~/.fuigo/pager.toml).
    let mut initial_config = config_watcher.current().clone();
    // The cache holds the USER compact value; the render value is derived (auto-compact while the startup terminal is short)
    initial_config.prompt.compact = crate::views::agent::effective_compact(
        crate::appearance::cache::load(),
        app.last_known_terminal_rows,
    );
    initial_config.show_timestamps = crate::appearance::cache::load_timestamps();
    initial_config.show_timeline = crate::appearance::cache::load_show_timeline();
    let tick_interval = initial_config.animation.tick_interval();
    crate::appearance::set_tab_width(initial_config.scrollback.display.tab_width);
    app.set_appearance(initial_config);

    // Seed app state from disk once at the I/O boundary so dispatch stays sans-IO
    app.current_ui = load_initial_ui_config();
    crate::views::file_search::set_outside_workspace_listing(
        app.current_ui.at_picker_outside_workspace.unwrap_or(true),
    );
    // Here rather than from the row's own update: that runs only once an agent view is on screen
    // A welcome-only session would otherwise be missing from the denominator adoption is measured against
    crate::app::status_line::metrics::global().report_config(app.status_line_config());
    // Field-tolerant: a whole-`UiConfig` default (malformed unrelated `[ui]` field) must not wipe a valid `show_timeline`
    // Nor may it leave appearance / cache / `current_ui` disagreeing
    // `/timeline` and the rail all read the same canonical value after this sync and the `prime` below
    let show_timeline = crate::appearance::cache::load_show_timeline();
    app.current_ui.show_timeline = Some(show_timeline);
    if app.appearance.show_timeline != show_timeline {
        let mut config = app.appearance.clone();
        config.show_timeline = show_timeline;
        app.set_appearance(config);
    }
    // Single-key load so a malformed unrelated `[ui]` field cannot wipe this.
    let page_flip_on_send = crate::appearance::cache::load_page_flip_on_send();
    app.current_ui.page_flip_on_send = Some(page_flip_on_send);
    // Disk load replaces `current_ui`
    // Assign one policy-clamped resolved launch mode unconditionally (CLI > TOML > remote > Ask)
    // Disk Auto then cannot win over `--permission-mode ask`
    // A policy-clamped remote AlwaysApprove cannot leave the UI claiming AlwaysApprove while enforcement is Ask
    let display_mode: &'static str = if launch_auto {
        "auto"
    } else if launch_yolo.yolo {
        "always-approve"
    } else if let Some(cli) = args.permission_mode_flag.as_deref() {
        // CLI always-approve/auto that did not become launch_yolo/launch_auto (policy pin / gate) display as Ask
        fuigo_shell::util::config::clamped_display_permission_mode(
            fuigo_shell::util::config::parse_permission_mode_canonical(cli),
        )
    } else {
        fuigo_shell::util::config::resolved_display_permission_mode(
            launch_effective_ui.as_ref(),
            remote_permission_mode,
        )
    };
    app.current_ui.permission_mode = Some(display_mode.to_string());
    super::dispatch::downgrade_displayed_auto_if_gated(&mut app);
    // Seed `/auto` feature-gate visibility from the resolved gate (so `/auto` is offered on the welcome prompt when available)
    app.sync_permission_mode_slash_gate();
    // Settings UI language (`[ui].voice_stt_language`) overrides `[voice].language` when set
    // Store the preference (including client-only `auto`); the voice crate resolves the wire code at STT connect
    // When unset, keep whatever `from_config_table` loaded (default `en`, or an explicit `[voice].language`)
    // Must run after `load_initial_ui_config()` hydrates `current_ui` from disk.
    if let Some(ref pref) = app.current_ui.voice_stt_language {
        app.voice_config.language =
            crate::settings::canonical_voice_stt_language(Some(pref)).to_string();
    }
    // Seed the Voice shortcut gate's process-global mirror for key-routing and view code without an `AppView`
    // The chord intercept reads `current_ui` live and the settings setter updates both
    crate::app::VOICE_KEYBIND_ENABLED.store(
        app.current_ui.voice_keybind_enabled.unwrap_or(true),
        std::sync::atomic::Ordering::Release,
    );
    // Resolve the per-tip contextual hints now that `current_ui` is hydrated and propagate the prompt-relevant tips to any agents built at startup
    // New agents adopt the gates at creation; settings toggles re-apply at runtime
    let resolved_hints = fuigo_shell::util::config::resolve_contextual_hints(
        &app.current_ui.contextual_hints,
        app.remote_contextual_hints.as_ref(),
    );
    app.apply_contextual_hints(resolved_hints);

    // Opt-in mouse-reporting toggle shortcut (Ctrl+R on scrollback)
    // Off unless explicitly enabled
    // Resolved in shell config (env override > effective config > parsed `UiConfig` field)
    // A partial `UiConfig` deserialize failure thus cannot silently drop it
    let mouse_toggle = fuigo_shell::util::config::resolve_mouse_reporting_toggle(
        effective_config.as_ref(),
        &app.current_ui,
    );
    app.registry = crate::actions::ActionRegistry::defaults_with_config_for(
        term_state.screen_mode,
        mouse_toggle.value,
    );
    // Cache the flag so the `/toggle-mouse-reporting` slash command can gate its visibility/execution without re-reading config per keystroke
    crate::app::MOUSE_REPORTING_TOGGLE_ENABLED
        .store(mouse_toggle.value, std::sync::atomic::Ordering::Release);
    let action_registered = app
        .registry
        .find(crate::actions::ActionId::ToggleMouseCapture)
        .is_some();
    crate::unified_log::info(
        "mouse_reporting_toggle.startup",
        None,
        Some(serde_json::json!({
            "enabled": mouse_toggle.value,
            "source": mouse_toggle.source.to_string(),
            "ui_config_field": app.current_ui.mouse_reporting_toggle,
            "action_registered": action_registered,
            "shortcut": "Ctrl+R",
            "context": "scrollback_focused_only",
            "slash_command": "/toggle-mouse-reporting",
            "note": "the toggle chord is scrollback-only; press Tab to focus scrollback first, or use /toggle-mouse-reporting from anywhere",
        })),
    );
    let config_session_bools = load_initial_config_session_bools();
    app.show_tips = config_session_bools.show_tips;
    app.auto_update = config_session_bools.auto_update;
    app.ask_user_question_timeout_enabled = config_session_bools.ask_user_question_timeout_enabled;
    app.subagent_model_inheritance = crate::settings::FeatureTiers::load(
        fuigo_shell::agent::config::Feature::SubagentModelInheritance,
    );
    // Prime thread-local caches so first render doesn't hit disk.
    crate::appearance::cache::prime(&app.current_ui);
    // Apply the remote soft default for text selection (flash | hold | word_select) when the user has set none locally
    // An explicit local `keep_text_selection` always wins
    crate::appearance::cache::apply_remote_keep_text_selection_default(
        remote_settings
            .as_ref()
            .and_then(|s| s.keep_text_selection_default.as_deref()),
        &app.current_ui,
    );
    // Re-derive the render-value compact flag from the hydrated `current_ui`
    // The seed above used the pre-hydration disk read, which layered/remote config can contradict
    // The canonical single-writer corrects it (and fans out to any startup agents) before the first draw
    app.apply_effective_compact();

    // Apply the scroll settings from the caches (seeded by `prime` above)
    // FUIGO_SCROLL_SPEED/_MODE/_LINES and FUIGO_INVERT_SCROLL env overrides apply on first load
    app.scroll_config = crate::input::mouse::ScrollConfig::from_settings();

    // Fire-and-forget XTVERSION query
    // Must sit immediately before the input reader thread is spawned so no earlier stdin consumer eats the reply
    // DA2 shares that constraint but runs earlier, in `init_terminal`, so its version is resolved when the startup telemetry above is emitted
    if !app.screen_mode.is_reader() {
        crate::terminal::xtversion::probe_at_startup();
    }

    // Read terminal events on a dedicated thread and forward them over an mpsc channel
    // The main `select!` consumes via `input_rx.recv()`, which is cancellation-safe
    // When another arm wins, the recv future is dropped and re-created without losing the wakeup
    // Polling crossterm's `EventStream` directly in the select is NOT safe
    // Dropping its `next()` future mid-poll (a losing arm) strands its background waker (crossterm #936)
    // Input on an idle screen was then not serviced until an unrelated arm happened to re-poll (every ~20s via recap_poll)
    // The always-on tracing_rx tick used to mask this by re-polling ~30Hz; the dedicated thread removes that dependency
    let (input_tx, mut input_rx) = tokio::sync::mpsc::unbounded_channel::<TimedInputEvent>();
    // Folder-trust verdict, seeded BEFORE the first render and before any session is created (no repo-local MCP/LSP/hooks/plugins have loaded yet)
    // It also precedes the reader thread start, for the type-ahead gate just below
    // Feature-off (kill-switch / opt-out / local build) resolves `Trusted`, so this stays `TrustState::Done`
    seed_trust_state(&mut app, remote_settings.as_ref(), session_cwd.as_deref());
    seed_consent_state_from_gate(
        &mut app,
        remote_settings
            .as_ref()
            .and_then(|s| s.consent_gate.as_ref()),
    );

    // Type-ahead captured while the app was still loading (see `init_terminal`), replayed only when the composer is already the active consumer
    // A startup screen still being up means the keys are dropped, not replayed
    let mut startup_typeahead = std::mem::take(&mut term_state.startup_typeahead);
    if app.ready_for_startup_typeahead() {
        // Composer is already the active input consumer (authed and trusted, with access)
        // Replay ahead of the reader thread so a prompt typed while loading lands first
        // "Typed-while-loading" comes before "typed-during-connect" (kernel-buffered, read once the reader starts)
        replay_startup_typeahead(&input_tx, &mut startup_typeahead);
    } else if !startup_typeahead.is_empty() {
        // A startup screen (login/auth, folder-trust, paywall, ZDR) is still up.
        // Replaying now would let that screen consume the keys (a prompt starting with "n" would answer the folder-trust question and quit)
        // Deferring the replay until the screen resolves cannot restore order: keystrokes typed after the answer are already ahead in the channel
        // Drop it; better than answering a prompt or scrambling the composer
        // The common authed and trusted launch takes the branch above
        crate::unified_log::debug(
            "startup type-ahead dropped (startup screen pending)",
            None,
            Some(serde_json::json!({ "count": startup_typeahead.len() })),
        );
    }
    // Everything already in the channel (the replayed type-ahead) predates this instant; everything the
    // reader thread pushes from here on is live input typed with the composer up
    let live_input_started_at = std::time::Instant::now();
    // The reader thread owns the sole strong sender
    // When it dies (e.g. a terminal spewing bytes crossterm cannot parse) or on shutdown (`input_rx` dropped), the channel closes.
    // `input_rx.recv()` then returns `None`, exiting the loop
    let reader_input_tx = input_tx;
    // Set true around tty handoffs (e.g. $EDITOR) so the reader stops touching stdin and the inheriting child process keeps every keystroke.
    // The handoff does not proceed until `reader_parked` acknowledges this pause
    let input_paused = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader_paused = input_paused.clone();
    // Set by the reader once it has parked (stopped calling crossterm) so the $EDITOR handoff can wait for it
    // poll/read share one global lock, so the main-thread drain must be the sole crossterm caller
    let reader_parked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader_parked_thread = reader_parked.clone();
    // The caller owns the handle: teardown joins this thread before the kitty pop fence reads stdin
    *reader_thread = ReaderThread::spawn(reader_input_tx, reader_paused, reader_parked_thread);
    let mut acp_rx = connection.rx;
    let connection_cancel = connection.cancel;
    let mut leader_status_rx = connection.leader_status_rx;
    let mut tasks: JoinSet<TaskResult> = JoinSet::new();
    let (progress_tx, mut progress_rx) =
        tokio::sync::mpsc::unbounded_channel::<effects::RestoreProgressMsg>();

    // Voice STT pipeline starts lazily on the first successful `/voice` (see `VoiceState::ColdStart`), not at launch
    // That avoids background work for users who never enable voice mode
    // `AUDIO_SUPPORTED` reflects whether mic capture is compiled in
    // It is true for production CLI builds on macOS/Windows (cpal) and Linux (subprocess recorder)
    // It is false for Bazel builds (no capture in the test sandbox)
    let mut voice_rx = None::<tokio::sync::mpsc::Receiver<fuigo_voice::VoiceEvent>>;
    app.voice_auth = Some(crate::voice::build_voice_auth(
        connection.auth_manager.clone(),
    ));
    // Remote control (REM/R3) exists only with a compiled relay, the feature on, `auto_connect` and a paired phone;
    // otherwise nothing is created and its select arm below never wakes.
    crate::phone::remote::at_start(&mut app);

    // Animation tick: only scheduled when there are running entries.
    let mut tick_interval = tick_interval;
    let mut animation_tick_at: Option<Instant> = None;
    // P196: see `StaleStateFence`; `acp_first_pass` makes the next pass skip the animation arm so the ACP arm runs first.
    let mut stale_fence = StaleStateFence::default();
    let mut acp_first_pass = false;
    // `TimerStreak` (reverse fairness) and `ScrollGate` (wheel stream under continuous input).
    let mut timer_streak = TimerStreak::default();
    let mut timer_won = false;
    let mut scroll_gate = ScrollGate::default();

    // Whether the extra Kitty keyboard layer (WASD release events) is currently pushed for the /gboom game
    // Synced to `gboom_active` each iteration so it is popped on every close path
    let mut gboom_keyboard_pushed = false;

    const BILLING_POLL_INTERVAL: Duration = Duration::from_secs(30);
    let mut billing_poll_at: Option<Instant> = None;

    // `[ui.status_line] refresh_interval`: re-runs a command row on a timer.
    // Read once, like the section it comes from, so a future config reload must run this arming again
    // Left unset while the config reserves no row
    // Re-derived on a mode switch (`run_pending_mode_switch`).
    let mut status_line_refresh_interval: Option<Duration> = status_line_refresh_arming(&app);
    let mut status_line_refresh_at: Option<Instant> =
        status_line_refresh_interval.map(|interval| Instant::now() + interval);

    const GATE_POLL_INTERVAL: Duration = Duration::from_secs(30);
    let mut gate_poll_at: Option<Instant> = None;

    // Free-to-paid subscription watch (see `app::subscription`)
    let mut subscription_watch_at: Option<Instant> = if app.subscription_watch_wanted() {
        app.subscription_watch_interval()
            .map(|iv| Instant::now() + iv)
    } else {
        None
    };

    // Live dashboard roster poll.
    // Armed to fire immediately at loop start so an already-open dashboard refreshes without waiting a full interval
    const ROSTER_POLL_INTERVAL: Duration = Duration::from_secs(2);
    let mut roster_poll_at: Option<Instant> = Some(Instant::now());
    let mut summary_views = Vec::new();

    // Pre-generate the automatic "return-from-away" recap while the terminal is unfocused, so it's already in the scrollback when the user returns
    // The arm is a cheap no-op while focused / not-yet-eligible
    // The heavy lifting (the model call) only fires once per away period via `should_pregenerate_away_recap`
    const RECAP_POLL_INTERVAL: Duration = Duration::from_secs(20);
    let mut recap_poll_at: Option<Instant> = Some(Instant::now() + RECAP_POLL_INTERVAL);

    // Folder trust is seeded earlier (before the reader thread) so the startup type-ahead gate can consult it; see `seed_trust_state` above

    let mut presenter = Presenter::new();
    // A timed-out handoff stays queued but cannot synchronously retry until this deadline fires
    // Feedback is one-shot per editor/pager request, even across multiple deferred attempts
    let mut suspend_retry_after: Option<Instant> = None;
    let mut suspend_wait_reports = SuspendWaitReports::default();

    // Initial render
    presenter.request_presentation(&mut app, terminal, false);

    // Request bundle status only; the shell auto-syncs post-auth
    if matches!(app.auth_state, AuthState::Done) {
        let effs = dispatch::dispatch(Action::RequestBundleStatus, &mut app);
        if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
            return Ok(finish_run(&mut app));
        }
        // Fetch billing early so the welcome screen can show a credit warning.
        if app.usage_visible {
            let effs = vec![super::actions::Effect::FetchAppBilling { nonce: 0 }];
            if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
                return Ok(finish_run(&mut app));
            }
        }
        // Fetch changelog off the render path so the welcome screen can display bullets and /release-notes uses the cached result
        let effs = vec![super::actions::Effect::FetchChangelog];
        if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
            return Ok(finish_run(&mut app));
        }
        if !app.has_access() {
            gate_poll_at = Some(Instant::now() + GATE_POLL_INTERVAL);
        }
    }

    if !post_render_effects.is_empty()
        && process_effects(post_render_effects, &mut tasks, &mut app, &progress_tx)
    {
        return Ok(finish_run(&mut app));
    }

    // Session startup from pre-materialized CLI intent.
    // These actions are dispatched UNCONDITIONALLY: the session-creating chokepoints self-gate until auth and folder trust both resolve
    use crate::app::session_startup::MaterializedStartup;
    if let Some(project) = args.pinned_local_resume_cwd.as_deref() {
        let session_id = match &materialized {
            MaterializedStartup::Resume { session_id, .. } => Some(session_id),
            MaterializedStartup::Fork {
                parent_session_id, ..
            } => Some(parent_session_id),
            _ => None,
        };
        app.pinned_local_resume =
            session_id.map(|id| (id.clone(), fuigo_paths::path_from_key(project)));
    }
    let startup_action = match &materialized {
        MaterializedStartup::Resume {
            session_id,
            deferred_local_miss,
            suppress_code_restore,
            ..
        } if args.worktree.is_some() => {
            tracing::info!(
                session_id,
                restore_code = ?app.restore_code,
                "RESTORE_CODE_DEBUG: worktree+resume path taken"
            );
            // Materialization-time provenance for the worktree failure hint; the effect matches it against the exact deferred target
            app.resume_local_miss = deferred_local_miss.then(|| session_id.clone());
            if *suppress_code_restore {
                app.suppress_code_restore_once = Some(session_id.clone());
            }
            Some(Action::NewWorktreeSession {
                load_session_id: Some(session_id.clone()),
                label: args.worktree.as_ref().filter(|s| !s.is_empty()).cloned(),
                git_ref: args.worktree_ref.clone(),
            })
        }
        MaterializedStartup::Resume {
            session_id,
            suppress_code_restore,
            ..
        } => {
            // CLI resume has no roster entry: `chat_kind` on LoadSession is the conversation-entry bit only (false here)
            // Process-wide `--chat` still stamps kind=chat via SessionFlags.chat_mode in the load effect
            // Local Build disk rows are refused in dispatch / startup
            if *suppress_code_restore {
                app.suppress_code_restore_once = Some(session_id.clone());
            }
            Some(Action::LoadSession(
                session_id.clone(),
                session_cwd.clone(),
                false,
            ))
        }
        MaterializedStartup::NewWithId { session_id } if args.worktree.is_some() => {
            // Stash preferred id; `dispatch_new_worktree_session` consumes it and passes through `CreateWorktreeSession.preferred_session_id`
            // The worktree and the ACP session then use the CLI-chosen id (not an auto `pager-*`)
            app.deferred_startup.preferred_session_id = Some(session_id.clone());
            Some(Action::NewWorktreeSession {
                load_session_id: None,
                label: args.worktree.as_ref().filter(|s| !s.is_empty()).cloned(),
                git_ref: args.worktree_ref.clone(),
            })
        }
        MaterializedStartup::NewWithId { session_id } => {
            Some(Action::NewSessionWithId(session_id.clone()))
        }
        MaterializedStartup::Fork {
            parent_session_id,
            parent_cwd,
            new_session_id,
            suppress_code_restore,
            ..
        } => {
            if *suppress_code_restore {
                app.suppress_code_restore_once = Some(parent_session_id.clone());
            }
            Some(Action::StartupForkSession {
                parent_session_id: parent_session_id.clone(),
                parent_cwd: parent_cwd.clone().or(session_cwd.clone()),
                new_session_id: new_session_id.clone(),
            })
        }
        MaterializedStartup::NewAuto if args.worktree.is_some() => {
            Some(Action::NewWorktreeSession {
                load_session_id: None,
                label: args.worktree.as_ref().filter(|s| !s.is_empty()).cloned(),
                git_ref: args.worktree_ref.clone(),
            })
        }
        MaterializedStartup::NewAuto => None,
    };

    if let Some(action) = startup_action {
        let effs = dispatch::dispatch(action, &mut app);
        if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
            return Ok(finish_run(&mut app));
        }
        presenter.request_presentation(&mut app, terminal, false);
    } else if args.worktree.is_some() {
        // --worktree only: create a worktree and a new session
        let effs = dispatch::dispatch(
            Action::NewWorktreeSession {
                load_session_id: None,
                label: args.worktree.as_ref().filter(|s| !s.is_empty()).cloned(),
                git_ref: args.worktree_ref.clone(),
            },
            &mut app,
        );
        if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
            return Ok(finish_run(&mut app));
        }
        presenter.request_presentation(&mut app, terminal, false);
    } else if args.initial_prompt().is_none() && !minimal_will_open_session(&term_state, &app) {
        // No session work follows: startup ends at interactive.
        app.finish_startup(fuigo_telemetry::startup::StartupOutcome::Ok);
    }

    // Initial prompt from the CLI positional (`fuigo "fix the bug"`)
    // When already authenticated, hand it to the shared dispatcher helper (same `NewSession`/`SendPrompt` path the welcome screen uses)
    // ZDR-blocked accounts cannot start a session, so drop the prompt
    // This mirrors the deferred post-login path, which clears the startup prompt for ZDR-blocked accounts
    // When not yet authenticated, stash it for `AuthComplete`
    if let Some(initial_prompt) = args.initial_prompt() {
        if !app.session_startup_allowed() {
            app.deferred_startup.prompt = Some(initial_prompt.to_string());
        } else if !app.is_zdr_blocked() {
            let effs = dispatch::dispatch_initial_prompt(&mut app, initial_prompt.to_string());
            if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
                return Ok(finish_run(&mut app));
            }
            presenter.request_presentation(&mut app, terminal, false);
        } else {
            // ZDR drops the prompt; no session follows, so startup ends at interactive.
            app.finish_startup(fuigo_telemetry::startup::StartupOutcome::Ok);
        }
    }

    // `fuigo dashboard` startup: open the dashboard view immediately
    // The CLI subcommand wrote a `FUIGO_OPEN_DASHBOARD_AT_STARTUP=1` env var so we don't have to thread a flag through every arg struct
    if std::env::var("FUIGO_OPEN_DASHBOARD_AT_STARTUP").as_deref() == Ok("1") {
        // SAFETY: we are pre-multithreaded init for this app loop.
        unsafe { std::env::remove_var("FUIGO_OPEN_DASHBOARD_AT_STARTUP") };
        if app.session_startup_allowed() {
            let effs = dispatch::dispatch(Action::OpenDashboard, &mut app);
            if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
                return Ok(finish_run(&mut app));
            }
            presenter.request_presentation(&mut app, terminal, false);
        } else {
            // Not signed in yet: the env var is already consumed
            // Without a stash the request would be silently dropped and the post-login flow would land on the welcome screen
            // Defer to the `AuthComplete` handler (mirrors the deferred session/prompt owner)
            app.deferred_startup.open_dashboard = true;
        }
    }

    // Minimal (scrollback-native) mode has no welcome screen: the live region only renders for an Agent view
    // If nothing above started a session (no resume / initial prompt / worktree / dashboard), open an empty one so the user lands at the prompt
    // Unauthenticated / ZDR-blocked startup stays on Welcome, where `crate::minimal::live` shows a sign-in hint instead of a blank region
    if minimal_will_open_session(&term_state, &app) {
        if app.session_startup_allowed() {
            // Already authenticated and trusted: open the empty session now so the user lands directly at the prompt
            let effs = dispatch::dispatch(Action::NewSession, &mut app);
            if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
                return Ok(finish_run(&mut app));
            }
            presenter.request_presentation(&mut app, terminal, false);
        } else {
            // Sign-in (or folder-trust) still pending: minimal renders the device / external sign-in flow in its live region
            // Defer the empty-session creation so the post-auth (or post-trust) drain (`drain_startup_actions`) opens it
            // Otherwise minimal would authenticate but never create a session, stranding the user on the sign-in screen
            app.deferred_startup.new_session = true;
        }
    }
    // Already authenticated, trusted, and still on Welcome with nothing queued: prepare the session in the background
    // so the first keystroke lands in a live composer. Gated startups reach the same call from `drain_startup_actions`.
    if should_create_home_on_authenticated_startup(&app) {
        let effs = dispatch::maybe_create_home_session(&mut app);
        if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
            return Ok(finish_run(&mut app));
        }
        presenter.request_presentation(&mut app, terminal, false);
    }

    // Startup intents are now fully classified; only an untouched welcome can nudge.
    if let Some(effect) = app.begin_foreign_resume_detection()
        && process_effects(vec![effect], &mut tasks, &mut app, &progress_tx)
    {
        return Ok(finish_run(&mut app));
    }

    // Schedule the first animation tick so live updates start immediately (without waiting for user input)
    schedule_tick(&mut animation_tick_at, &app, tick_interval);

    let mut resize_debounce_at: Option<Instant> = None;

    // Cadences resolved once above (env > auto > 16ms). AppView/Default stays hermetic.
    app.scroll_state.set_redraw_cadence(scroll_cadence);
    // ACP batch bound: large enough to keep the hundreds-buffered streaming case batched (draws stay cadence-throttled regardless)
    // It is also small enough that loop-top work (suspends, deadline re-derivation) never waits on an unbounded drain during a token firehose
    const ACP_DRAIN_BATCH_MAX: usize = 32;

    let mut reconnect_reinit: Option<ReconnectReinit> = None;
    let mut reconnect_abort_handle: Option<tokio::task::AbortHandle> = None;
    // Highest `Connected` generation already handled
    // Starts at 0 (the initial pre-reconnect watch value) so startup never triggers a reload
    // Any greater generation is a reconnect, even when the intermediate `Reconnecting` state was coalesced away by the watch channel
    let mut last_leader_generation: u64 = 0;

    // Persistent CSI fragment filter: carries parsing state across drain_and_process calls so a mouse report split across batches is still caught
    // A focus report is only swallowed when its `\e` and `[I`/`[O` land in the same batch
    let mut csi_filter = super::csi_filter::CsiFragmentFilter::new();

    // Persistent X10 reassembly filter: recombines mouse reports whose column byte a UTF-8-converting relay expanded (ConPTY/WSL)
    // Crossterm mis-parses those into a magic-shape mouse event plus a stray typed character
    let mut x10_filter = super::x10_filter::X10ReassemblyFilter::new();

    // Swallows the fire-and-forget XTVERSION reply whenever it arrives; armed only when the startup query is still unanswered
    let mut xt_filter = super::xt_filter::XtversionFilter::new();

    // Background update check: resolves when the spawned update task determines whether a newer version is available
    let mut bg_update_rx = bg_update_rx;

    debug_assert_eq!(term_state.initial_theme, theme_cache::current_kind());
    let mut appearance_watcher =
        SystemAppearanceWatcher::start_if_auto(theme_cache::is_auto_mode());

    // Registered so the signal handler can request a graceful quit; see signal_handler.
    let quit_notify = std::sync::Arc::new(tokio::sync::Notify::new());
    crate::app::signal_handler::set_quit_notify(quit_notify.clone());

    let mut stall_rollup =
        super::event_loop_stall::StallRollup::new(super::event_loop_stall::STALL_REPORT_WINDOW);
    let mut previous_direct_owners = std::collections::BTreeMap::<String, bool>::new();
    let loop_entry = std::time::Instant::now();
    let native_store_read = fuigo_extra_ca::native_store_timed_out();
    tokio::pin!(native_store_read);
    let mut native_store_read_finished = false;

    loop {
        if connection.direct_machine_peers || connection.machine_owners.is_some() {
            let current: std::collections::BTreeMap<_, _> = app
                .agents
                .values()
                .filter_map(|agent| agent.session.machine_owner_report())
                .collect();
            if let Some(owners) = &connection.machine_owners {
                owners.send_if_modified(|previous| {
                    if *previous == current {
                        return false;
                    }
                    *previous = current;
                    true
                });
            } else {
                for (session, &auto_answer) in &current {
                    if previous_direct_owners.get(session) != Some(&auto_answer) {
                        fuigo_shell::leader::report_direct_machine_owner(
                            session,
                            Some(auto_answer),
                        );
                    }
                }
                for session in previous_direct_owners.keys() {
                    if !current.contains_key(session) {
                        fuigo_shell::leader::report_direct_machine_owner(session, None);
                    }
                }
                previous_direct_owners = current;
            }
        }
        timer_streak.note(std::mem::take(&mut timer_won));
        let timers_enabled = timer_streak.timers_enabled();
        let input_empty_now = input_rx.is_empty();
        let scroll_ok = scroll_gate.scroll_ok(input_empty_now);
        let acp_escalated = stale_fence.escalated(std::time::Instant::now(), acp_rx.len());

        if reconnect_reinit.is_none() {
            let views = app.summary_views();
            if views != summary_views
                && let Ok(params) =
                    serde_json::value::to_raw_value(&serde_json::json!({ "sessions": views }))
            {
                let request = acp::ExtNotification::new(
                    fuigo_shell::session::user_echo::SUMMARY_VIEWS,
                    params.into(),
                );
                let (response_tx, _) = tokio::sync::oneshot::channel();
                let args = fuigo_acp_lib::AcpArgs {
                    request,
                    response_tx,
                };
                let _ = app.acp_tx.send(args.into());
                summary_views = views;
            }
        }
        let mut workspace_effects = app.dashboard_effects();
        workspace_effects.extend(super::workspace_sync::drain(&mut app));
        if process_effects(workspace_effects, &mut tasks, &mut app, &progress_tx) {
            break;
        }

        if let Err(e) = run_pending_suspends(
            &mut app,
            terminal,
            &input_paused,
            &reader_parked,
            &mut input_rx,
            &mut presenter,
            &mut suspend_retry_after,
            &mut suspend_wait_reports,
        ) {
            app.finish_startup(fuigo_telemetry::startup::StartupOutcome::Error);
            flush_pending_stall(&mut stall_rollup);
            // P142: the error exits keep unshown leader notices too (printed after the restore).
            super::keep_unshown_leader_notices(std::mem::take(&mut app.leader_notices));
            return Err(e);
        }

        // In-process switch between `/minimal` and `/fullscreen`, queued by dispatch
        if run_pending_mode_switch(
            &mut app,
            terminal,
            config_watcher.current().minimal_live_rows,
            &input_paused,
            &reader_parked,
            &mut input_rx,
            &mut presenter,
            &mut tasks,
            &progress_tx,
            &mut status_line_refresh_interval,
            &mut status_line_refresh_at,
        ) {
            break;
        }

        // Lazy voice pipeline: only after `/voice` or Ctrl+Space while gates allow
        // Consume the queued cold-start, carrying its hold-ownership and bound target forward into the live recording it spawns
        if let VoiceState::ColdStart { hold, target, .. } = app.voice_state {
            if app.voice_cmd_tx.is_none()
                && app.voice_can_start_pipeline()
                && let Some(voice_auth) = app.voice_auth.clone()
            {
                let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(32);
                let (event_tx, event_rx) = tokio::sync::mpsc::channel(128);
                let voice_config = app.voice_config.clone();
                tokio::spawn(fuigo_voice::run_voice_pipeline(
                    voice_config,
                    voice_auth,
                    cmd_rx,
                    event_tx,
                ));
                app.voice_cmd_tx = Some(cmd_tx);
                voice_rx = Some(event_rx);
                tracing::info!("voice pipeline started (/voice or Ctrl+Space)");
                // The spawn is async, so begin capture now the pipeline is live
                // But only if the user is still somewhere that can receive dictation (an agent prompt or the dashboard dispatch input)
                // This runs at loop-top before any new input, so that normally can't have changed since the keypress
                // The else-arm is defensive cleanup so voice mode can't stay on without capture ever starting
                if matches!(
                    app.active_view,
                    ActiveView::Agent(_) | ActiveView::AgentDashboard
                ) {
                    app.voice_begin_recording(target, hold);
                } else {
                    app.voice_state = VoiceState::Idle;
                    app.voice_ui_active = false;
                }
            } else if app.voice_cmd_tx.is_none() {
                app.voice_state = VoiceState::Idle;
                app.voice_ui_active = false;
                app.show_toast("Voice could not start. Restart Fuigo.");
            } else {
                // Defensive: a queued start with the pipeline already up (which shouldn't occur); drop it so we don't re-enter every tick
                app.voice_state = VoiceState::Idle;
            }
            // The lazy spawn runs at loop-top, after the key/slash arm already drew (with capture still off)
            // Render now so the recording banner appears immediately instead of waiting for the next input or network event to wake the select! loop
            presenter.request_presentation(&mut app, terminal, false);
        }

        // Stop voice if the user has left the recording session (see method).
        app.enforce_voice_session_bound();
        crate::voice::speak::advance(&mut app);

        // Keep the /gboom keyboard layer in sync with whether the game is open
        // WASD then emit releases while it runs and the layer is popped on every close path (Esc, game-over dismiss, session switch)
        let want_gboom_keyboard = app.gboom_active();
        if want_gboom_keyboard {
            if !gboom_keyboard_pushed {
                super::push_gboom_keyboard_flags(&app.escape_writer);
                gboom_keyboard_pushed = true;
            }
            // Only the active game receives release events
            // Any other open game must drop its latched holds, or it resumes walking with no key down when reopened after a tab/view switch
            app.gboom_release_backgrounded_games();
        } else if gboom_keyboard_pushed {
            super::pop_gboom_keyboard_flags(&app.escape_writer);
            gboom_keyboard_pushed = false;
            // No game is the active input target now (switched to a non-game view); clear every game's holds for the same reason
            app.gboom_release_all_games();
        }

        // A newly opened dashboard polls immediately. Closing disarms the timer.
        if app.dashboard_poll_enabled() {
            roster_poll_at.get_or_insert_with(Instant::now);
        } else {
            roster_poll_at = None;
        }

        // (Re-)arm the subscription watch when a dormant watch becomes wanted and after each fired tick
        if subscription_watch_at.is_none()
            && app.subscription_watch_wanted()
            && let Some(iv) = app.subscription_watch_interval()
        {
            subscription_watch_at = Some(Instant::now() + iv);
        }

        // Future that sleeps until the next animation tick, or waits forever if none.
        let hold_pass = std::mem::take(&mut acp_first_pass);
        let animation_tick = async {
            if hold_pass {
                std::future::pending::<()>().await;
            }
            match animation_tick_at {
                Some(at) => sleep_until(at).await,
                None => std::future::pending().await,
            }
        };

        // Dedicated scroll clock, derived fresh each iteration: a pure function of scroll state, so no arm can forget to reschedule it
        // Armed only while a wheel/trackpad stream is active, at the state machine's own deadline
        // (16ms cadence flushes while lines are pending, the 80ms stream-gap finalize otherwise.)
        // Scroll pacing must never ride the slower animation fps, which turned residual flushes into visible jumps
        let scroll_tick_at = {
            let now = Instant::now();
            app.scroll_state
                .scroll_clock_deadline(now.into_std())
                .map(|delay| now + delay)
        };

        // Future that sleeps until the scroll deadline, or waits forever.
        let scroll_tick = async {
            match scroll_tick_at {
                Some(at) => sleep_until(at).await,
                None => std::future::pending().await,
            }
        };

        // Future that sleeps until the resize debounce fires, or waits forever.
        let resize_debounce = async {
            match resize_debounce_at {
                Some(at) => sleep_until(at).await,
                None => std::future::pending().await,
            }
        };

        // Future that sleeps until a throttled draw fires, or waits forever.
        let deferred_draw_at = presenter.draw_scheduled_at;
        let deferred_draw = async move {
            match deferred_draw_at {
                Some(at) => sleep_until(at).await,
                None => std::future::pending().await,
            }
        };

        // Wake a deferred suspend retry without requiring unrelated input.
        let suspend_retry_at = if app.pending_editor.is_some() || app.pending_pager_path.is_some() {
            suspend_retry_after
        } else {
            None
        };
        let suspend_retry = async move {
            match suspend_retry_at {
                Some(at) => sleep_until(at).await,
                None => std::future::pending().await,
            }
        };

        let billing_poll = async {
            match billing_poll_at {
                Some(at) => sleep_until(at).await,
                None => std::future::pending().await,
            }
        };

        let status_line_refresh = async {
            match status_line_refresh_at {
                Some(at) => sleep_until(at).await,
                None => std::future::pending().await,
            }
        };

        let gate_poll = async {
            match gate_poll_at {
                Some(at) => sleep_until(at).await,
                None => std::future::pending().await,
            }
        };

        let subscription_watch = async {
            match subscription_watch_at {
                Some(at) => sleep_until(at).await,
                None => std::future::pending().await,
            }
        };

        let roster_poll = async {
            match roster_poll_at {
                Some(at) => sleep_until(at).await,
                None => std::future::pending().await,
            }
        };

        let recap_poll = async {
            match recap_poll_at {
                Some(at) => sleep_until(at).await,
                None => std::future::pending().await,
            }
        };

        let stall_flush_at = stall_rollup.deadline().map(tokio::time::Instant::from_std);
        let stall_flush = async {
            match stall_flush_at {
                Some(at) => sleep_until(at).await,
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            biased;

            // Leader disconnect: the bridge fires cancel when the IPC channel closes
            // Without this arm the loop would hang because AppView holds the client-side tx, keeping acp_rx open
            _ = connection_cancel.cancelled() => {
                break;
            }

            // Graceful-quit request from the signal handler
            // Kept high in the biased order so a SIGTERM quit isn't starved by an ACP firehose
            _ = quit_notify.notified() => {
                let effs = dispatch::dispatch(Action::Quit, &mut app);
                let _ = process_effects(effs, &mut tasks, &mut app, &progress_tx);
                break;
            }

            timed_out = &mut native_store_read, if !native_store_read_finished => {
                native_store_read_finished = true;
                if timed_out && app.note_native_store_timeout() {
                    presenter.request(false);
                }
            }

            writer_event = writer_event_rx.recv() => {
                let Some(writer_event) = writer_event else {
                    app.finish_startup(fuigo_telemetry::startup::StartupOutcome::Error);
                    flush_pending_stall(&mut stall_rollup);
                    // P142: the error exits keep unshown leader notices too (printed after the restore).
                    super::keep_unshown_leader_notices(std::mem::take(&mut app.leader_notices));
                    return Err(anyhow::anyhow!("terminal writer stopped"));
                };
                let (sequence, flushed_at) = match writer_event_sequence(writer_event)
                    .context("terminal output failed")
                {
                    Ok(sequence) => sequence,
                    Err(e) => {
                        app.finish_startup(fuigo_telemetry::startup::StartupOutcome::Error);
                        flush_pending_stall(&mut stall_rollup);
                        // P142: the error exits keep unshown leader notices too (printed after the restore).
                        super::keep_unshown_leader_notices(std::mem::take(&mut app.leader_notices));
                        return Err(e);
                    }
                };
                app.welcome_frame_written(sequence, flushed_at);
                presenter.acknowledge(sequence);
            }

            // P196: the contested arms live in `priority_wake`: render/recovery timers first, then ACP.
            // Its internal biased order is the former arm order, so this stays a single arm at the same position.
            wake = priority_wake_with(
                scroll_tick,
                deferred_draw,
                animation_tick,
                resize_debounce,
                status_line_refresh,
                WakeGates { input_empty: input_empty_now, scroll_ok, timers: timers_enabled, acp_escalated },
                acp_rx.recv(),
            ) => {
                timer_won = !matches!(wake, PriorityWake::Acp(_));
                match wake {
                    // P196: these self-limiting timers sit above ACP. During heavy streaming `acp_rx` is ready on
                    // nearly every `biased` pass and starved everything below it, including lost-cancel and
                    // lost-response recovery (animation_tick). They never read `acp_rx`.
                    // Gated: an overdue gap tick must not end the scroll stream while a wheel event waits
                    // Scroll clock: flush residual wheel/trackpad lines and detect the 80ms stream gap
                    // Runs on the 16ms redraw cadence, not the slower animation fps
                    // The next deadline is re-derived at loop top from the post-tick scroll state
                    PriorityWake::ScrollTick => {
                        scroll_gate.note_scroll_advanced();
                        if app.tick_scroll() {
                            presenter.request(false);
                        }
                        // Scroll dispatch can start work that animates (e.g. viewport state), so keep the animation arm in sync too.
                        schedule_tick(&mut animation_tick_at, &app, tick_interval);
                    }
                    // Deferred draw: fires when an ACP-triggered draw was throttled.
                    PriorityWake::DeferredDraw => {
                        presenter.draw_scheduled_at = None;
                        presenter.request(false);
                    }
                    PriorityWake::AnimationTick => {
                        animation_tick_at = None;
                        // A due cancel-resend or turn-end reconcile waits until the ACP messages that were
                        // already buffered when it became due have been processed (`StaleStateFence`: progress, not attempts).
                        let buffered = acp_rx.len();
                        let stale_due = stale_state_due(&app);
                        let due_keys = if stale_due { dispatch::stale_request_keys(&app) } else { Vec::new() };
                        if stale_fence.hold_requests(std::time::Instant::now(), &due_keys, buffered) {
                            animation_tick_at = Some(Instant::now());
                            acp_first_pass = true;
                        } else {
                            // Lost-cancel recovery: re-send cancels for panes still cancelling past the grace (`dispatch::reconcile_overdue_cancels`)
                            // `needs_animation()` keeps ticks alive while either recovery is armed, so these checks cannot be starved
                            if let Some(resends) = dispatch::reconcile_overdue_cancels(&mut app)
                                && process_effects(resends, &mut tasks, &mut app, &progress_tx)
                            {
                                break;
                            }
                            // Lost-response recovery (see `dispatch::reconcile_overdue_turn_ends`)
                            // Finish any turn whose `prompt_complete` broadcast outlived the grace window without its `session/prompt` RPC response arriving
                            let reconciled = dispatch::reconcile_overdue_turn_ends(&mut app);
                            // The reconcile queues image notices without dispatching an action
                            let notice_shown = app.flush_image_notices_if_root();
                            if let Some(effs) = reconciled {
                                if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
                                    break;
                                }
                                presenter.rewrite_on_next_draw();
                                presenter.request(false);
                            } else {
                                // Wheel stream under continuous input: one processed batch lets the scroll clock advance.
                                let input_pending = !input_empty_now && scroll_gate.batches == 0;
                                if !input_pending {
                                    scroll_gate.note_scroll_advanced();
                                }
                                if app.tick_with_input(input_pending) || notice_shown {
                                    presenter.request(false);
                                }
                            }
                            // Keep ticking as long as there are running animations or pending actions waiting to expire
                            schedule_tick(&mut animation_tick_at, &app, tick_interval);
                        }
                    }
                    // Gated: an overdue deadline must not paint an intermediate size while a resize event waits
                    PriorityWake::ResizeDebounce => {
                        resize_debounce_at = None;
                        presenter.request_after_resize();
                        schedule_tick(&mut animation_tick_at, &app, tick_interval);
                    }
                    PriorityWake::StatusLineRefresh => {
                        status_line_refresh_at = None;
                        // Lands in `pending_effects`, drained below like every arm's
                        app.note_status_line_refresh_due();
                        // A run is owed; `status_line_tick_demand` owns the routing
                        schedule_tick(&mut animation_tick_at, &app, tick_interval);
                        if app.status_line.take_changed() {
                            presenter.request(false);
                        }
                        // Re-armed at fire time, so the cadence is independent of how long a run takes
                        // The owed-run rule above is what keeps a slow script from stacking runs behind the timer
                        if let Some(interval) = status_line_refresh_interval {
                            status_line_refresh_at = Some(Instant::now() + interval);
                        }
                    }
                    // Biased order: cancellation/quit, writer acks/failures, render/recovery timers (above), ACP, task/progress results, updates, input, and slow polls
                    // All of them precede the deliberately-last voice STT arm (see its note below)
                    // Gated on empty terminal input
                    // A token firehose keeps this arm ready at every biased poll
                    // Without the gate, buffered wheel/key events sat in input_rx until the stream went quiet
                    // Safe: whenever the gate disables this arm, the input arm below is immediately ready
                    // It drains its whole backlog per iteration, so ACP resumes on the next loop (no reverse starve)
                    // Gating, not reordering: moving input above ACP would flip the starvation direction (streaming redraws starving behind held keys)
                    // Cancel/quit must stay above the firehose regardless
                    PriorityWake::Acp(msg) => {
                        let Some(msg) = msg else { break };
                        stale_fence.note_processed();
                        let mut state_changed = handle_acp(msg, &mut app, &mut presenter);
                        if !app.pending_effects.is_empty() {
                            let effs = std::mem::take(&mut app.pending_effects);
                            if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
                                break;
                            }
                        }

                        // Drain immediately-ready ACP messages before drawing.
                        // During streaming, dozens of messages queue per frame
                        // Batching avoids per-message draws that starve terminal input
                        // Bounded, and cut short the moment input arrives, so wheel/key events wait at most one batch, never a whole token flood
                        // Starts at 1: the recv() above consumed this batch's first message.
                        let mut drained = 1;
                        while drained < ACP_DRAIN_BATCH_MAX
                            && (input_rx.is_empty() || stale_fence.escalated(std::time::Instant::now(), acp_rx.len()))
                        {
                            let Ok(msg) = acp_rx.try_recv() else { break };
                            drained += 1;
                            stale_fence.note_processed();
                            state_changed |= handle_acp(msg, &mut app, &mut presenter);
                            if !app.pending_effects.is_empty() {
                                let effs = std::mem::take(&mut app.pending_effects);
                                if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
                                    return Ok(finish_loop_run(&mut tasks, &mut app, &mut stall_rollup).await);
                                }
                            }
                        }
                        super::workspace_sync::request(&mut app);

                        // A snapshot inside the refresh floor changes nothing but still owes a run, and the arm below arms the tick only on a state change
                        if app.status_line.force_pending() {
                            schedule_tick(&mut animation_tick_at, &app, tick_interval);
                        }

                        if state_changed {
                            schedule_tick(&mut animation_tick_at, &app, tick_interval);
                            resize_debounce_at = None;
                            // Cap paint rate so terminal input isn't starved during heavy ACP streaming
                            let now = Instant::now();
                            if presenter.request_throttled(now, min_draw_interval) {
                                app.update_notifications();
                            }
                        }
                    }
                }
            }

            Some(join_result) = tasks.join_next() => {
                match join_result {
                    Ok(result) => {
                        if matches!(result, TaskResult::PromptResponse { .. }) {
                            presenter.rewrite_on_next_draw();
                        }
                        if leader_status_rx.is_some() {
                            match &result {
                                TaskResult::SessionLoadFailed { agent_id, session_id, attempt, .. }
                                    if app.agents.get(agent_id).is_some_and(|agent| !agent.load_result_is_stale(*attempt)) =>
                                {
                                    crate::acp::leader_bridge::abandon_load(&app.acp_tx, session_id);
                                }
                                TaskResult::FolderTrustLoaded { agent_id, session_id, generation, result: Err(_) }
                                    if app.agents.get(agent_id).and_then(|agent| agent.session_reload.as_ref())
                                        .is_some_and(|reload| reload.generation == *generation) =>
                                {
                                    crate::acp::leader_bridge::abandon_load(&app.acp_tx, session_id);
                                }
                                _ => {}
                            }
                        }
                        let loaded_agent = completed_load_agent(&result);
                        let mut effs = dispatch::dispatch(Action::TaskComplete(result), &mut app);
                        if let Some(id) = loaded_agent {
                            acp_handler::flush_buffered_load_updates(&mut app, id);
                            effs.append(&mut app.pending_effects);
                        }
                        if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
                            break;
                        }
                        after_task_complete_dispatch(
                            &app,
                            &mut animation_tick_at,
                            tick_interval,
                            &mut resize_debounce_at,
                            &mut billing_poll_at,
                            BILLING_POLL_INTERVAL,
                            &mut gate_poll_at,
                            GATE_POLL_INTERVAL,
                            &mut presenter,
                        );
                    }
                    Err(join_err) => {
                        // Task was aborted (e.g., auth cancel) or panicked.
                        if join_err.is_cancelled() {
                            tracing::debug!("Spawned task was cancelled (aborted)");
                        } else {
                            tracing::error!("Spawned task panicked: {join_err}");
                        }
                    }
                }
            }

            _ = effects::flux_signin::SAVE_NOTICE.notified() => {
                effects::flux_signin::show_unreported_saves(&mut app, false);
                presenter.request(false);
            }

            Some(msg) = progress_rx.recv() => {
                let result = TaskResult::SessionRestoreProgress {
                    agent_id: msg.agent_id,
                    message: msg.message,
                };
                let effs = dispatch::dispatch(Action::TaskComplete(result), &mut app);
                if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
                    break;
                }
                presenter.request(false);
            }

            // Background update check completed.
            result = async {
                match bg_update_rx.as_mut() {
                    Some(rx) => rx.await.ok().flatten(),
                    None => std::future::pending().await,
                }
            } => {
                // Consume the receiver so this arm becomes inert.
                bg_update_rx = None;
                if let Some(update) = result {
                    tracing::info!(
                        latest_version = %update.latest_version,
                        "Background update check: newer version available"
                    );
                    let latest = update.latest_version;
                    // A manager-owned install is only told the command: ctrl+u must not restart for it.
                    // The full TUI shows this on the welcome screen, which minimal has none of: commit a
                    // one-line notice into native scrollback instead (`app`, not `term_state`: the mode can
                    // switch at runtime).
                    let minimal = app.screen_mode.is_minimal();
                    if let Some(command) = update.manual_command {
                        if minimal {
                            dispatch::commit_minimal_manual_update_notice(&mut app, &latest, &command);
                        }
                        app.manual_update = Some((latest.clone(), command));
                    } else {
                        app.pending_update_version = Some(latest.clone());
                        if minimal {
                            dispatch::commit_minimal_update_notice(&mut app, &latest);
                        }
                    }
                    presenter.request(false);
                }
            }

            maybe_ev = input_rx.recv() => {
                // `None` means the dedicated terminal reader thread has ended.
                let Some(ev) = maybe_ev else { break };
                scroll_gate.note_input_batch();
                // P152: a reconnect that already started holds this input's sends (the status arm may still be queued).
                if let Some(rx) = leader_status_rx.as_ref() {
                    let status = rx.borrow().clone();
                    super::leader_outage::hold_sends_if_reconnecting(&mut app, &status, last_leader_generation);
                }
                let handled_at = std::time::Instant::now();
                let waited =
                    super::event_loop_stall::input_wait(ev.arrived_at, handled_at, loop_entry);
                let stall_activity = super::event_loop_stall::StallActivity::read();
                let result = drain_and_process(
                    ev, &mut input_rx, &mut app, &mut tasks, &progress_tx,
                    &mut csi_filter, &mut x10_filter, &mut xt_filter, live_input_started_at,
                    &mut writer_event_rx, &mut presenter,
                ).await;
                let result = match result {
                    Ok(result) => result,
                    Err(e) => {
                        app.finish_startup(fuigo_telemetry::startup::StartupOutcome::Error);
                        flush_pending_stall(&mut stall_rollup);
                        super::keep_unshown_leader_notices(std::mem::take(&mut app.leader_notices));
                        return Err(e);
                    }
                };
                if let Some(window) =
                    stall_rollup.observe(waited, stall_activity, result.handled, handled_at)
                {
                    emit_event_loop_stall(window);
                }
                if result.should_quit {
                    break;
                }
                if !app.pending_effects.is_empty() {
                    let effs = std::mem::take(&mut app.pending_effects);
                    if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
                        break;
                    }
                }
                // Opportunistic clipboard-image poll (throttled, changeCount-first)
                // This iteration already ran for input / FocusGained / resize, so ride it
                // Never scheduled by a timer: an idle app polls zero times
                // Run before schedule_tick so a freshly shown tip's TTL arms the animation ticks that later clear it
                let tip_shown = app.poll_clipboard_focus_tip();
                schedule_tick(&mut animation_tick_at, &app, tick_interval);
                if result.needs_draw || tip_shown {
                    if result.force_repaint {
                        // Refocus heal wins over the resize debounce
                        // A coalesced same-size resize wouldn't autoresize-clear, so clear and fully repaint now
                        resize_debounce_at = None;
                        presenter.request(true);
                    } else if result.resize_only && !tip_shown {
                        // Debounce: schedule a single draw after the size stabilizes.
                        // Each new resize resets the timer, so layout is rebuilt only once
                        resize_debounce_at = Some(Instant::now() + RESIZE_DEBOUNCE);
                        // One immediate draw repaints the (now hidden) preview
                        // cells — the erase on iTerm2, which smears committed
                        // pixels during a drag (see resize_hides_prompt_preview).
                        // Ownership then clears, so later drag events fall back
                        // to pure debounce.
                        if crate::terminal::overlay::has_committed_owner()
                            && crate::terminal::image::prompt_preview_graphics_protocol()
                                == crate::terminal::image::GraphicsProtocol::ITerm2
                        {
                            presenter.request(false);
                        }
                    } else {
                        // Non-resize change (or a shown tip): draw immediately (picks up any pending resize too)
                        resize_debounce_at = None;
                        presenter.request(false);
                    }
                }

                // Sync appearance watcher when auto-mode toggles.
                sync_appearance_watcher(&mut appearance_watcher);
            }

            _ = stall_flush => {}

            // Only opens the gate; the next loop-top attempt owns the blocking handoff so no select arm performs it inline
            _ = suspend_retry => {
                suspend_retry_after = None;
            }

            _ = billing_poll => {
                billing_poll_at = None;
                if let ActiveView::Agent(id) = app.active_view {
                    let effs = vec![Effect::FetchBilling {
                        agent_id: id,
                        silent: true,
                        nonce: Default::default(),
                    }];
                    if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
                        break;
                    }
                }
                if app.billing_poll_wanted {
                    billing_poll_at = Some(Instant::now() + BILLING_POLL_INTERVAL);
                }
            }

            _ = gate_poll => {
                gate_poll_at = None;
                let effs = vec![Effect::RefreshGate];
                if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
                    break;
                }
                if !app.has_access() {
                    gate_poll_at = Some(Instant::now() + GATE_POLL_INTERVAL);
                }
            }

            _ = subscription_watch => {
                subscription_watch_at = None;
                let effs = app.fire_subscription_check("watch");
                if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
                    break;
                }
            }

            _ = roster_poll => {
                roster_poll_at = None;
                let effects = app.dashboard_poll();
                if !effects.is_empty() {
                    if process_effects(effects, &mut tasks, &mut app, &progress_tx) {
                        break;
                    }
                    roster_poll_at = Some(Instant::now() + ROSTER_POLL_INTERVAL);
                }
            }

            // Pre-generate the away recap so it's already on screen when the user returns
            // Cheap no-op while focused / not-yet-eligible
            _ = recap_poll => {
                if should_pregenerate_away_recap(&app) {
                    let effs = dispatch::dispatch(Action::SendRecap { auto: true }, &mut app);
                    if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
                        break;
                    }
                }
                // Always re-arm: a cheap no-op fire while focused / not-yet-eligible.
                recap_poll_at = Some(Instant::now() + RECAP_POLL_INTERVAL);
            }

            // Hot-reload: config file changed (dev mode) or initial load.
            Ok(()) = config_watcher.changed() => {
                let mut config = config_watcher.current().clone();
                // Preserve fields persisted via `~/.fuigo/config.toml [ui]` rather than `~/.fuigo/pager.toml`
                // The watcher only knows about pager.toml, so a hot-reload would otherwise revert these to their hardcoded defaults
                // Compact carries the PRE-reload render value
                // The canonical re-derive below owns any correction, so its fast path cannot skip a needed prompt-widget fan-out
                // (`set_appearance` alone never syncs `PromptWidget.compact`.)
                config.prompt.compact = app.appearance.prompt.compact;
                config.show_timestamps = app.appearance.show_timestamps;
                config.show_timeline = app.appearance.show_timeline;
                tick_interval = config.animation.tick_interval();
                crate::appearance::set_tab_width(config.scrollback.display.tab_width);
                app.set_appearance(config);
                app.apply_effective_compact();

                // Reload the scroll settings from the pager caches (resynced when a setting changes via the settings registry)
                app.scroll_config = crate::input::mouse::ScrollConfig::from_settings();
                presenter.request(false);
            }

            // System appearance changed (auto-theme mode).
            Ok(()) = async {
                if let Some(ref mut w) = appearance_watcher {
                    w.changed().await
                } else {
                    std::future::pending::<Result<(), _>>().await
                }
            } => {
                if let Some(ref w) = appearance_watcher
                    && let Some(appearance) = w.current()
                {
                    let config = theme_cache::auto_theme_config();
                    let new_kind = system_appearance::to_theme_kind(
                        appearance,
                        config.dark_theme,
                        config.light_theme,
                    );
                    let current = Theme::current_kind();
                    let effective = Theme::apply_kind(new_kind);
                    if effective != current {
                        tracing::info!(
                            ?appearance,
                            new_theme = %effective.display_name(),
                            previous_theme = %current.display_name(),
                            "system appearance changed, switching theme"
                        );
                        presenter.request(false);
                    }
                }
            }

            // Leader connection status changes; drives the reconnect handling below
            Ok(()) = async {
                match leader_status_rx.as_mut() {
                    Some(rx) => rx.changed().await.map_err(|_| ()),
                    None => std::future::pending::<Result<(), ()>>().await,
                }
            } => {
                use crate::acp::leader_bridge::ConnectionStatus;

                let Some(rx) = leader_status_rx.as_mut() else {
                    // Guard: the async block above pends when None, but defensive code should never .unwrap() in production
                    continue;
                };
                let status = rx.borrow_and_update().clone();
                match status {
                    ConnectionStatus::Reconnecting { attempt } => {
                        // Unified-log marker: an IPC reconnect mints a new leader-side ClientId
                        // That orphans responses to this client's in-flight RPCs and drops outbound lines held across the swap
                        // It is the root trigger of the stuck-cancel bug
                        // Without this marker the reconnect is invisible in the unified log
                        // It only surfaced as ghost `session loaded` replays with no matching `session.load.start`
                        crate::unified_log::warn(
                            "leader.ipc.reconnecting",
                            None,
                            Some(serde_json::json!({ "attempt": attempt })),
                        );
                        super::leader_outage::on_leader_reconnecting(&mut app, attempt);
                        presenter.request(false);
                    }
                    ConnectionStatus::Connected { generation }
                        if generation > last_leader_generation =>
                    {
                        crate::unified_log::warn(
                            "leader.ipc.reconnected",
                            None,
                            Some(serde_json::json!({
                                "generation": generation,
                                "open_sessions": app
                                    .agents
                                    .values()
                                    .filter_map(|a| {
                                        a.session.session_id.as_ref().map(|s| s.0.to_string())
                                    })
                                    .collect::<Vec<_>>(),
                            })),
                        );
                        last_leader_generation = generation;
                        app.reconnect_pending = true;
                        // Connection-scoped: a re-elected shell reseeds its push gen from wall clock
                        // A surviving higher watermark would silently drop its fresh pushes
                        app.announcements_last_gen = 0;

                        // Cancel any in-flight re-init from a previous reconnect cycle and restore those agents' stashed transcripts
                        // Their load requests rode the now-dead connection
                        if let Some(handle) = reconnect_abort_handle.take() {
                            handle.abort();
                        }
                        if let Some(prev) = reconnect_reinit.take() {
                            restore_dashboard_peek_before_reload(
                                &mut app.dashboard,
                                &mut app.agents,
                            );
                            for prev_id in prev.agent_ids {
                                if let Some(agent) = app.agents.get_mut(&prev_id) {
                                    agent.finish_session_reload(prev.generation, false);
                                }
                            }
                        }

                        // Open a reload window on EVERY agent with a session (active tab first so the visible one restores fastest)
                        // A freshly (re-)elected leader has no sessions in memory
                        // Reloading only the active session would leave every other tab on a session id the new leader has never seen
                        // Their next prompt would then fail with "unknown session id"
                        // Replay is staged into fresh state per agent and each existing transcript stays recoverable until its load outcome is known
                        let fallback_cwd = app.cwd.clone();
                        let active_agent_id = match app.active_view {
                            ActiveView::Agent(id) => Some(id),
                            _ => None,
                        };
                        let mut agent_ids: Vec<super::agent::AgentId> =
                            app.agents.keys().copied().collect();
                        agent_ids.sort_by_key(|id| Some(*id) != active_agent_id);
                        let mut reload_agent_ids = Vec::new();
                        let mut load_plans = Vec::new();
                        restore_dashboard_peek_before_reload(
                            &mut app.dashboard,
                            &mut app.agents,
                        );
                        for id in agent_ids {
                            let Some(agent) = app.agents.get_mut(&id) else {
                                continue;
                            };
                            let Some(mut plan) = plan_reconnect_load(agent, &fallback_cwd) else {
                                continue;
                            };
                            if app.dream_notice.is_some() {
                                crate::client_identity::stamp_pager_dream(plan.meta.as_object_mut().expect("reconnect metadata"));
                            }
                            // Keep the per-session display flag in lockstep with the enforcement value (`autoMode`) we just re-seeded on this agent
                            // Yolo wins; it is computed inside `plan_reconnect_load`
                            agent.session.auto_mode =
                                plan.meta["autoMode"].as_bool().unwrap_or(false);
                            if let Some(latest) = app.mode_change_latest.get(&id) {
                                latest.store(0, std::sync::atomic::Ordering::SeqCst);
                            }
                            agent.begin_session_reload(generation);
                            // The reload adoption supersedes a pre-disconnect stash.
                            app.pending_running_adoptions.remove(&id);
                            reload_agent_ids.push(id);
                            load_plans.push((id, plan, app.mode_change_chain.remove(&id)));
                        }
                        let any_reload = !reload_agent_ids.is_empty();
                        // Per-agent `auto_mode` was just re-seeded from the reload meta; keep `/auto` feature-gate slash visibility in sync
                        app.sync_permission_mode_slash_gate();

                        let (done_tx, done_rx) = tokio::sync::mpsc::unbounded_channel();
                        reconnect_reinit = Some(ReconnectReinit {
                            rx: done_rx,
                            agent_ids: reload_agent_ids,
                            generation,
                        });

                        let acp_tx = app.acp_tx.clone();
                        let join_handle = tokio::spawn(async move {
                            // 30 s for initialize/authenticate plus a budget per session/load
                            // Each load replays history and may respawn MCP servers on the new leader
                            let deadline = Instant::now() + Duration::from_secs(
                                (30 + 30 * load_plans.len() as u64).min(300),
                            );
                            let ok = tokio::time::timeout_at(deadline, async {
                                let mut echo_meta = serde_json::Map::new();
                                echo_meta.insert(
                                    fuigo_shell::session::USER_MESSAGE_ECHO_CAPABILITY.to_owned(),
                                    serde_json::Value::Bool(true),
                                );
                                echo_meta.insert(
                                    super::folder_trust_reload::CAPABILITY.to_owned(),
                                    super::folder_trust_reload::capability_value(),
                                );
                                let init_req = acp::InitializeRequest::new(acp::ProtocolVersion::V1).client_capabilities(
                                    acp::ClientCapabilities::new()
                                        .fs(acp::FileSystemCapabilities::new())
                                        .terminal(false)
                                        .meta(Some(echo_meta)),
                                ).meta(serde_json::json!({
                                        "clientType": PAGER_CLIENT_TYPE,
                                        "clientVersion": PAGER_CLIENT_VERSION,
                                        (fuigo_shell::session::POST_TURN_DISPLAY_CAPABILITY): true,
                                        (fuigo_shell::session::user_echo::SUMMARY_VIEWS): true,
                                    }).as_object().cloned());
                                let init = match acp_send(init_req, &acp_tx).await {
                                    Ok(init) => init,
                                    Err(e) => {
                                        tracing::error!(error = %acp_error_text(&e), "reconnect: re-initialize failed");
                                        return None;
                                    }
                                };

                                let auth_req = acp::AuthenticateRequest::new(reconnect_auth_method(&init));
                                if let Err(e) = acp_send(auth_req, &acp_tx).await {
                                    tracing::warn!(error = %acp_error_text(&e), "reconnect: re-authenticate failed");
                                    if fuigo_shell::auth::is_launch_run() {
                                        return None;
                                    }
                                }

                                Some(())
                            })
                            .await;

                            let outcome = match ok {
                                Ok(Some(())) => ReinitOutcome {
                                    init_ok: true,
                                    loads: reload_reconnected_tabs(load_plans, acp_tx, deadline, &done_tx).await,
                                },
                                Ok(None) => ReinitOutcome {
                                    init_ok: false,
                                    loads: Vec::new(),
                                },
                                Err(_) => {
                                    tracing::error!("reconnect re-initialization timed out");
                                    ReinitOutcome {
                                        init_ok: false,
                                        loads: Vec::new(),
                                    }
                                }
                            };
                            let _ = done_tx.send(ReconnectProgress::Finished(outcome));
                        });
                        reconnect_abort_handle = Some(join_handle.abort_handle());

                        app.show_toast(if any_reload {
                            "Reconnected. Reloading session..."
                        } else {
                            "Reconnected. Re-initializing..."
                        });
                        presenter.request(false);
                    }
                    ConnectionStatus::Failed { ref error } => {
                        app.show_toast(&format!("Connection failed: {error}"));
                        presenter.request(false);
                    }
                    _ => {}
                }
            }

            // Reconnect re-initialization completed (or failed).
            result = async {
                match reconnect_reinit.as_mut() {
                    Some(pending) => pending.rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match result {
                    Some(ReconnectProgress::Loaded(load)) => {
                        let generation = reconnect_reinit.as_ref().unwrap().generation;
                        finish_reconnect_tab(&mut app, generation, load);
                    }
                    finished => {
                        let Some(pending) = reconnect_reinit.take() else {
                            continue;
                        };
                        reconnect_abort_handle = None;
                        let outcome = if let Some(ReconnectProgress::Finished(outcome)) = finished {
                            outcome
                        } else {
                            tracing::error!("reconnect re-init task failed (sender dropped)");
                            ReinitOutcome { init_ok: false, loads: Vec::new() }
                        };
                        summary_views.clear();
                        let effects = finish_reconnect(&mut app, pending.generation, &pending.agent_ids, outcome);
                        if process_effects(effects, &mut tasks, &mut app, &progress_tx) {
                            return Ok(finish_loop_run(&mut tasks, &mut app, &mut stall_rollup).await);
                        }
                    }
                }
                presenter.request(false);
            }

            // Lowest-priority always-ready arm, enabled only on the pass after `TimerStreak::MAX` timer
            // wins. Everything above it (ACP, tasks, input) had its chance; if none was ready the loop restarts with the timers back on.
            _ = std::future::ready(()), if !timers_enabled => {}

            event = app.speaker.next_event() => {
                crate::voice::speak::handle_event(&mut app, event);
                presenter.request(false);
            }

            // Remote control: a pending future with no waker while Remote is absent (remote off costs nothing here).
            wake = crate::phone::remote::next(&mut app.phone) => {
                crate::phone::remote::on_wake(&mut app, wake);
                presenter.request(false);
            }

            // Voice STT: DELIBERATELY THE LAST (lowest-priority) arm
            // In a biased select, an arm that is ready on most iterations masks every arm below it
            // A hot mic (toggle capture stays open across pauses) streams interim transcripts at ~5-20 Hz
            // A burst can backlog the 128-slot channel, so `voice_rx` is effectively always-ready
            // Kept last, it can never starve cancellation, ACP, task/progress completions, keyboard input, or the render/animation/poll timers
            // Voice is only serviced when nothing else is pending
            // Draw throttle uses min_draw_interval
            ev = async {
                match voice_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match ev {
                    Some(ev) => {
                        let needs_draw = crate::voice::handle_voice_event(&mut app, ev);
                        if needs_draw {
                            schedule_tick(&mut animation_tick_at, &app, tick_interval);
                            let now = Instant::now();
                            if presenter.request_throttled(now, min_draw_interval) {
                                app.update_notifications();
                            }
                        }
                        if !app.pending_effects.is_empty() {
                            let effs = std::mem::take(&mut app.pending_effects);
                            if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
                                break;
                            }
                        }
                    }
                    // Closed channel: revert to pending() (avoid hot-loop on None).
                    None => {
                        voice_rx = None;
                        let was_listening = app.voice_listening();
                        app.voice_cmd_tx = None;
                        // Pipeline is gone: nothing can deliver any pending
                        // transcript, so drop every session, not just the live one.
                        app.voice_cancel_all_dictation();
                        if was_listening {
                            app.show_toast("Voice stopped unexpectedly. Try again.");
                        }
                        presenter.request(false);
                    }
                }
            }
        }

        // Flush after observing, not as a select arm, so it can neither starve nor split a boundary stall.
        if let Some(window) = stall_rollup.take_if_elapsed(std::time::Instant::now()) {
            emit_event_loop_stall(window);
        }

        // Whatever the arm above queued, run it before painting
        // An arm may still drain inline when it needs the effects applied sooner
        if !app.pending_effects.is_empty() {
            let effs = std::mem::take(&mut app.pending_effects);
            if process_effects(effs, &mut tasks, &mut app, &progress_tx) {
                break;
            }
        }

        presenter.present_if_dirty(&mut app, terminal);
        // Re-check after the paint: the dashboard's tick demand reads what the frame just painted, so a spinner
        // that first appeared in this frame arms its next tick here rather than waiting for another event
        schedule_tick(&mut animation_tick_at, &app, tick_interval);
    }

    app.notification_service.shutdown();

    Ok(finish_loop_run(&mut tasks, &mut app, &mut stall_rollup).await)
}

/// `[ui]` as it was on disk at startup, or the default if it could not be read.
/// Read once for the process: the status line capability is advertised from this at connect and the row is rendered from it later.
/// A second read could answer the two differently.
pub(crate) fn load_initial_ui_config() -> fuigo_shell::agent::config::UiConfig {
    use fuigo_shell::agent::config::UiConfig;
    static INITIAL_UI: std::sync::OnceLock<UiConfig> = std::sync::OnceLock::new();

    INITIAL_UI
        .get_or_init(|| {
            let Ok(root) = fuigo_shell::config::load_effective_config() else {
                return UiConfig::default();
            };
            let Some(ui_value) = root.get("ui").cloned() else {
                return UiConfig::default();
            };
            ui_value.try_into::<UiConfig>().unwrap_or_default()
        })
        .clone()
}

/// Config `Option<bool>` mirrors seeded once at startup.
/// `None` means no TOML override; the modal falls back to the per-setting default.
#[derive(Default)]
struct InitialConfigSessionBools {
    show_tips: Option<bool>,
    auto_update: Option<bool>,
    ask_user_question_timeout_enabled: Option<bool>,
}

fn load_initial_config_session_bools() -> InitialConfigSessionBools {
    let Ok(root) = fuigo_shell::config::load_effective_config() else {
        return InitialConfigSessionBools::default();
    };
    let cli_bool = |key: &str| -> Option<bool> { root.get("cli")?.get(key)?.as_bool() };
    InitialConfigSessionBools {
        show_tips: cli_bool("show_tips"),
        auto_update: cli_bool("auto_update"),
        ask_user_question_timeout_enabled: root
            .get("toolset")
            .and_then(|t| t.get("ask_user_question"))
            .and_then(|a| a.get("timeout_enabled"))
            .and_then(|v| v.as_bool()),
    }
}

/// Sync shell `sessionRecap` into the execution gate and every place that offers `/recap`.
/// A dashboard created later is seeded in `dispatch_open_dashboard`.
fn apply_session_recap_available(app: &mut AppView, available: bool) {
    app.session_recap_available = available;
    for agent in app.agents.values_mut() {
        agent.set_session_recap_available(available);
    }
    app.welcome_prompt.set_recap_visible(available);
    if let Some(dashboard) = app.dashboard.as_mut() {
        dashboard.set_recap_visible(available);
    }
}

/// `[marketplace].plugin_cta_marketplace` from an effective config.
/// The marketplace source name the plugin CTA draws candidates from instead of Ferrox Labs Official.
/// Empty/whitespace-only values count as unset.
fn plugin_cta_marketplace_from(config: &toml::Value) -> Option<String> {
    let name = config
        .get("marketplace")?
        .get("plugin_cta_marketplace")?
        .as_str()?
        .trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// Whether to pre-generate the automatic "return-from-away" recap right now.
///
/// True only when the terminal has been unfocused past the recap threshold (once per away period, gated by [`FocusTracker::recap_due`]).
/// The shell must have rolled out session recap (`session_recap_available`), with no opt-out via `ui.notifications.session_recap`.
/// The active agent must have *finished its turn* with nothing pending that could wake it: idle, no modal, no pending question, established session.
/// No running background task either; a completing bg task can auto-wake the agent.
/// Generating it now means the recap is already in the scrollback when the user returns.
fn should_pregenerate_away_recap(app: &AppView) -> bool {
    if !(app.session_recap_available
        && app.notification_service.focus_tracker.recap_due()
        && app.notification_service.config().session_recap)
    {
        return false;
    }
    let ActiveView::Agent(id) = app.active_view else {
        return false;
    };
    app.agents.get(&id).is_some_and(|agent| {
        agent.session.state.is_idle()
            && agent.active_modal.is_none()
            && agent.question_view.is_none()
            && agent.session.session_id.is_some()
            && !agent.session.has_running_bg_tasks()
    })
}

/// Bookkeeping shared by the JoinSet arm and the deferred SessionLoaded drain.
/// A deferred load that sets `billing_poll_wanted` must arm the poll here; waiting for an unrelated later event would stall billing/gate timers.
fn after_task_complete_dispatch(
    app: &AppView,
    animation_tick_at: &mut Option<Instant>,
    tick_interval: Duration,
    resize_debounce_at: &mut Option<Instant>,
    billing_poll_at: &mut Option<Instant>,
    billing_poll_interval: Duration,
    gate_poll_at: &mut Option<Instant>,
    gate_poll_interval: Duration,
    presenter: &mut Presenter,
) {
    schedule_tick(animation_tick_at, app, tick_interval);
    *resize_debounce_at = None;
    if app.billing_poll_wanted && billing_poll_at.is_none() {
        *billing_poll_at = Some(Instant::now() + billing_poll_interval);
    } else if !app.billing_poll_wanted {
        *billing_poll_at = None;
    }
    if !app.has_access() && gate_poll_at.is_none() {
        *gate_poll_at = Some(Instant::now() + gate_poll_interval);
    } else if app.has_access() {
        *gate_poll_at = None;
    }
    presenter.request(false);
}

/// Schedule the next animation tick when demanded and none is pending.
pub(crate) fn schedule_tick(tick_at: &mut Option<Instant>, app: &AppView, interval: Duration) {
    if tick_at.is_none() {
        let interval = match app.tick_demand() {
            crate::app::app_view::TickDemand::None => return,
            // A view can request a faster cadence than the configured animation fps (e.g. the /gboom easter egg targets ~30 fps).
            crate::app::app_view::TickDemand::Fast => match app.tick_interval_ceiling() {
                Some(ceiling) => interval.min(ceiling),
                None => interval,
            },
            // Only low-frequency work (welcome shimmer, Cmd link poll): don't spin the full 30fps loop for it
            crate::app::app_view::TickDemand::Rest => {
                interval.max(crate::app::app_view::REST_TICK_INTERVAL)
            }
            crate::app::app_view::TickDemand::Slow => {
                interval.max(crate::app::app_view::SLOW_TICK_INTERVAL)
            }
        };
        *tick_at = Some(Instant::now() + interval.max(MIN_TICK_INTERVAL));
    }
}

/// Sync `appearance_watcher` with the current `AUTO_MODE` flag.
/// Starts or stops the watcher as needed; no-op when consistent.
fn sync_appearance_watcher(watcher: &mut Option<SystemAppearanceWatcher>) {
    let should_auto = theme_cache::is_auto_mode();
    if should_auto != watcher.is_some() {
        *watcher = SystemAppearanceWatcher::start_if_auto(should_auto);
    }
}

fn emit_event_loop_stall(window: super::event_loop_stall::StallWindow) {
    fuigo_telemetry::session_ctx::log_event(super::event_loop_stall::event_loop_stall_event(
        window,
    ));
}

fn flush_pending_stall(stall_rollup: &mut super::event_loop_stall::StallRollup) {
    if let Some(window) = stall_rollup.take() {
        emit_event_loop_stall(window);
    }
}

/// How long quit waits for permission mode saves that already started.
const QUIT_MODE_SAVE_WAIT: Duration = Duration::from_secs(2);

/// On quit, a loosening that already began to write `config.toml` finishes (dropping its task would not stop the
/// commit), and is put back when its window default no longer applies (its tab closed meanwhile). Returns at once when no
/// such save is running; past [`QUIT_MODE_SAVE_WAIT`] the rest is left as it is.
pub(crate) async fn settle_started_mode_saves(tasks: &mut JoinSet<TaskResult>, app: &mut AppView) {
    use super::actions::{ModeSaves, PermissionModeResult};
    let saves = app.confirmed_modes.saves();
    let deadline = Instant::now() + QUIT_MODE_SAVE_WAIT;
    while ModeSaves::lock(&saves).any_started() {
        let Ok(Some(joined)) = tokio::time::timeout_at(deadline, tasks.join_next()).await else {
            tracing::warn!("quit before a permission mode save ended");
            return;
        };
        let Ok(TaskResult::PermissionModeResolved {
            tab,
            canonical,
            request,
            loosening,
            result,
            ..
        }) = joined
        else {
            continue;
        };
        ModeSaves::lock(&saves).settle(request);
        if !loosening || !matches!(result, PermissionModeResult::Saved { .. }) {
            continue;
        }
        for effect in dispatch::put_back_unapplied_save(app, tab, request, canonical) {
            if let Effect::PersistPermissionMode {
                canonical,
                session_id,
                persist,
                before,
            } = effect
            {
                let tx = app.acp_tx.clone();
                let put_back = effects::persist_permission_mode_tracked(
                    canonical, session_id, persist, before, tx,
                );
                // Its own bound: the save it undoes may have used up the first one.
                let _ = tokio::time::timeout(QUIT_MODE_SAVE_WAIT, put_back).await;
            }
        }
    }
}

/// Every normal exit of the main loop: flushes the stall window, stops a sign-in hidden by Esc, settles started mode
/// saves, then [`finish_run`].
pub(super) async fn finish_loop_run(
    tasks: &mut JoinSet<TaskResult>,
    app: &mut AppView,
    stall_rollup: &mut super::event_loop_stall::StallRollup,
) -> RunResult {
    flush_pending_stall(stall_rollup);
    if let Some(left) = app.cancelled_sign_in.take()
        && let crate::app::app_view::SignInKind::Subscription(provider) = left.provider
        && let Ok(store) = fuigo_shell::auth::subscription::default_store()
    {
        // Aborting the task is not enough: an approved code may already be in its exchange
        store.supersede_sign_ins(provider);
    }
    // A Flux key already minted in a running exchange is saved before the runtime goes away.
    fuigo_shell::auth::flux_signin::wait_for_exchanges(
        fuigo_shell::auth::flux_signin::EXCHANGE_QUIT_WAIT,
    )
    .await;
    effects::flux_signin::show_unreported_saves(app, true);
    settle_started_mode_saves(tasks, app).await;
    finish_run(app)
}

/// Exit funnel: releases the startup obligation and builds [`ExitInfo`].
/// Summaries are fullscreen-only and always read the root agent.
pub(super) fn finish_run(app: &mut AppView) -> RunResult {
    app.abandon_startup();
    // P142: a leader notice no session on screen showed is printed once the terminal is restored.
    super::keep_unshown_leader_notices(std::mem::take(&mut app.leader_notices));
    let exit_info = app.active_agent().and_then(|agent| {
        let sid = agent.session.session_id.as_ref()?;
        let summary = if app.screen_mode.is_fullscreen() {
            use crate::views::session_title;
            let last_prompt = session_title::last_user_prompt_line(agent);
            let last_response = session_title::last_agent_message_line(agent);
            (last_prompt.is_some() || last_response.is_some()).then(|| super::ExitSummary {
                title: session_title::entry_title(agent),
                last_prompt,
                last_response,
            })
        } else {
            None
        };
        Some(super::ExitInfo {
            session_id: sid.0.to_string(),
            minimal: app.screen_mode.is_minimal(),
            summary,
        })
    });
    RunResult {
        exit_info,
        quit_for_update: app.quit_for_update,
        relaunch: app.relaunch.clone(),
    }
}

/// Result of draining and processing terminal events.
struct DrainResult {
    /// Whether any event produced a visual change requiring a draw.
    needs_draw: bool,
    /// Whether the app should quit.
    should_quit: bool,
    /// Whether resize was the only source of change (no key/mouse/action changes).
    /// When true, the caller should debounce the draw to avoid redundant layout rebuilds during continuous terminal resize drags.
    resize_only: bool,
    /// Whether the next draw must be preceded by a full clear and repaint.
    /// Set on refocus in editor/multiplexer contexts to heal out-of-band stranded rows.
    force_repaint: bool,
    /// Count of coalesced events processed in this drain batch, summed into the stall window's `events_handled`.
    handled: u32,
}

struct RoutedInputEvent {
    event: Event,
    arrived_at: std::time::Instant,
    paste_provenance: PasteProvenance,
    /// Replayed startup type-ahead: it was captured before the live input reader
    /// started, so the OS modifier state sampled *now* says nothing about the
    /// modifiers held when the key was actually typed.
    is_startup_replay: bool,
}

fn model_picker_open(app: &AppView) -> bool {
    use crate::slash::commands::model::suggesting_models;
    match app.active_view {
        ActiveView::Agent(_) => app.active_agent().is_some_and(|agent| {
            matches!(&agent.active_modal, Some(crate::views::modal::ActiveModal::ArgPicker { command, .. })
                if matches!(command.as_str(), "model" | "m")) || suggesting_models(&agent.prompt)
        }),
        ActiveView::Welcome => suggesting_models(&app.welcome_prompt),
        ActiveView::AgentDashboard => app.dashboard.as_ref().is_some_and(|dash| suggesting_models(&dash.dispatch)),
    }
}

fn tty_suspend_armed(app: &AppView) -> bool {
    app.pending_editor.is_some() || app.pending_pager_path.is_some()
}

fn normalize_input_event(
    timed: TimedInputEvent,
    live_input_started_at: std::time::Instant,
) -> RoutedInputEvent {
    let TimedInputEvent { event, arrived_at } = timed;
    let is_startup_replay = arrived_at < live_input_started_at;
    #[cfg(target_os = "linux")]
    {
        use crossterm::event::{MouseButton, MouseEventKind};
        let is_unmodified_middle_down = match &event {
            Event::Mouse(mouse) => {
                mouse.kind == MouseEventKind::Down(MouseButton::Middle)
                    && mouse.modifiers.is_empty()
            }
            _ => false,
        };
        if is_unmodified_middle_down
            && let Some(text) = crate::clipboard::system_primary_selection_get()
        {
            return RoutedInputEvent {
                event: Event::Paste(text),
                arrived_at,
                paste_provenance: PasteProvenance::X11Primary,
                is_startup_replay,
            };
        }
    }
    RoutedInputEvent {
        event,
        arrived_at,
        paste_provenance: PasteProvenance::Terminal,
        is_startup_replay,
    }
}

/// Process a terminal event, then drain any buffered events before returning.
///
/// Crossterm buffers input events while the app is drawing.
/// Without draining, each event triggers a separate `draw()` call.
/// When draw takes longer than the scroll cadence (16 ms), hundreds of buffered scroll events cause hundreds of sequential draws.
/// That freezes the UI for seconds or minutes.
///
/// Before processing, [`coalesce_rapid_keys`] fixes paste on terminals without bracketed paste (e.g. Windows PowerShell).
/// The persistent [`CsiFragmentFilter`](super::csi_filter::CsiFragmentFilter) filters leaked CSI fragments (SGR mouse and focus reports).
/// The persistent [`X10ReassemblyFilter`](super::x10_filter::X10ReassemblyFilter) recombines relay-mangled X10 mouse reports.
async fn drain_and_process(
    first: TimedInputEvent,
    input_rx: &mut tokio::sync::mpsc::UnboundedReceiver<TimedInputEvent>,
    app: &mut AppView,
    tasks: &mut JoinSet<TaskResult>,
    progress_tx: &tokio::sync::mpsc::UnboundedSender<effects::RestoreProgressMsg>,
    csi_filter: &mut super::csi_filter::CsiFragmentFilter,
    x10_filter: &mut super::x10_filter::X10ReassemblyFilter,
    xt_filter: &mut super::xt_filter::XtversionFilter,
    live_input_started_at: std::time::Instant,
    writer_event_rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::render::draw::WriterEvent>,
    presenter: &mut Presenter,
) -> anyhow::Result<DrainResult> {
    let mut needs_draw = false;
    let mut had_resize = false;
    let mut had_non_resize_change = false;
    let mut force_repaint = false;

    // Collect all immediately-available events for paste coalescing.
    let mut raw_events = vec![first];
    drain_immediate(&mut raw_events, input_rx);

    // Replayed startup type-ahead is already filtered and ordered; it must not be re-read as a
    // paste burst (its events are stamped with their capture time, so the rapid-key heuristic
    // would fold a typed prompt plus its Enter into one synthetic Paste)
    let live_start = raw_events.partition_point(|event| event.arrived_at < live_input_started_at);
    let mut live_events = raw_events.split_off(live_start);
    let startup_events = raw_events;

    // XTVERSION reply removal must precede paste coalescing so reply chars are never folded into a synthetic Paste
    if xt_filter.armed() {
        live_events =
            super::xt_filter::filter_with_fragment_wait(xt_filter, live_events, input_rx).await;
    }

    // On terminals without bracketed paste, try to capture more events that may still be in transit from the input reader thread
    if should_extend_for_paste(&live_events) && detect_paste(&mut live_events, input_rx).await {
        collect_remaining_paste(&mut live_events, input_rx).await;
        // The paste extension pulled more events off the channel without running them through the still-armed filter
        // A late or split XTVERSION reply could otherwise be folded into the paste
        if xt_filter.armed() {
            live_events =
                super::xt_filter::filter_with_fragment_wait(xt_filter, live_events, input_rx).await;
        }
    }

    // Over SSH the connect could not know the terminal draws images; once its XTVERSION reply says so, tell the agent
    if xt_filter.previews_turned_on()
        && let Ok(params) = serde_json::value::RawValue::from_string("{}".to_owned())
    {
        let notice = agent_client_protocol::ExtNotification::new(
            fuigo_shell::session::notifications::INLINE_IMAGE_PREVIEWS_ON_METHOD,
            params.into(),
        );
        let _ = fuigo_acp_lib::acp_send(notice, &app.acp_tx).await;
    }

    // The /gboom game tracks keys by press/release, so it needs the release events that `coalesce_rapid_keys` strips (and it never pastes)
    // Skip coalescing while it owns input
    let mut coalesced = startup_events;
    if app.gboom_active() {
        coalesced.extend(live_events);
    } else {
        coalesced.extend(coalesce_rapid_keys(live_events));
    }
    let coalesced = csi_filter.filter(coalesced);
    let coalesced = x10_filter.filter(coalesced);
    let coalesced = coalesced
        .into_iter()
        .map(|event| normalize_input_event(event, live_input_started_at))
        .collect::<Vec<_>>();

    drain_writer_receipts(writer_event_rx, app, presenter)?;

    let mut handled: u32 = 0;

    let suspend_armed_after_event = std::cell::Cell::new(false);
    let mut handle_one = |routed: &RoutedInputEvent| -> anyhow::Result<bool> {
        drain_writer_receipts(writer_event_rx, app, presenter)?;
        let ev = &routed.event;
        // FocusGained / FocusLost return below without reaching `handle_input`: clear the peer dialog's painted proof here,
        // at first sight, so a later key of this batch cannot act on a stale screen.
        if AppView::event_disturbs_screen(ev) {
            app.note_screen_disturbed();
        }
        match ev {
            Event::FocusGained => {
                crate::views::welcome::set_focused(true);
                // Re-assert mouse capture on refocus: ConPTY-backed relays (VS Code on Windows with a WSL/SSH session) can strip DEC private modes
                // That silently downgrades mouse reports from SGR to legacy X10
                // X10 column-coordinate bytes of 95 or more then corrupt into typed characters
                // Idempotent everywhere else, and gated so a deliberate capture-off state is never undone
                reassert_mouse_capture_on_focus(&app.escape_writer);
                // Force a full repaint on refocus to heal out-of-band stranded rows.
                // Sets needs_draw (not had_non_resize_change)
                // The draw site honors force_repaint ahead of the resize debounce, clearing even a coalesced same-size resize
                if crate::terminal::terminal_context().repaints_pane_out_of_band() {
                    force_repaint = true;
                    needs_draw = true;
                }
                // Capture recap eligibility BEFORE on_focus_gained() clears the away timer
                // Auto recap requires the shell rollout flag plus the notifications opt-in; manual `/recap` only needs the flag
                let recap_due = app.session_recap_available
                    && app.notification_service.focus_tracker.recap_due()
                    && app.notification_service.config().session_recap;
                app.notification_service.focus_tracker.on_focus_gained();
                // Pre-warm AppKit's lazy dlopen off the UI thread (once)
                // The first changeCount poll after returning is then just the cheap metadata read and never stalls a frame on the framework load
                // FocusGained is itself an active loop iteration, so the opportunistic poll (after drain_and_process) does the clipboard check
                // No debounce, no timer, and `needs_animation` is never kept hot for it
                if app.contextual_hints.image_input
                    && crate::clipboard::clipboard_image_probe_supported()
                {
                    crate::clipboard::prewarm_image_probe();
                }
                // The user may have just subscribed in the browser and tabbed back
                let effs = app.fire_subscription_check("focus");
                if process_effects(effs, tasks, app, progress_tx) {
                    return Ok(true);
                }
                // Restore Prompt on refocus: needs-input overlay always, else idle non-vim.
                match app.active_view {
                    ActiveView::Agent(id) => {
                        if let Some(agent) = app.agents.get_mut(&id)
                            && agent.should_restore_prompt_on_focus_gained()
                        {
                            agent.set_active_pane(crate::views::agent::ActivePane::Prompt, false);
                            needs_draw = true;
                            had_non_resize_change = true;
                        }

                        // Automatic "where was I" recap: the user just returned after being away long enough
                        // Only when the session is idle and not blocked by a modal or pending question
                        // Compute eligibility into a bool first so the immutable agent borrow is dropped before dispatch (&mut app)
                        let eligible = app.agents.get(&id).is_some_and(|agent| {
                            agent.session.state.is_idle()
                                && agent.active_modal.is_none()
                                && agent.question_view.is_none()
                                && agent.session.session_id.is_some()
                                && !agent.session.has_running_bg_tasks()
                        });
                        if recap_due && eligible {
                            let effs = dispatch::dispatch(
                                crate::app::actions::Action::SendRecap { auto: true },
                                app,
                            );
                            if process_effects(effs, tasks, app, progress_tx) {
                                return Ok(true);
                            }
                            needs_draw = true;
                            had_non_resize_change = true;
                        }
                    }
                    ActiveView::Welcome => {
                        if matches!(app.auth_state, AuthState::Done) && !app.welcome_prompt_focused
                        {
                            app.welcome_prompt_focused = true;
                            needs_draw = true;
                            had_non_resize_change = true;
                        }
                    }
                    // The dashboard manages its own input/overview focus (`list_focused`)
                    // Refocusing the terminal must not override the user's choice (e.g. vim overview focus).
                    ActiveView::AgentDashboard => {}
                }
                return Ok(false);
            }
            Event::FocusLost => {
                crate::views::welcome::set_focused(false);
                app.notification_service.focus_tracker.on_focus_lost();
                // The /gboom game latches held keys until their release; a release can be lost while unfocused, so stop all movement
                if app.gboom_active() {
                    app.gboom_release_all_games();
                    needs_draw = true;
                }
                return Ok(false);
            }
            _ => {}
        }
        // Voice capture chord (Ctrl+Space or F8), handled here before normal routing so the release reaches us and the key never lands as text
        // Hold-to-talk where releases are reported (press records, release stops), else tap toggle
        // A release is only ours when a hold session owns it
        // A bare Space release (Ctrl lifted first) thus stops hold-to-talk without eating every Space release during normal typing
        // `[ui].voice_keybind_enabled` (read live, like `voice_capture_mode`) silences chord presses without touching `/voice`
        // See `voice_chord_claims_event` for the exact press/release/hold gating
        if let Event::Key(ke) = ev
            && app.voice_mode_enabled
            && fuigo_voice::AUDIO_SUPPORTED
            && is_voice_chord(ke)
            && voice_chord_claims_event(
                ke.kind,
                app.current_ui.voice_keybind_enabled.unwrap_or(true),
                app.voice_hold_owned(),
            )
        {
            // Hold-to-talk only when selected AND the terminal reports key releases (Kitty protocol); otherwise fall back to a tap toggle
            let hold_mode = crate::settings::canonical_voice_capture_mode(
                app.current_ui.voice_capture_mode.as_deref(),
            ) == "hold";
            let action = voice_chord_action(
                hold_mode,
                crate::app::kitty_releases_reported(),
                ke.kind,
                app.voice_listening(),
                app.voice_hold_owned(),
            );
            if let Some(action) = action {
                let effs = dispatch::dispatch(action, app);
                if process_effects(effs, tasks, app, progress_tx) {
                    return Ok(true);
                }
                needs_draw = true;
                had_non_resize_change = true;
            }
            return Ok(false);
        }
        let is_resize = matches!(ev, Event::Resize(_, _));
        // Replayed startup keys carry the modifiers they were typed with; sampling the CURRENT OS
        // modifier state for them would, for example, turn a plain startup Enter into Shift+Enter
        // because the user happens to be holding Shift now.
        let _rescue_guard = routed
            .is_startup_replay
            .then(crate::input::suppress_os_modifier_rescue);
        let picker_open = model_picker_open(app);
        match app.handle_input_at_with_paste_provenance(
            ev,
            routed.arrived_at,
            routed.paste_provenance,
        ) {
            InputOutcome::Action(action) => {
                let effs = dispatch::dispatch(action, app);
                if process_effects(effs, tasks, app, progress_tx) {
                    return Ok(true);
                }
                needs_draw = true;
                had_non_resize_change = true;
            }
            InputOutcome::ActionThenForward(action) => {
                // One combined effect wave so forwarded state (e.g. CycleMode) shapes session/new meta.
                let effs = dispatch_then_forward(
                    action,
                    ev,
                    routed.arrived_at,
                    routed.paste_provenance,
                    app,
                );
                if process_effects(effs, tasks, app, progress_tx) {
                    return Ok(true);
                }
                needs_draw = true;
                had_non_resize_change = true;
            }
            InputOutcome::ActionPair(first, second) => {
                // Effect barrier: first must fully resolve before second (e.g. revert preview then open reset).
                let effs = dispatch::dispatch(first, app);
                if process_effects(effs, tasks, app, progress_tx) {
                    return Ok(true);
                }
                let effs = dispatch::dispatch(second, app);
                if process_effects(effs, tasks, app, progress_tx) {
                    return Ok(true);
                }
                needs_draw = true;
                had_non_resize_change = true;
            }
            InputOutcome::Changed => {
                needs_draw = true;
                if is_resize {
                    had_resize = true;
                    app.queue_status_line_resize();
                } else {
                    had_non_resize_change = true;
                }
            }
            // AppView converts ArmPending into Changed; defensive if one slips through
            InputOutcome::ArmPending { .. } => {
                needs_draw = true;
                had_non_resize_change = true;
            }
            InputOutcome::Unchanged => {}
        }
        if !picker_open && model_picker_open(app) {
            process_effects(
                vec![Effect::RefreshModels { force: false }],
                tasks,
                app,
                progress_tx,
            );
        }
        suspend_armed_after_event.set(tty_suspend_armed(app));
        Ok(false)
    };

    for routed in &coalesced {
        handled = handled.saturating_add(1);
        if handle_one(routed)? {
            return Ok(DrainResult {
                needs_draw,
                should_quit: true,
                resize_only: false,
                force_repaint: false,
                handled,
            });
        }
        // Hand off to the TTY-taking child before later buffered events mutate UI state.
        if suspend_armed_after_event.get() {
            break;
        }
    }

    let mut wake = Vec::new();
    for (id, agent) in &mut app.agents {
        if std::mem::take(&mut agent.drain_after_queue_edit) {
            wake.push(*id);
        }
    }
    for id in wake {
        let effects = super::queue_edit::wake_queued_prompts(app, id);
        needs_draw |= !effects.is_empty();
        had_non_resize_change |= !effects.is_empty();
        app.pending_effects.extend(effects);
    }

    Ok(DrainResult {
        needs_draw,
        should_quit: false,
        resize_only: had_resize && !had_non_resize_change,
        force_repaint,
        handled,
    })
}

// ── Paste coalescing for terminals without bracketed paste ───────────

/// Timeout for the first extension round (detection).
/// If no event arrives within this window the batch was a normal keystroke.
const PASTE_DETECT_TIMEOUT: Duration = Duration::from_millis(2);

/// Timeout for subsequent rounds once paste has been detected.
const PASTE_CONTINUE_TIMEOUT: Duration = Duration::from_millis(10);

/// Safety cap on events accumulated in one extension pass.
const PASTE_EXTEND_MAX_EVENTS: usize = 5_000;

/// Returns `true` when the batch contains pasteable key events but no
/// `Event::Paste` (i.e. bracketed paste is not handling it).
fn should_extend_for_paste(events: &[TimedInputEvent]) -> bool {
    !events.iter().any(|e| matches!(e.event, Event::Paste(_)))
        && events.iter().any(|e| is_pasteable_key_event(&e.event))
}

/// Wait [`PASTE_DETECT_TIMEOUT`] for a follow-up event.
/// Returns `true` if a **pasteable key event** arrives within the window.
/// Non-key events (mouse, focus, releases) are collected but do not count as paste evidence.
async fn detect_paste(
    batch: &mut Vec<TimedInputEvent>,
    input_rx: &mut tokio::sync::mpsc::UnboundedReceiver<TimedInputEvent>,
) -> bool {
    match tokio::time::timeout(PASTE_DETECT_TIMEOUT, input_rx.recv()).await {
        Ok(Some(ev)) => {
            let prev_len = batch.len();
            batch.push(ev);
            drain_immediate(batch, input_rx);
            batch[prev_len..]
                .iter()
                .any(|e| is_pasteable_key_event(&e.event))
        }
        _ => false,
    }
}

/// Collect remaining paste events using [`PASTE_CONTINUE_TIMEOUT`].
/// Only pasteable key events extend the timeout; non-key events are collected but do not keep the loop alive.
async fn collect_remaining_paste(
    batch: &mut Vec<TimedInputEvent>,
    input_rx: &mut tokio::sync::mpsc::UnboundedReceiver<TimedInputEvent>,
) {
    let mut extended = 0usize;
    loop {
        if extended >= PASTE_EXTEND_MAX_EVENTS {
            break;
        }
        match tokio::time::timeout(PASTE_CONTINUE_TIMEOUT, input_rx.recv()).await {
            Ok(Some(ev)) => {
                let prev_len = batch.len();
                batch.push(ev);
                extended += 1;
                drain_immediate(batch, input_rx);
                if !batch[prev_len..]
                    .iter()
                    .any(|e| is_pasteable_key_event(&e.event))
                {
                    continue;
                }
            }
            _ => break,
        }
    }
}

/// Non-blocking drain of all immediately available events.
pub(super) fn drain_immediate(
    batch: &mut Vec<TimedInputEvent>,
    input_rx: &mut tokio::sync::mpsc::UnboundedReceiver<TimedInputEvent>,
) {
    while let Ok(ev) = input_rx.try_recv() {
        batch.push(ev);
    }
}

/// Minimum key events in a run to trigger paste coalescing.
const PASTE_COALESCE_THRESHOLD: usize = 3;

// Coalesce >=256 single-line key events averaging <=1 ms per event into one
// Paste, preserving trailing Enter keys as submits. Keep small or human-paced input
// as keys so completion, key bindings and ordinary typing retain their semantics.
const LARGE_TEXT_PASTE_THRESHOLD: usize = 256;

/// Minimum run length for the Windows path-shape coalesce branch.
/// Covers the shortest realistic dropped image path (`C:\x.png`, `/a.png`) while leaving short typed prose alone.
#[cfg(target_os = "windows")]
const PATH_COALESCE_THRESHOLD: usize = 8;

/// Check if a terminal event is a pasteable key press: a character, Enter, or Tab with no control modifiers (Ctrl/Alt/Super).
///
/// Only matches `Press` (not `Repeat` or `Release`).
/// Repeat events come from held keys, not paste; Release events carry no text.
fn is_pasteable_key_event(ev: &Event) -> bool {
    match ev {
        Event::Key(ke) if ke.kind == KeyEventKind::Press => match ke.code {
            KeyCode::Char(_) => {
                ke.modifiers.is_empty()
                    || ke.modifiers == KeyModifiers::SHIFT
                    || crate::input::key::is_altgr(ke.modifiers)
            }
            KeyCode::Enter | KeyCode::Tab => ke.modifiers.is_empty(),
            _ => false,
        },
        _ => false,
    }
}

/// A pasted line feed (`\n`, 0x0A).
/// In raw mode crossterm parses a bare LF as `Ctrl+J` (0x0A is the control code for `j`).
/// A real Enter keypress is a carriage return (`\r`) parsed as [`KeyCode::Enter`].
/// So an `Enter` immediately followed by this is a pasted CRLF line break, not a submit; see [`coalesce_rapid_keys`].
fn is_paste_lf(ev: &Event) -> bool {
    matches!(ev, Event::Key(ke)
        if ke.kind == KeyEventKind::Press
            && ke.code == KeyCode::Char('j')
            && ke.modifiers == KeyModifiers::CONTROL)
}

/// Map a voice-chord key event to its action (pure, so it's unit-testable).
///
/// Hold mode is press-to-record / release-to-stop, but only a hold-*owned* session stops on release.
/// A `/voice`/toggle session (not hold-owned) has no release of its own, so a press toggles it off.
/// Elsewhere it's a tap toggle.
fn voice_chord_action(
    hold_mode: bool,
    releases_reported: bool,
    kind: KeyEventKind,
    listening: bool,
    hold_owned: bool,
) -> Option<crate::app::actions::Action> {
    use crate::app::actions::Action;
    if hold_mode && releases_reported {
        match kind {
            KeyEventKind::Press if !listening => Some(Action::EnableVoiceMode),
            KeyEventKind::Press if !hold_owned => Some(Action::VoiceToggle),
            KeyEventKind::Release => Some(Action::VoiceStop),
            _ => None, // repeat while a hold is held, or press of a hold-owned session
        }
    } else if kind == KeyEventKind::Press {
        Some(Action::VoiceToggle)
    } else {
        None
    }
}

/// Whether the event-loop intercept claims a voice-chord key event (pure for unit tests).
///
/// An active hold session owns its chord events end-to-end regardless of the Voice shortcut setting.
/// Its release only ever stops capture, so flipping the setting off mid-hold must not orphan it and wedge the mic open.
/// Outside a hold, a bare release is never ours (normal typing) and a press honors the setting.
/// An unclaimed press falls through to normal routing, where `ActionId::VoiceToggle` resolution is gated on the same setting.
fn voice_chord_claims_event(kind: KeyEventKind, keybind_enabled: bool, hold_owned: bool) -> bool {
    if hold_owned {
        return true;
    }
    kind != KeyEventKind::Release && keybind_enabled
}

/// The voice-capture chord: **Ctrl+Space** or **F8**.
/// A press needs the exact chord (matching the registry, so Shift+F8 / Ctrl+Alt+Space don't fire).
/// A release matches the key alone (Space/F8), since on Kitty the Ctrl release can precede Space and drop the CONTROL bit.
/// Callers gate release handling on an owning hold session, so a stray bare release is a no-op.
fn is_voice_chord(ke: &KeyEvent) -> bool {
    match ke.kind {
        KeyEventKind::Release => matches!(ke.code, KeyCode::Char(' ') | KeyCode::F(8)),
        _ => {
            (ke.code == KeyCode::Char(' ') && ke.modifiers == KeyModifiers::CONTROL)
                || (ke.code == KeyCode::F(8) && ke.modifiers.is_empty())
        }
    }
}

/// Coalesce runs of rapid key events into synthetic `Event::Paste` events.
/// On terminals without bracketed paste, pasted text arrives as individual key events.
/// Enter keys mid-run would otherwise trigger "submit prompt" and split multi-line pastes.
///
/// A contiguous run of character/Enter/Tab events is replaced with a single `Event::Paste` when EITHER:
///
/// 1. `>= PASTE_COALESCE_THRESHOLD` events AND an Enter is followed by more characters (unambiguous multi-line paste).
///    A run containing a carriage-return/line-feed pair (an `Enter` immediately followed by [`is_paste_lf`]) also qualifies.
///    A pasted Windows line break arrives as CRLF, `Enter` (`\r`) then `Ctrl+J` (`\n`), whereas a real Enter keypress is a lone `\r`.
///    So this coalesces the paste (e.g. `"foo\r\n"`) without swallowing a genuine submit.
/// 2. **Windows only:** `>= PATH_COALESCE_THRESHOLD` events AND the assembled text starts with a drag-drop-style path anchor.
///    Some Windows Terminal versions deliver dropped paths as keystrokes instead of a bracketed paste; this branch recovers them.
///
/// 3. A single-line burst of at least 256 events averaging at most 1 ms per event.
///    A trailing Enter is kept as a key, so submitting immediately after pasting still works.
///
/// No-op when bracketed paste already arrives as `Event::Paste`.
/// Split replayed startup type-ahead (stamped before `live_input_started_at`) off the front and
/// coalesce only the live tail: replayed events are already filtered and ordered, and folding them
/// into a synthetic paste would swallow the submit Enter typed during startup.
fn coalesce_rapid_keys_since(
    events: Vec<TimedInputEvent>,
    live_input_started_at: std::time::Instant,
) -> Vec<TimedInputEvent> {
    let live_start = events.partition_point(|event| event.arrived_at < live_input_started_at);
    let mut events = events;
    let live_events = events.split_off(live_start);
    events.extend(coalesce_rapid_keys(live_events));
    events
}

fn coalesce_rapid_keys(events: Vec<TimedInputEvent>) -> Vec<TimedInputEvent> {
    // Fast path: not enough events for coalescing to trigger.
    if events.len() < PASTE_COALESCE_THRESHOLD {
        return events;
    }

    // If Event::Paste fragments are mixed with key events, merge everything into a single Event::Paste
    // Windows Terminal can split a large bracketed paste across read boundaries
    let (mut has_paste, mut has_keys) = (false, false);
    for e in &events {
        has_paste |= matches!(e.event, Event::Paste(_));
        has_keys |= is_pasteable_key_event(&e.event);
    }
    if has_paste {
        return if has_keys {
            merge_paste_fragments(events)
        } else {
            events
        };
    }

    // Remove Release events: handlers ignore them and they'd break run detection
    // Exception: voice-chord releases (needed for hold-to-talk)
    let events: Vec<TimedInputEvent> = events
        .into_iter()
        .filter(|ev| {
            !matches!(&ev.event, Event::Key(ke)
                if ke.kind == KeyEventKind::Release && !is_voice_chord(ke))
        })
        .collect();

    let mut result = Vec::with_capacity(events.len());
    let mut i = 0;

    while i < events.len() {
        if is_pasteable_key_event(&events[i].event) {
            let run_start = i;
            let arrived_at = events[i].arrived_at;
            let mut text = String::new();
            let mut seen_enter = false;
            let mut has_char_after_enter = false;
            // An Enter (`\r`) immediately followed by a pasted LF (`\n`): the CRLF signature of a pasted Windows line break, never a submit
            let mut has_crlf = false;
            let mut prev_was_enter = false;

            while i < events.len() {
                if is_pasteable_key_event(&events[i].event) {
                    if let Event::Key(ke) = &events[i].event {
                        match ke.code {
                            KeyCode::Char(c) => {
                                text.push(c);
                                if seen_enter {
                                    has_char_after_enter = true;
                                }
                                prev_was_enter = false;
                            }
                            KeyCode::Enter => {
                                text.push('\n');
                                seen_enter = true;
                                prev_was_enter = true;
                            }
                            KeyCode::Tab => {
                                text.push('\t');
                                if seen_enter {
                                    has_char_after_enter = true;
                                }
                                prev_was_enter = false;
                            }
                            _ => unreachable!("is_pasteable_key_event guards this"),
                        }
                    }
                    i += 1;
                } else if prev_was_enter && is_paste_lf(&events[i].event) {
                    // LF half of a pasted CRLF: the preceding Enter already pushed '\n'
                    // Absorb this without a second newline and without letting it reach its Ctrl+J binding
                    has_crlf = true;
                    prev_was_enter = false;
                    i += 1;
                } else {
                    break;
                }
            }

            let run_len = i - run_start;
            let multiline_paste =
                (run_len >= PASTE_COALESCE_THRESHOLD && has_char_after_enter) || has_crlf;
            // Windows fallback for drag-drops that arrive as a key burst instead of a bracketed paste
            // Reuse the drop classifier's anchor detector so the two layers can't drift on what counts as a path
            #[cfg(target_os = "windows")]
            let path_shaped_drop = run_len >= PATH_COALESCE_THRESHOLD
                && crate::prompt_images::starts_with_drop_anchor(&text);
            #[cfg(not(target_os = "windows"))]
            let path_shaped_drop = false;
            let trailing_enters = events[run_start..i]
                .iter()
                .rev()
                .take_while(|ev| matches!(ev.event, Event::Key(key) if key.code == KeyCode::Enter))
                .count();
            let text_run_len = run_len - trailing_enters;
            let large_text_paste = text_run_len >= LARGE_TEXT_PASTE_THRESHOLD
                && events[i - trailing_enters - 1]
                    .arrived_at
                    .saturating_duration_since(arrived_at)
                    <= Duration::from_millis(text_run_len as u64);
            if multiline_paste || path_shaped_drop {
                tracing::debug!(
                    run_len,
                    text_len = text.len(),
                    path_shape = path_shaped_drop,
                    "coalesced rapid key events into paste"
                );
                result.push(TimedInputEvent {
                    event: Event::Paste(text),
                    arrived_at,
                });
            } else if large_text_paste {
                // Each trailing Enter contributed one newline byte. Preserve
                // those keys separately; they are submits, not pasted newlines.
                text.truncate(text.len() - trailing_enters);
                result.push(TimedInputEvent {
                    event: Event::Paste(text),
                    arrived_at,
                });
                result.extend_from_slice(&events[i - trailing_enters..i]);
            } else {
                for ev in &events[run_start..i] {
                    result.push(ev.clone());
                }
            }
        } else {
            result.push(events[i].clone());
            i += 1;
        }
    }

    result
}

pub(super) fn is_bare_esc_press(ev: &Event) -> bool {
    matches!(
        ev,
        Event::Key(ke) if ke.code == KeyCode::Esc
            && ke.kind == KeyEventKind::Press
            && ke.modifiers == KeyModifiers::NONE
    )
}

/// Merge `Event::Paste` fragments and interleaved key events into a single `Event::Paste`.
/// Non-paste, non-key events (Resize, Mouse, Focus) are preserved in order around the merged paste.
fn merge_paste_fragments(events: Vec<TimedInputEvent>) -> Vec<TimedInputEvent> {
    let mut result = Vec::new();
    let mut merged_text = String::new();
    let mut merged_arrived_at = None;

    for ev in events {
        match &ev.event {
            Event::Paste(text) => {
                merged_arrived_at.get_or_insert(ev.arrived_at);
                merged_text.push_str(text);
            }
            Event::Key(ke) if is_pasteable_key_event(&ev.event) => {
                merged_arrived_at.get_or_insert(ev.arrived_at);
                match ke.code {
                    KeyCode::Char(c) => merged_text.push(c),
                    KeyCode::Enter => merged_text.push('\n'),
                    KeyCode::Tab => merged_text.push('\t'),
                    _ => {}
                }
            }
            // Non-pasteable keys (Ctrl+C, Backspace, arrows, Release events, etc.) are artifacts of paste fragmentation: drop them
            Event::Key(_) => {}
            _ => {
                if !merged_text.is_empty() {
                    result.push(TimedInputEvent {
                        event: Event::Paste(std::mem::take(&mut merged_text)),
                        arrived_at: merged_arrived_at
                            .take()
                            .expect("non-empty merged paste has an arrival time"),
                    });
                }
                result.push(ev);
            }
        }
    }

    if !merged_text.is_empty() {
        result.push(TimedInputEvent {
            event: Event::Paste(merged_text),
            arrived_at: merged_arrived_at.expect("non-empty merged paste has an arrival time"),
        });
    }

    result
}

/// Consume id-keyed code-restore suppression on a matching `LoadSession` or worktree resume.
/// Leaves `app.restore_code` unchanged for other loads.
pub(crate) fn take_load_restore_code(
    app: &mut AppView,
    effs: &[super::actions::Effect],
) -> Option<bool> {
    let Some(target) = app.suppress_code_restore_once.clone() else {
        return app.restore_code;
    };
    let hit_load = effs.iter().any(|e| match e {
        super::actions::Effect::LoadSession { session_id, .. } => session_id == &target,
        _ => false,
    });
    let hit_worktree = effs.iter().any(|e| match e {
        super::actions::Effect::CreateWorktreeSession {
            load_session_id: Some(sid),
            ..
        } => sid == &target,
        _ => false,
    });
    if hit_load {
        app.suppress_code_restore_once = None;
        return Some(false);
    }
    if hit_worktree {
        // Peek only: worktree resume sends restoreCode:false, then WorktreeForked retargets suppress to the child LoadSession
        return Some(false);
    }
    app.restore_code
}

/// If one-shot suppress is armed for `from`, point it at `to`.
pub(crate) fn retarget_suppress_code_restore(app: &mut AppView, from: &str, to: impl Into<String>) {
    if app.suppress_code_restore_once.as_deref() == Some(from) {
        app.suppress_code_restore_once = Some(to.into());
    }
}

/// Shared [`SessionFlags`] builder (interactive loop and leader-cluster).
///
/// Permission seeds come from the window default (`default_yolo`, `current_ui.permission_mode`), or for a load from the
/// loading tab's own mode.
/// Pre-session `CycleMode` / `SetPermissionMode` update those synchronously, and `ActionThenForward` batches mode dispatch before this runs.
/// Create meta therefore sees the post-mode values without effect-shape sniffing.
pub(crate) fn session_flags_for_effects(
    app: &mut AppView,
    effs: &[super::actions::Effect],
) -> effects::SessionFlags {
    // A load runs the loading tab's own mode (a new tab was seeded from the window default); only a new
    // session takes the window default.
    let loading_tab = effs.iter().find_map(|e| match e {
        super::actions::Effect::LoadSession { agent_id, .. }
        | super::actions::Effect::RestoreAndLoadSession { agent_id, .. } => {
            app.agents.get(agent_id)
        }
        _ => None,
    });
    let (yolo_mode, auto) = match loading_tab {
        Some(agent) => (agent.session.is_yolo(), agent.session.is_auto()),
        None => (
            app.default_yolo,
            matches!(app.current_ui.permission_mode.as_deref(), Some("auto")),
        ),
    };
    effects::SessionFlags {
        pager_dream: app.dream_notice.is_some(),
        plan_mode: app.plan_mode,
        subagents: app.subagents,
        ask_user: app.ask_user,
        restore_code: take_load_restore_code(app, effs),
        agent_override: app.agent_override.clone(),
        yolo_mode,
        auto_mode: super::dispatch::effective_auto(yolo_mode, auto),
        chat_mode: app.chat_mode,
        screen_mode_label: Some(app.screen_mode.meta_label()),
        is_api_key_auth: app.is_api_key_auth,
        resume_local_miss: app.resume_local_miss.clone(),
        pinned_local_resume: app.pinned_local_resume.clone(),
        permission_mode_from_cli: app.permission_mode_from_cli,
    }
}

/// Whether the interactive startup should prepare the optimistic home session right away.
pub(crate) fn should_create_home_on_authenticated_startup(app: &AppView) -> bool {
    matches!(app.active_view, ActiveView::Welcome)
        && app.session_startup_allowed()
        && !app.is_access_blocked()
}

/// Dispatch `action`, re-process `event` through the updated view, return one combined effect list.
/// Shared by the event-loop `ActionThenForward` arm and tests (batches; no effect barrier between).
pub(crate) fn dispatch_then_forward(
    action: Action,
    event: &Event,
    arrived_at: std::time::Instant,
    paste_provenance: PasteProvenance,
    app: &mut AppView,
) -> Vec<Effect> {
    let mut effects = dispatch::dispatch(action, app);
    if let InputOutcome::Action(follow_up) =
        app.handle_input_at_with_paste_provenance(event, arrived_at, paste_provenance)
    {
        effects.extend(dispatch::dispatch(follow_up, app));
    }
    effects
}

/// Spawn effects into the task set. Returns `true` if the app should quit.
pub(crate) fn process_effects(
    effs: Vec<super::actions::Effect>,
    tasks: &mut JoinSet<TaskResult>,
    app: &mut AppView,
    progress_tx: &tokio::sync::mpsc::UnboundedSender<effects::RestoreProgressMsg>,
) -> bool {
    let flags = session_flags_for_effects(app, &effs);
    for eff in effs {
        let clear = matches!(eff, Effect::ClearSetting { .. });
        if let Effect::PersistSetting {
            key,
            value: after,
            rollback_value: before,
        }
        | Effect::ClearSetting {
            key,
            live_value: after,
            rollback_value: before,
        } = eff
        {
            let value = if clear {
                crate::settings::SettingValue::String(String::new())
            } else {
                after.clone()
            };
            let saves = app.setting_saves.entry(key).or_default();
            let edit = saves.first + saves.pending.len();
            saves.pending.push_back(super::app_view::SettingEdit {
                before,
                after,
                result: None,
            });
            let done = effects::queue_config_write(effects::persist_setting(key, value));
            tasks.spawn(async move {
                TaskResult::SettingWritten {
                    key,
                    edit,
                    result: done.await,
                }
            });
            continue;
        }
        if let super::actions::Effect::PersistPermissionMode {
            canonical,
            session_id,
            persist,
            before,
        } = eff
        {
            // One mode change in flight per tab; a later one starts (owner check, save, send, restore) only
            // once the one before it has ended.
            let (ended_tx, ended) = tokio::sync::oneshot::channel::<()>();
            let earlier = app.mode_change_chain.insert(before.tab, ended);
            // The tab's newest change; an older loosening still queued or checking does nothing.
            let latest = app
                .mode_change_latest
                .entry(before.tab)
                .or_default()
                .clone();
            if !matches!(persist, super::actions::PermissionModePersist::Restore(_)) {
                latest.store(before.request, std::sync::atomic::Ordering::SeqCst);
            }
            // What voids this change's write before it happens: a later window default, or the tab closed or
            // bound to another session (swept after each dispatch).
            let window = app.confirmed_modes.window_guard();
            let void = session_id.as_ref().map(|sid| {
                let bound = app
                    .mode_change_bound
                    .entry(before.tab)
                    .or_insert_with(|| (sid.clone(), Default::default()));
                if &bound.0 != sid {
                    *bound = (sid.clone(), Default::default());
                }
                bound.1.clone()
            });
            let saves = app.confirmed_modes.saves();
            if matches!(persist, super::actions::PermissionModePersist::Restore(_)) {
                super::actions::ModeSaves::lock(&saves).start(before.request);
            }
            let tx = app.acp_tx.clone();
            tasks.spawn(async move {
                if let Some(earlier) = earlier {
                    let _ = earlier.await;
                }
                let result = effects::persist_permission_mode_latest(
                    canonical,
                    session_id,
                    persist,
                    before,
                    tx,
                    Some(latest),
                    Some((window, void, saves)),
                )
                .await;
                drop(ended_tx);
                result
            });
            continue;
        }
        if matches!(eff, super::actions::Effect::ResetMouseReporting) {
            // Capture may have been turned off between the request and here; re-check
            if crate::app::MOUSE_CAPTURE_ENABLED.load(std::sync::atomic::Ordering::Acquire) {
                app.escape_writer
                    .emit_command(crossterm::event::DisableMouseCapture);
                app.escape_writer
                    .emit_command(crossterm::event::EnableMouseCapture);
            }
            continue;
        }
        let (quit, meta) = effects::execute(eff, tasks, &app.acp_tx, &app.cwd, &flags, progress_tx);
        // Install auth abort handle if the current auth state still matches.
        if let Some((seq, abort_handle)) = meta.auth_abort_handle
            && let super::app_view::AuthState::Authenticating {
                request_seq,
                handle,
                ..
            } = &mut app.auth_state
            && *request_seq == seq
        {
            *handle = Some(abort_handle);
        }
        // Install URL-poll abort handle when the seq still matches (or is the current Authenticating attempt)
        // Aborted in `abort_prior_auth`
        if let Some((seq, abort_handle)) = meta.auth_url_poll_handle {
            let still_current = matches!(
                &app.auth_state,
                super::app_view::AuthState::Authenticating { request_seq, .. }
                    if *request_seq == seq
            );
            if still_current {
                app.auth_url_poll_handle = Some((seq, abort_handle));
            }
        }
        if quit {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyEventState};

    #[tokio::test]
    async fn clean_focus_exit_straddles_compact() {
        use crate::app::agent::{AgentCommand, AgentId, AgentState};
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        for (complete_first, failed, reconnecting) in [
            (true, false, false),
            (false, true, false),
            (true, false, true),
        ] {
            let mut app = crate::app::app_view::tests::test_app_with_agent();
            let id = AgentId(0);
            let agent = &mut app.agents[&id];
            agent.session.cwd = std::env::temp_dir();
            agent.session.state = AgentState::CommandRunning {
                command: AgentCommand::Compact,
                started_at: std::time::Instant::now(),
            };
            let row = agent.session.enqueue_prompt("waiting question".into());
            agent.enter_queue_edit(row, false, None);
            agent.pane_areas.scrollback = ratatui::layout::Rect::new(0, 0, 80, 10);
            app.reconnect_pending = reconnecting;

            let complete = |app: &mut AppView| {
                dispatch::dispatch(
                    Action::TaskComplete(TaskResult::CompactComplete {
                        agent_id: id,
                        result: if failed {
                            Err(effects::CompactError {
                                cancelled: false,
                                message: "Compaction failed".into(),
                            })
                        } else {
                            Ok(())
                        },
                    }),
                    app,
                )
            };
            if complete_first {
                assert!(complete(&mut app).is_empty());
            }
            drain_and_process(
                TimedInputEvent::now(Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 5,
                    row: 3,
                    modifiers: KeyModifiers::NONE,
                })),
                &mut tokio::sync::mpsc::unbounded_channel().1,
                &mut app,
                &mut JoinSet::new(),
                &tokio::sync::mpsc::unbounded_channel().0,
                &mut super::super::csi_filter::CsiFragmentFilter::new(),
                &mut super::super::x10_filter::X10ReassemblyFilter::new(),
                &mut crate::app::xt_filter::XtversionFilter::new(),
                test_live_input_start(),
                &mut tokio::sync::mpsc::unbounded_channel().1,
                &mut Presenter::new(),
            )
            .await
            .unwrap();
            assert!(matches!(
                app.agents[&id].prompt_mode,
                crate::app::agent_view::PromptMode::Normal
            ));
            let sends = if complete_first {
                std::mem::take(&mut app.pending_effects)
            } else {
                assert!(app.pending_effects.is_empty());
                complete(&mut app)
            };
            if reconnecting {
                assert!(sends.is_empty());
                assert_eq!(
                    app.agents[&id]
                        .session
                        .pending_prompts
                        .front()
                        .unwrap()
                        .text
                        .text,
                    "waiting question"
                );
            } else {
                assert!(matches!(sends.as_slice(),
                    [Effect::SendPrompt { text, .. }] if text.text == "waiting question"));
            }
        }
    }

    #[test]
    fn k1_flagless_reconnect_keeps_cached_token() {
        let init = acp::InitializeResponse::new(acp::ProtocolVersion::V1).meta(
            serde_json::json!({"defaultAuthMethodId": "fuigo.api_key"})
                .as_object()
                .cloned(),
        );
        assert_eq!(reconnect_auth_method(&init).0.as_ref(), "cached_token");
    }

    /// Tests drive live input only: everything they build arrived after the reader started.
    fn test_live_input_start() -> std::time::Instant {
        std::time::Instant::now() - std::time::Duration::from_secs(3600)
    }

    /// The wedged-mouse-reporting reset rides the escape writer via `Effect::ResetMouseReporting`,
    /// re-checking capture at process time; nothing is written inline on the event-loop thread.
    #[cfg(not(windows))]
    #[test]
    fn reset_mouse_reporting_effect_rides_the_writer_queue() {
        use std::sync::atomic::Ordering;
        let mut app = crate::app::app_view::tests::test_app();
        let (tx, rx) = std::sync::mpsc::channel();
        app.escape_writer =
            crate::render::draw::EscapeWriter::new(tx, crate::render::draw::WriterSync::new());
        let mut tasks = JoinSet::new();
        let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let was = crate::app::MOUSE_CAPTURE_ENABLED.swap(true, Ordering::AcqRel);
        let quit = process_effects(
            vec![super::super::actions::Effect::ResetMouseReporting],
            &mut tasks,
            &mut app,
            &progress_tx,
        );
        crate::app::MOUSE_CAPTURE_ENABLED.store(was, Ordering::Release);
        assert!(!quit);
        let disable = rx.try_recv().expect("disable escape queued");
        let enable = rx.try_recv().expect("enable escape queued");
        assert!(String::from_utf8_lossy(disable.data()).contains("\x1b[?1000l"));
        assert!(String::from_utf8_lossy(enable.data()).contains("\x1b[?1000h"));
        assert!(rx.try_recv().is_err(), "exactly one toggle pair expected");
    }

    #[test]
    fn typeahead_classification_keeps_text_drops_noise_and_control() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        // Printable characters (any Shift-only case) and a repeat carry text.
        let press = Event::Key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        assert!(is_typeahead_event(&press), "a printable keypress is text");
        let shifted = Event::Key(KeyEvent::new(KeyCode::Char('H'), KeyModifiers::SHIFT));
        assert!(is_typeahead_event(&shifted), "Shift+char is still text");
        let repeat = Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('h'),
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        ));
        assert!(is_typeahead_event(&repeat), "a key repeat is text");
        let backspace = Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert!(is_typeahead_event(&backspace), "Backspace edits the prompt");
        let paste = Event::Paste("fix the bug".to_string());
        assert!(is_typeahead_event(&paste), "a paste is text");

        // Control-modified keys, Esc, Enter, arrows and function keys are not plain text
        // They are dropped so terminal-reply residue and accidental submits never land in the composer
        let ctrl_c = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!is_typeahead_event(&ctrl_c), "Ctrl+char is not text");
        let alt_a = Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT));
        assert!(!is_typeahead_event(&alt_a), "Alt+char is not text");

        // Windows AltGr chords report as Ctrl+Alt and ARE text there (matching the live composer's `is_text_input_key`); elsewhere they are not
        let altgr = Event::Key(KeyEvent::new(
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        assert_eq!(is_typeahead_event(&altgr), cfg!(target_os = "windows"));
        assert!(!is_typeahead_event(&Event::Key(KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE
        ))));
        let enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!is_typeahead_event(&enter));
        assert!(
            is_startup_submission_enter(&enter),
            "a bare Enter is the submit gesture, resolved by normalize_startup_submissions"
        );
        assert!(
            is_typeahead_event(&Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::SHIFT
            ))),
            "Shift+Enter inserts a newline"
        );
        assert!(
            is_typeahead_event(&Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::ALT
            ))),
            "Alt+Enter inserts a newline"
        );
        let raw_ctrl_b = Event::Key(KeyEvent::new(KeyCode::Char('\u{0002}'), KeyModifiers::NONE));
        assert!(
            !is_typeahead_event(&raw_ctrl_b),
            "raw control bytes do not make a startup draft submittable"
        );
        for raw in ['\u{0008}', '\u{007f}'] {
            assert_eq!(
                normalize_startup_event(Event::Key(KeyEvent::new(
                    KeyCode::Char(raw),
                    KeyModifiers::NONE
                ))),
                Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
                "raw {raw:?} is a Backspace"
            );
        }
        assert!(!is_typeahead_event(&Event::Key(KeyEvent::new(
            KeyCode::Up,
            KeyModifiers::NONE
        ))));

        // A key release carries no text, and terminal reports are noise.
        let release = Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('h'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        assert!(
            !is_typeahead_event(&release),
            "a key release carries no text"
        );
        assert!(!is_typeahead_event(&Event::FocusGained));
        assert!(!is_typeahead_event(&Event::FocusLost));
        assert!(!is_typeahead_event(&Event::Resize(80, 24)));
        assert!(!is_typeahead_event(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 1,
            row: 1,
            modifiers: KeyModifiers::NONE,
        })));
    }

    #[test]
    fn filter_startup_typeahead_preserves_order_and_truncates_at_escape() {
        let timed = |code: KeyCode| {
            TimedInputEvent::now(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
        };
        let chars = |batch: Vec<TimedInputEvent>| -> Vec<char> {
            filter_startup_typeahead(batch)
                .into_iter()
                .filter_map(|e| match e.event {
                    Event::Key(k) => match k.code {
                        KeyCode::Char(c) => Some(c),
                        _ => None,
                    },
                    _ => None,
                })
                .collect()
        };

        // Typing interleaved with noise: keep the text, in order, drop the rest.
        assert_eq!(
            chars(vec![
                TimedInputEvent::now(Event::FocusGained),
                timed(KeyCode::Char('h')),
                TimedInputEvent::now(Event::Resize(80, 24)),
                timed(KeyCode::Char('i')),
            ]),
            vec!['h', 'i'],
            "text kept in original order"
        );

        // A batch that begins with an Esc key is a terminal query reply (DA2/OSC leaking as raw bytes)
        // It is dropped even though its tail decodes as printable characters
        assert!(
            chars(vec![
                timed(KeyCode::Esc),
                timed(KeyCode::Char('[')),
                timed(KeyCode::Char('>')),
                timed(KeyCode::Char('c')),
            ])
            .is_empty(),
            "an Esc-led batch is dropped"
        );

        // The reply can be prefixed by focus/mouse noise so the Esc is not first
        // Genuine typing before it is kept; the noise and the reply tail after the Esc are dropped
        assert_eq!(
            chars(vec![
                TimedInputEvent::now(Event::FocusGained),
                timed(KeyCode::Char('h')),
                timed(KeyCode::Esc),
                timed(KeyCode::Char('[')),
                timed(KeyCode::Char('c')),
            ]),
            vec!['h'],
            "reply tail after a non-leading Esc is dropped, prior typing kept"
        );
    }

    /// Typed Enters survive the capture and are resolved by [`normalize_startup_submissions`]:
    /// a bare Enter after non-empty text submits, a leading one is dropped, Backspace (including
    /// a raw DEL byte) can empty the draft again, a split drain still submits, and replayed
    /// startup events never get folded into a synthetic paste.
    #[test]
    fn startup_submission_enter_survives_capture_and_normalization() {
        let timed = |code: KeyCode| {
            TimedInputEvent::now(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
        };
        let shifted_enter = TimedInputEvent::now(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::SHIFT,
        )));
        let mut enter_chords = filter_startup_typeahead(vec![
            timed(KeyCode::Char('h')),
            shifted_enter.clone(),
            timed(KeyCode::Char('i')),
            timed(KeyCode::Enter),
        ]);
        normalize_startup_submissions(&mut enter_chords);
        assert_eq!(
            enter_chords
                .into_iter()
                .map(|event| event.event)
                .collect::<Vec<_>>(),
            vec![
                Event::Key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE)),
                shifted_enter.event,
                Event::Key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            ],
            "Shift+Enter and bare Enter stay ordered with the captured draft"
        );

        let normalized = |batch| {
            let mut events = filter_startup_typeahead(batch);
            normalize_startup_submissions(&mut events);
            events
        };
        assert!(
            normalized(vec![timed(KeyCode::Enter)]).is_empty(),
            "a leading Enter cannot activate startup UI"
        );
        assert_eq!(
            normalized(vec![timed(KeyCode::Char(' ')), timed(KeyCode::Enter)]).len(),
            1,
            "whitespace is preserved but does not enable submission"
        );
        assert_eq!(
            normalized(vec![
                timed(KeyCode::Char('a')),
                timed(KeyCode::Backspace),
                timed(KeyCode::Enter),
            ])
            .len(),
            2,
            "Backspace can empty the captured draft and suppress submission"
        );
        let mut raw_delete = vec![
            timed(KeyCode::Char('a')),
            TimedInputEvent::now(normalize_startup_event(Event::Key(KeyEvent::new(
                KeyCode::Char('\u{007f}'),
                KeyModifiers::NONE,
            )))),
            timed(KeyCode::Enter),
        ];
        normalize_startup_submissions(&mut raw_delete);
        assert_eq!(
            raw_delete.len(),
            2,
            "raw DEL deletes the draft and suppresses submission"
        );
        let mut split_drain = filter_startup_typeahead(vec![timed(KeyCode::Char('a'))]);
        split_drain.extend(filter_startup_typeahead(vec![timed(KeyCode::Enter)]));
        normalize_startup_submissions(&mut split_drain);
        assert_eq!(
            split_drain.len(),
            2,
            "text and Enter captured by separate drains still submit together"
        );
        let mut continuation = normalized(vec![
            timed(KeyCode::Char('a')),
            timed(KeyCode::Char('\\')),
            timed(KeyCode::Enter),
            timed(KeyCode::Enter),
        ]);
        assert_eq!(
            continuation.len(),
            4,
            "both Enters reach the real composer, which owns continuation semantics"
        );
        let live_input_started_at = continuation
            .iter()
            .map(|event| event.arrived_at)
            .max()
            .expect("non-empty startup batch")
            + Duration::from_millis(1);
        assert_eq!(
            coalesce_rapid_keys_since(std::mem::take(&mut continuation), live_input_started_at)
                .len(),
            4,
            "startup events bypass paste coalescing"
        );
    }

    #[tokio::test]
    async fn pending_create_uses_auto_selected_before_effect_execution() {
        let mut app = crate::app::app_view::tests::test_app();
        app.default_yolo = true;
        app.current_ui.permission_mode = Some("always-approve".into());
        let (acp_tx, mut acp_rx) = tokio::sync::mpsc::unbounded_channel();
        app.acp_tx = acp_tx;
        let create_effects = dispatch::dispatch(Action::NewSession, &mut app);
        let mode_effects = dispatch::dispatch(
            Action::SetPermissionMode(crate::app::actions::PermissionModeKind::Auto),
            &mut app,
        );
        assert!(mode_effects.iter().any(|effect| matches!(
            effect,
            Effect::PersistPermissionMode {
                canonical: "auto",
                session_id: None,
                ..
            }
        )));
        let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tasks = JoinSet::new();

        assert!(!process_effects(
            create_effects,
            &mut tasks,
            &mut app,
            &progress_tx
        ));

        let request = match acp_rx.recv().await.expect("session/new request") {
            fuigo_acp_lib::AcpAgentMessage::NewSession(args) => args.request,
            other => panic!("expected session/new, got {other:?}"),
        };
        let meta = request.meta.expect("permission metadata");
        assert_eq!(meta.get("yoloMode"), Some(&serde_json::json!(false)));
        assert_eq!(meta.get("autoMode"), Some(&serde_json::json!(true)));
        assert_eq!(app.current_ui.permission_mode.as_deref(), Some("auto"));
        assert!(!app.default_yolo);
    }

    #[test]
    #[serial_test::serial(MEMORY_RELEASE_DEFER)]
    fn welcome_shift_tab_applies_mode_before_session_new_is_sent() {
        for (
            initial_mode,
            initial_yolo,
            expected_mode,
            expected_yolo,
            expected_auto,
            expected_canonical,
        ) in [
            ("always-approve", true, "ask", false, false, "ask"),
            (
                "auto",
                false,
                "always-approve",
                true,
                false,
                "always-approve",
            ),
        ] {
            let mut app = crate::app::app_view::tests::test_app();
            app.default_yolo = initial_yolo;
            app.current_ui.permission_mode = Some(initial_mode.into());
            let event = Event::Key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
            let effects = dispatch_then_forward(
                Action::NewSession,
                &event,
                std::time::Instant::now(),
                PasteProvenance::Terminal,
                &mut app,
            );

            assert!(effects.iter().any(|effect| matches!(
                effect,
                Effect::PersistPermissionMode {
                    canonical,
                    session_id: None,
                    ..
                } if *canonical == expected_canonical
            )));
            let create = effects
                .into_iter()
                .find(|effect| matches!(effect, Effect::CreateSession { .. }))
                .expect("create effect");
            let flags = session_flags_for_effects(&mut app, std::slice::from_ref(&create));
            let meta = flags.to_meta().expect("permission metadata");

            assert_eq!(
                meta.get("yoloMode"),
                Some(&serde_json::json!(expected_yolo))
            );
            assert_eq!(
                meta.get("autoMode"),
                Some(&serde_json::json!(expected_auto))
            );
            assert_eq!(
                app.current_ui.permission_mode.as_deref(),
                Some(expected_mode)
            );
            assert_eq!(app.default_yolo, expected_yolo);
        }
    }

    // Drive the actual collection wait: a frame flushes after the batch starts,
    // but its receipt cannot reach the outer select until this batch returns.
    async fn assert_question_receipt_during_fragment_wait(
        mouse: bool,
        before_flush: bool,
        minimal: bool,
    ) {
        use crate::app::consent::ConsentState;
        use crate::render::draw::{TermWriter, WriterSync, flush_payload_for_test};
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use std::future::Future;
        use std::task::Poll;

        let mut app = crate::app::app_view::tests::test_app();
        app.set_consent_state(ConsentState::Done);
        app.set_trust_state(TrustState::Pending {
            // A relative key is refused before touching the trust store. The
            // resulting trust_error (or Done on an inert dev build) proves the
            // real accept action was dispatched without saving a trust grant.
            workspace: "receipt-order-test".into(),
            upgrade: false,
            painted_at: None,
        });
        let (tx, payloads) = std::sync::mpsc::channel();
        let (sync, mut receipts) = WriterSync::new_for_test();
        let writer = TermWriter::new(tx, sync.clone()).unwrap();
        let mut terminal = fuigo_ratatui_inline::Terminal::with_options(
            ratatui::backend::CrosstermBackend::new(writer),
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 100, 40)),
            },
        )
        .unwrap();
        app.draw(&mut terminal);
        // The minimal renderer is installed by the binary, not this crate's
        // unit tests. Exercise minimal input with the same shared question and
        // writer receipt, without installing a process-global renderer hook.
        if minimal {
            app.screen_mode = crate::app::ScreenMode::Minimal;
        }
        assert!(sync.queued() > 0);
        assert_eq!(sync.written(), 0);
        let answer = if mouse {
            let rect = app.welcome_menu_rects[0];
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rect.x,
                row: rect.y,
                modifiers: KeyModifiers::NONE,
            })
        } else {
            Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
        };
        let (input_tx, mut input_rx) = tokio::sync::mpsc::unbounded_channel();
        let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tasks = JoinSet::new();
        let mut csi_filter = super::super::csi_filter::CsiFragmentFilter::new();
        let mut x10_filter = super::super::x10_filter::X10ReassemblyFilter::new();
        let mut xt_filter = super::super::xt_filter::XtversionFilter::with_armed(true);
        let mut presenter = Presenter::new();
        presenter.in_flight_target = Some(sync.queued());
        let first = TimedInputEvent::now(Event::Key(KeyEvent::new(
            KeyCode::Char('P'),
            KeyModifiers::ALT,
        )));
        let mut batch = Box::pin(drain_and_process(
            first,
            &mut input_rx,
            &mut app,
            &mut tasks,
            &progress_tx,
            &mut csi_filter,
            &mut x10_filter,
            &mut xt_filter,
            test_live_input_start(),
            &mut receipts,
            &mut presenter,
        ));
        // No sleeps: poll through collection to the pending reply-fragment recv.
        std::future::poll_fn(|cx| {
            assert!(matches!(batch.as_mut().poll(cx), Poll::Pending));
            Poll::Ready(())
        })
        .await;
        let early_answer = TimedInputEvent::now(answer.clone());
        for payload in payloads.try_iter() {
            flush_payload_for_test(&payload, &sync).unwrap();
        }
        assert_eq!(sync.written(), sync.queued());
        input_tx
            .send(if before_flush {
                early_answer
            } else {
                TimedInputEvent::now(answer)
            })
            .unwrap();
        // End an incomplete reply without changing the global terminal identity.
        drop(input_tx);
        let result = batch.await.unwrap();
        assert!(!result.should_quit);
        assert_eq!(
            result.handled, 2,
            "prefix and deliberate answer share this batch"
        );
        let accepted = app.trust_error.is_some() || matches!(app.trust_state, TrustState::Done);
        assert_eq!(
            accepted, !before_flush,
            "answer dispatch must depend on arrival versus flush, not receipt servicing order"
        );
        if let TrustState::Pending { painted_at, .. } = app.trust_state {
            assert!(
                painted_at.is_some(),
                "the matching receipt must be applied even to rejected input"
            );
        }
        assert!(
            presenter.in_flight_target.is_none(),
            "the receipt also releases presentation"
        );
        assert!(receipts.is_empty());
    }

    #[tokio::test]
    #[serial_test::serial(MEMORY_RELEASE_DEFER)]
    async fn regression_r4_post_flush_key_during_fragment_wait() {
        assert_question_receipt_during_fragment_wait(false, false, false).await;
    }

    #[tokio::test]
    #[serial_test::serial(MEMORY_RELEASE_DEFER)]
    async fn regression_r4_post_flush_click_during_fragment_wait() {
        assert_question_receipt_during_fragment_wait(true, false, false).await;
    }

    #[tokio::test]
    #[serial_test::serial(MEMORY_RELEASE_DEFER)]
    async fn regression_r4_pre_flush_input_during_fragment_wait() {
        for mouse in [false, true] {
            assert_question_receipt_during_fragment_wait(mouse, true, false).await;
        }
    }

    #[tokio::test]
    #[serial_test::serial(MEMORY_RELEASE_DEFER)]
    async fn regression_r4_minimal_input_during_fragment_wait() {
        for before_flush in [false, true] {
            assert_question_receipt_during_fragment_wait(false, before_flush, true).await;
        }
    }

    #[tokio::test]
    async fn welcome_paste_preserves_create_and_forwarded_prompt() {
        let mut app = crate::app::app_view::tests::test_app();
        let (acp_tx, mut acp_rx) = tokio::sync::mpsc::unbounded_channel();
        app.acp_tx = acp_tx;
        let (input_tx, mut input_rx) = tokio::sync::mpsc::unbounded_channel();
        drop(input_tx);
        let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tasks = JoinSet::new();
        let mut csi_filter = super::super::csi_filter::CsiFragmentFilter::new();
        let mut x10_filter = super::super::x10_filter::X10ReassemblyFilter::new();
        let mut xt_filter = super::super::xt_filter::XtversionFilter::new();

        let result = drain_and_process(
            TimedInputEvent::now(Event::Paste("fix the bug".into())),
            &mut input_rx,
            &mut app,
            &mut tasks,
            &progress_tx,
            &mut csi_filter,
            &mut x10_filter,
            &mut xt_filter,
            // Tests drive live input only: everything arrived after the reader started.
            std::time::Instant::now() - std::time::Duration::from_secs(60),
            &mut tokio::sync::mpsc::unbounded_channel().1,
            &mut Presenter::new(),
        )
        .await
        .unwrap();

        assert!(!result.should_quit);
        assert!(matches!(
            acp_rx.recv().await.expect("session/new request"),
            fuigo_acp_lib::AcpAgentMessage::NewSession(_)
        ));
        assert_eq!(
            app.agents[&crate::app::agent::AgentId(0)].prompt.text(),
            "fix the bug"
        );
    }

    #[tokio::test]
    async fn handled_counts_only_events_processed_before_suspend_break() {
        let mut app = crate::app::app_view::tests::test_app();
        app.pending_editor = Some(
            crate::app::external_editor::PendingEditorRequest::PromptDraft {
                agent_id: crate::app::agent::AgentId(0),
                original_text: "draft".to_owned(),
            },
        );
        let (acp_tx, _acp_rx) = tokio::sync::mpsc::unbounded_channel();
        app.acp_tx = acp_tx;
        let (input_tx, mut input_rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = input_tx.send(press(KeyCode::Char('b')));
        let _ = input_tx.send(press(KeyCode::Char('c')));
        drop(input_tx);
        let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tasks = JoinSet::new();
        let mut csi_filter = super::super::csi_filter::CsiFragmentFilter::new();
        let mut x10_filter = super::super::x10_filter::X10ReassemblyFilter::new();
        let mut xt_filter = super::super::xt_filter::XtversionFilter::new();

        let result = drain_and_process(
            press(KeyCode::Char('a')),
            &mut input_rx,
            &mut app,
            &mut tasks,
            &progress_tx,
            &mut csi_filter,
            &mut x10_filter,
            &mut xt_filter,
            // Tests drive live input only: everything arrived after the reader started.
            std::time::Instant::now() - std::time::Duration::from_secs(60),
            &mut tokio::sync::mpsc::unbounded_channel().1,
            &mut Presenter::new(),
        )
        .await
        .unwrap();

        assert!(
            !result.should_quit,
            "the armed suspend breaks the batch, it does not quit"
        );
        assert_eq!(
            result.handled, 1,
            "only the first event ran before the suspend break; the two-event tail is unhandled"
        );
    }

    #[test]
    fn take_load_restore_code_is_oneshot_on_matching_session_only() {
        use crate::app::actions::Effect;
        use crate::app::agent::AgentId;
        let mut app = crate::app::app_view::tests::test_app();
        app.restore_code = None;
        app.suppress_code_restore_once = Some("child".into());
        let other_load = Effect::LoadSession {
            agent_id: AgentId(0),
            session_id: "other".into(),
            session_cwd: None,
            chat_kind: false,
            attempt: 0,
        };
        assert_eq!(
            take_load_restore_code(&mut app, std::slice::from_ref(&other_load)),
            None
        );
        assert_eq!(app.suppress_code_restore_once.as_deref(), Some("child"));
        let wt = Effect::CreateWorktreeSession {
            agent_id: AgentId(0),
            load_session_id: Some("child".into()),
            label: None,
            git_ref: None,
            model_id: None,
            permission_mode_override: None,
            at_turn: None,
            preferred_session_id: None,
            chat_kind: false,
        };
        assert_eq!(
            take_load_restore_code(&mut app, std::slice::from_ref(&wt)),
            Some(false)
        );
        assert_eq!(
            app.suppress_code_restore_once.as_deref(),
            Some("child"),
            "worktree resume peeks suppress without consuming"
        );

        let load = Effect::LoadSession {
            agent_id: AgentId(0),
            session_id: "child".into(),
            session_cwd: None,
            chat_kind: false,
            attempt: 0,
        };
        assert_eq!(
            take_load_restore_code(&mut app, std::slice::from_ref(&load)),
            Some(false)
        );
        assert!(app.suppress_code_restore_once.is_none());
        app.restore_code = Some(true);
        assert_eq!(
            take_load_restore_code(&mut app, std::slice::from_ref(&load)),
            Some(true),
            "later loads must use app.restore_code, not sticky false"
        );
    }

    #[test]
    fn tty_suspend_arm_stops_same_batch_before_later_ownership_changes() {
        let mut app = crate::app::app_view::tests::test_app();
        assert!(!tty_suspend_armed(&app));
        app.pending_editor = Some(
            crate::app::external_editor::PendingEditorRequest::PromptDraft {
                agent_id: crate::app::agent::AgentId(0),
                original_text: "draft".to_owned(),
            },
        );
        assert!(tty_suspend_armed(&app));
    }

    // ── is_voice_chord ───────────────────────────────────────────────────

    #[test]
    fn is_voice_chord_press_exact_release_keycode() {
        use KeyEventKind::{Press, Release};
        let hit = |code, mods, kind| {
            is_voice_chord(&KeyEvent {
                code,
                modifiers: mods,
                kind,
                state: KeyEventState::NONE,
            })
        };
        let (sp, f8, ctrl, none) = (
            KeyCode::Char(' '),
            KeyCode::F(8),
            KeyModifiers::CONTROL,
            KeyModifiers::NONE,
        );
        // Press: exact chord only; stray mods / bare Space don't fire
        assert!(hit(sp, ctrl, Press) && hit(f8, none, Press));
        assert!(!hit(sp, ctrl | KeyModifiers::ALT, Press));
        assert!(!hit(f8, KeyModifiers::SHIFT, Press) && !hit(sp, none, Press));
        // Release: key alone; a bare Space release (Ctrl lifted first) matches so hold-to-talk can still stop. Non-chord keys don't.
        assert!(hit(sp, none, Release) && hit(f8, none, Release));
        assert!(!hit(KeyCode::Char('a'), none, Release));
    }

    // ── voice_chord_action ───────────────────────────────────────────────

    #[test]
    fn voice_chord_action_cases() {
        use crate::app::actions::Action;
        // (hold_mode, releases_reported, kind, listening, hold_owned) -> action tag
        // The toggle-stop case is a past regression
        let press = KeyEventKind::Press;
        let release = KeyEventKind::Release;
        let tag = |a: Option<Action>| match a {
            Some(Action::EnableVoiceMode) => "start",
            Some(Action::VoiceStop) => "stop",
            Some(Action::VoiceToggle) => "toggle",
            None => "none",
            _ => "other",
        };
        let cases = [
            // Hold mode with reported releases: press while idle starts; release stops
            // A press on a hold-owned session waits; a press on a non-hold (/voice/toggle) session toggles off
            ((true, true, press, false, false), "start"),
            ((true, true, release, true, true), "stop"),
            ((true, true, press, true, true), "none"),
            ((true, true, press, true, false), "toggle"),
            // Non-hold (toggle mode or no reported releases): press toggles,
            // release noops.
            ((false, false, press, false, false), "toggle"),
            ((false, false, release, true, false), "none"),
            ((true, false, release, true, false), "none"),
        ];
        for ((hold, releases, kind, listening, owned), want) in cases {
            assert_eq!(
                tag(voice_chord_action(hold, releases, kind, listening, owned)),
                want,
                "voice_chord_action({hold},{releases},{kind:?},{listening},{owned})"
            );
        }
    }

    /// Hold-owned events are claimed even with the setting off (a dropped release would wedge the mic open, a past regression).
    /// Otherwise presses honor the setting and bare releases are never claimed.
    #[test]
    fn voice_chord_claims_event_cases() {
        let press = KeyEventKind::Press;
        let repeat = KeyEventKind::Repeat;
        let release = KeyEventKind::Release;
        // (kind, keybind_enabled, hold_owned) -> claimed
        let cases = [
            // Hold-owned: everything claimed, setting on or off.
            ((release, false, true), true),
            ((release, true, true), true),
            ((press, false, true), true),
            ((repeat, false, true), true),
            // No hold: press/repeat follow the setting.
            ((press, true, false), true),
            ((press, false, false), false),
            ((repeat, true, false), true),
            ((repeat, false, false), false),
            // No hold: a bare release is never ours (normal typing).
            ((release, true, false), false),
            ((release, false, false), false),
        ];
        for ((kind, enabled, owned), want) in cases {
            assert_eq!(
                voice_chord_claims_event(kind, enabled, owned),
                want,
                "voice_chord_claims_event({kind:?},{enabled},{owned})"
            );
        }
    }

    // ── plan_reconnect_load ──────────────────────────────────────────────

    #[test]
    fn plan_reconnect_load_requires_session_id() {
        let agent = crate::test_util::make_agent_view(None, "/work/project");
        assert!(plan_reconnect_load(&agent, std::path::Path::new("/pager/cwd")).is_none());
    }

    /// 75.B4: a resumed session's recorded folder, when it exists, is the folder the trust question is about.
    #[test]
    fn the_trust_question_is_about_the_resumed_sessions_folder() {
        let launch = tempfile::tempdir().unwrap();
        let recorded = tempfile::tempdir().unwrap();
        let (l, r) = (launch.path(), recorded.path());
        assert_eq!(
            trust_question_cwd(l, Some(r)),
            r,
            "resume: the session's folder"
        );
        assert_eq!(
            trust_question_cwd(l, None),
            l,
            "no resume: the launch folder"
        );
        assert_eq!(trust_question_cwd(l, Some(std::path::Path::new(""))), l);
        assert_eq!(
            trust_question_cwd(l, Some(&r.join("gone"))),
            l,
            "a recorded folder that no longer exists falls back to the launch folder"
        );
    }

    /// The session's own cwd keys its on-disk storage; the pager cwd is only a fallback for agents without one.
    #[test]
    fn plan_reconnect_load_prefers_session_cwd_over_fallback() {
        let agent = crate::test_util::make_agent_view(Some("sess-1"), "/work/worktree-a");
        let plan = plan_reconnect_load(&agent, std::path::Path::new("/pager/cwd")).unwrap();
        assert_eq!(plan.session_id.0.as_ref(), "sess-1");
        assert_eq!(plan.cwd, std::path::PathBuf::from("/work/worktree-a"));

        let agent = crate::test_util::make_agent_view(Some("sess-1"), "");
        let plan = plan_reconnect_load(&agent, std::path::Path::new("/pager/cwd")).unwrap();
        assert_eq!(plan.cwd, std::path::PathBuf::from("/pager/cwd"));
    }

    /// The reconnect cursor rides `_meta.cursor` when known; yolo mode always rides `_meta.yoloMode`.
    /// Auto rides `_meta.autoMode` per-agent.
    #[test]
    fn plan_reconnect_load_meta_carries_cursor_and_yolo() {
        let mut agent = crate::test_util::make_agent_view(Some("sess-1"), "/work");
        let plan = plan_reconnect_load(&agent, std::path::Path::new("/pager/cwd")).unwrap();
        assert_eq!(plan.meta["yoloMode"], serde_json::json!(false));
        assert!(
            plan.meta.get("cursor").is_none(),
            "no cursor key before any event was applied"
        );
        // autoMode is always set explicitly (false when not in auto) so the leader's capability injection can't re-enable Auto on reconnect
        assert_eq!(plan.meta["autoMode"], serde_json::json!(false));

        agent.last_seen_event_id = Some("sess-1-42".into());
        agent.session.yolo_mode = true;
        let plan = plan_reconnect_load(&agent, std::path::Path::new("/pager/cwd")).unwrap();
        assert_eq!(plan.meta["yoloMode"], serde_json::json!(true));
        assert_eq!(plan.meta["cursor"], serde_json::json!("sess-1-42"));
    }

    #[test]
    fn plan_reconnect_load_meta_carries_auto_mode_from_session() {
        // Auto rides `_meta.autoMode`, derived from THIS agent's own `auto_mode` (per-agent, symmetric with yolo), not the global UI mirror
        let mut agent = crate::test_util::make_agent_view(Some("sess-1"), "/work");
        agent.session.auto_mode = true;
        let plan = plan_reconnect_load(&agent, std::path::Path::new("/pager/cwd")).unwrap();
        assert_eq!(plan.meta["yoloMode"], serde_json::json!(false));
        assert_eq!(plan.meta["autoMode"], serde_json::json!(true));

        // Yolo wins: autoMode is explicitly false even if the session is in auto.
        let mut agent = crate::test_util::make_agent_view(Some("sess-1"), "/work");
        agent.session.auto_mode = true;
        agent.session.yolo_mode = true;
        let plan = plan_reconnect_load(&agent, std::path::Path::new("/pager/cwd")).unwrap();
        assert_eq!(plan.meta["yoloMode"], serde_json::json!(true));
        assert_eq!(plan.meta["autoMode"], serde_json::json!(false));
    }

    /// A reconnect drops the result of a resume still in flight (its attempt is now stale), so the
    /// reconnect load asks the shell for the session's mode again; a tab whose resume already applied the report does not.
    #[test]
    fn reconnect_after_a_lost_restoring_load_asks_for_the_mode_again() {
        use crate::app::actions::PermissionModeKind as K;
        let mut app = crate::app::app_view::tests::test_app();
        dispatch::dispatch(
            Action::LoadSession("sess-lost".into(), None, false),
            &mut app,
        );
        let ActiveView::Agent(id) = app.active_view else {
            panic!("the resume opens a tab")
        };
        let plan =
            plan_reconnect_load(&app.agents[&id], std::path::Path::new("/pager/cwd")).unwrap();
        assert_eq!(
            plan.meta["fuigo/restorePermissionMode"],
            serde_json::json!(true),
            "the resume's report is still owed, so the reconnect load asks again"
        );
        dispatch::dispatch(
            Action::TaskComplete(TaskResult::SessionLoaded {
                attempt: 0,
                agent_id: id,
                session_id: acp::SessionId::new("sess-lost"),
                models: None,
                code_restored: false,
                restore_summary: None,
                restore_degree: None,
                running_prompt_id: None,
                scheduler_background_loops: None,
                restored_permission_mode: Some(K::Ask),
                plan_review_restoring: false,
            }),
            &mut app,
        );
        let plan =
            plan_reconnect_load(&app.agents[&id], std::path::Path::new("/pager/cwd")).unwrap();
        assert!(
            plan.meta.get("fuigo/restorePermissionMode").is_none(),
            "an applied report is not asked again (no repeat notice)"
        );
    }

    /// Multi-agent reconnect must seed each tab's `autoMode` from ITS OWN session, not a shared global mirror.
    /// An active Auto tab and a background Ask tab reconnect with `autoMode:true` and `autoMode:false` respectively.
    #[test]
    fn plan_reconnect_load_multi_agent_uses_per_agent_auto() {
        let mut active = crate::test_util::make_agent_view(Some("sess-active"), "/work");
        active.session.auto_mode = true;
        let background = crate::test_util::make_agent_view(Some("sess-bg"), "/work");
        // background.session.auto_mode stays false (Ask).

        let active_plan = plan_reconnect_load(&active, std::path::Path::new("/pager/cwd")).unwrap();
        let background_plan =
            plan_reconnect_load(&background, std::path::Path::new("/pager/cwd")).unwrap();

        assert_eq!(active_plan.meta["autoMode"], serde_json::json!(true));
        assert_eq!(
            background_plan.meta["autoMode"],
            serde_json::json!(false),
            "background Ask tab must reconnect with autoMode:false regardless of the active tab"
        );
    }

    #[test]
    fn reconnect_restores_dashboard_peek_before_replacing_scrollback() {
        use crate::scrollback::block::RenderBlock;
        use crate::views::dashboard::{DashboardRowId, DashboardState};
        use indexmap::IndexMap;

        let id = super::super::agent::AgentId(0);
        let mut agent = crate::test_util::make_agent_view(Some("sess-1"), "/work");
        agent
            .scrollback
            .push_block(RenderBlock::user_prompt("before reconnect"));
        agent.scrollback.prepare_layout(80, 24);
        agent.scrollback.set_selected(Some(0));
        agent.scrollback.set_scroll_offset(0);
        let mut agents = IndexMap::new();
        agents.insert(id, agent);
        let mut dashboard = Some(DashboardState::new());
        dashboard
            .as_mut()
            .unwrap()
            .begin_peek_viewport(DashboardRowId::TopLevel(id), &mut agents);
        assert!(dashboard.as_ref().unwrap().peek_viewport.is_some());
        assert!(agents[&id].scrollback.is_follow_mode());

        restore_dashboard_peek_before_reload(&mut dashboard, &mut agents);

        assert!(dashboard.as_ref().unwrap().peek_viewport.is_none());
        assert_eq!(agents[&id].scrollback.selected(), Some(0));
        assert!(!agents[&id].scrollback.is_follow_mode());
    }

    fn r404_btw_reconnect_during_resume(initial_load_finished: bool) {
        use crate::app::actions::Effect;
        let mut app = crate::app::app_view::tests::test_app();
        dispatch::dispatch(Action::LoadSession("other".into(), None, false), &mut app);
        let ActiveView::Agent(other) = app.active_view else {
            panic!("other tab")
        };
        dispatch::dispatch(Action::LoadSession("side".into(), None, false), &mut app);
        let ActiveView::Agent(id) = app.active_view else {
            panic!("side tab")
        };
        assert_ne!(id, other);
        let attempt = app.agents[&id].load_attempt;
        assert!(
            dispatch::dispatch(Action::SendPrompt("/btw held question".into()), &mut app)
                .is_empty()
        );
        let initial_done = || {
            Action::TaskComplete(TaskResult::SessionLoaded {
                attempt,
                agent_id: id,
                session_id: acp::SessionId::new("side"),
                models: None,
                code_restored: false,
                restore_summary: None,
                restore_degree: None,
                running_prompt_id: None,
                scheduler_background_loops: None,
                restored_permission_mode: None,
                plan_review_restoring: false,
            })
        };
        let initial = if initial_load_finished {
            dispatch::dispatch(initial_done(), &mut app)
        } else {
            vec![]
        };
        let history_done = |effects: &[Effect]| {
            let epochs: Vec<_> = effects
                .iter()
                .filter_map(|effect| match effect {
                    Effect::FetchBtwHistory {
                        agent_id,
                        binding_epoch,
                        ..
                    } if *agent_id == id => Some(*binding_epoch),
                    _ => None,
                })
                .collect();
            assert_eq!(
                epochs.len(),
                1,
                "the reloaded agent must fetch history exactly once"
            );
            Action::TaskComplete(TaskResult::BtwHistoryLoaded {
                agent_id: id,
                binding_epoch: epochs[0],
                result: Ok(Default::default()),
            })
        };
        app.agents.get_mut(&id).unwrap().begin_session_reload(7);
        app.reconnect_pending = true;
        dispatch::switch_to_agent(&mut app, other, dispatch::SwitchCause::Load);
        let result = initial_load_finished.then(|| history_done(&initial));
        assert!(
            result
                .as_ref()
                .is_none_or(|_| app.agents[&id].session.pending_prompts.len() == 1)
        );
        if let Some(result) = result {
            assert!(dispatch::dispatch(result, &mut app).is_empty());
        }
        let mut effects = finish_reconnect(
            &mut app,
            7,
            &[id],
            ReinitOutcome {
                init_ok: true,
                loads: vec![AgentLoadOutcome {
                    agent_id: id,
                    success: true,
                    running_prompt_id: None,
                    scheduler_background_loops: None,
                    reported_permission_mode: None,
                    plan_review_restoring: false,
                    reload_owed: false,
                }],
            },
        );
        effects.append(&mut app.pending_effects);
        if !initial_load_finished {
            assert!(dispatch::dispatch(initial_done(), &mut app).is_empty());
            let snapshot = history_done(&effects);
            assert!(
                !effects
                    .iter()
                    .any(|effect| matches!(effect, Effect::SendBtw { .. }))
            );
            effects.extend(dispatch::dispatch(snapshot, &mut app));
            let duplicate = history_done(&effects);
            effects.extend(dispatch::dispatch(duplicate, &mut app));
        }
        let sent: Vec<_> = effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::SendBtw {
                    agent_id, question, ..
                } => Some((*agent_id, question.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            sent,
            [(id, "held question")],
            "the background agent releases its held question exactly once"
        );
        assert!(app.agents[&id].session.pending_prompts.is_empty());
    }

    /// A reconnect reload whose response says the shell re-parks a plan review holds the queue like a first load: the
    /// reconnect's own drain sends nothing until the review arrives or the shell says none will.
    #[test]
    fn a_reconnect_that_restores_a_plan_review_holds_the_queue() {
        use crate::app::actions::Effect;
        for (restoring, cue_first) in [(false, false), (true, false), (true, true)] {
            let mut app = crate::app::app_view::tests::test_app();
            dispatch::dispatch(Action::LoadSession("side".into(), None, false), &mut app);
            let ActiveView::Agent(id) = app.active_view else {
                panic!("side tab")
            };
            let attempt = app.agents[&id].load_attempt;
            dispatch::dispatch(
                Action::TaskComplete(TaskResult::SessionLoaded {
                    attempt,
                    agent_id: id,
                    session_id: acp::SessionId::new("side"),
                    models: None,
                    code_restored: false,
                    restore_summary: None,
                    restore_degree: None,
                    running_prompt_id: None,
                    scheduler_background_loops: None,
                    restored_permission_mode: None,
                    plan_review_restoring: false,
                }),
                &mut app,
            );
            app.agents
                .get_mut(&id)
                .unwrap()
                .session
                .enqueue_prompt("after the plan".into());
            app.agents.get_mut(&id).unwrap().begin_session_reload(7);
            app.reconnect_pending = true;
            if cue_first {
                // The shell's `PlanReviewEnded` handled before the reload result: no review is coming, so no hold.
                let notif = fuigo_shell::extensions::notification::SessionNotification {
                    session_id: acp::SessionId::new("side"),
                    update: fuigo_shell::extensions::notification::SessionUpdate::PlanReviewEnded,
                    meta: None,
                };
                let raw = serde_json::value::to_raw_value(&notif).unwrap();
                let (tx, _rx) = tokio::sync::oneshot::channel();
                crate::app::acp_handler::handle(
                    fuigo_acp_lib::AcpClientMessage::ExtNotification(fuigo_acp_lib::AcpArgs {
                        request: acp::ExtNotification::new(
                            "fuigo/session_notification",
                            std::sync::Arc::from(raw),
                        ),
                        response_tx: tx,
                    }),
                    &mut app,
                );
            }
            let mut effects = finish_reconnect(
                &mut app,
                7,
                &[id],
                ReinitOutcome {
                    init_ok: true,
                    loads: vec![AgentLoadOutcome {
                        agent_id: id,
                        success: true,
                        running_prompt_id: None,
                        scheduler_background_loops: None,
                        reported_permission_mode: None,
                        plan_review_restoring: restoring,
                        reload_owed: false,
                    }],
                },
            );
            effects.append(&mut app.pending_effects);
            let sent = effects
                .iter()
                .filter(|e| matches!(e, Effect::SendPrompt { text, .. } if text.text == "after the plan"))
                .count();
            let held = restoring && !cue_first;
            assert_eq!(
                sent,
                usize::from(!held),
                "restoring {restoring} cue first {cue_first}: {effects:?}"
            );
            assert_eq!(app.agents[&id].plan_review_restoring, held);
        }
    }

    /// A reconnect or a load while the plan turn of a restored review's decision runs
    /// (the load names `plan-resume-*` as running; this pane does not adopt it) keeps the queued row behind that turn:
    /// the load's own drain sends nothing, so nothing is sent over the plan turn. Its end sends the row once. Also when
    /// the decision was made elsewhere and this pane never saw it. A plan turn whose end this load already replayed (the
    /// load result's running id is older than that end) re-arms nothing: the load's drain sends the row.
    #[test]
    fn a_reload_during_the_plan_turn_keeps_the_row_behind_it() {
        use crate::app::actions::Effect;
        let plan_turn_end = |app: &mut AppView, is_replay: bool| {
            let notif = fuigo_shell::extensions::notification::SessionNotification {
                session_id: acp::SessionId::new("side"),
                update: fuigo_shell::extensions::notification::SessionUpdate::TurnCompleted {
                    prompt_id: "plan-resume-1".into(),
                    stop_reason: "end_turn".into(),
                    agent_result: None,
                    error_kind: None,
                    usage: None,
                    elapsed_ms: None,
                    verdicts: None,
                },
                meta: Some(serde_json::json!({ "isReplay": is_replay })),
            };
            let raw = serde_json::value::to_raw_value(&notif).unwrap();
            let (tx, _rx) = tokio::sync::oneshot::channel();
            crate::app::acp_handler::handle(
                fuigo_acp_lib::AcpClientMessage::ExtNotification(fuigo_acp_lib::AcpArgs {
                    request: acp::ExtNotification::new(
                        "fuigo/session/update",
                        std::sync::Arc::from(raw),
                    ),
                    response_tx: tx,
                }),
                app,
            );
        };
        for (reconnect, decided_here, terminal_first) in [
            (true, true, false),
            (true, false, false),
            (false, true, false),
            (false, false, false),
            (true, true, true),
            (false, true, true),
        ] {
            let case = format!(
                "reconnect {reconnect} decided here {decided_here} terminal first {terminal_first}"
            );
            let mut app = crate::app::app_view::tests::test_app();
            dispatch::dispatch(Action::LoadSession("side".into(), None, false), &mut app);
            let ActiveView::Agent(id) = app.active_view else {
                panic!("side tab")
            };
            let load = |app: &mut AppView, running_prompt_id: Option<String>| {
                let attempt = app.agents[&id].load_attempt;
                dispatch::dispatch(
                    Action::TaskComplete(TaskResult::SessionLoaded {
                        attempt,
                        agent_id: id,
                        session_id: acp::SessionId::new("side"),
                        models: None,
                        code_restored: false,
                        restore_summary: None,
                        restore_degree: None,
                        running_prompt_id,
                        scheduler_background_loops: None,
                        restored_permission_mode: None,
                        plan_review_restoring: false,
                    }),
                    app,
                )
            };
            load(&mut app, None);
            let agent = app.agents.get_mut(&id).unwrap();
            agent.session.enqueue_prompt("after the plan".into());
            // Approve here sets the hold from the key press; a decision made on another client did not reach this pane.
            agent.plan_resume_pending = decided_here;
            let running = Some("plan-resume-1".to_owned());
            let mut effects = if reconnect {
                app.agents.get_mut(&id).unwrap().begin_session_reload(7);
                app.reconnect_pending = true;
                if terminal_first {
                    plan_turn_end(&mut app, true);
                }
                finish_reconnect(
                    &mut app,
                    7,
                    &[id],
                    ReinitOutcome {
                        init_ok: true,
                        loads: vec![AgentLoadOutcome {
                            agent_id: id,
                            success: true,
                            running_prompt_id: running,
                            scheduler_background_loops: None,
                            reported_permission_mode: None,
                            plan_review_restoring: false,
                            reload_owed: false,
                        }],
                    },
                )
            } else {
                let agent = app.agents.get_mut(&id).unwrap();
                agent.begin_load_attempt();
                if terminal_first {
                    agent.begin_replay_window();
                    plan_turn_end(&mut app, true);
                }
                load(&mut app, running)
            };
            effects.append(&mut app.pending_effects);
            effects.extend(dispatch::dispatch(Action::DrainQueue, &mut app));
            let sends = |effects: &[Effect]| {
                effects
                    .iter()
                    .filter(|e| matches!(e, Effect::SendPrompt { text, .. } if text.text == "after the plan"))
                    .count()
            };
            if terminal_first {
                assert_eq!(
                    sends(&effects),
                    1,
                    "{case}: a hold nothing clears: {effects:?}"
                );
                assert!(!app.agents[&id].plan_resume_pending, "{case}");
                continue;
            }
            assert_eq!(
                sends(&effects),
                0,
                "{case}: sent over the running plan turn: {effects:?}"
            );
            assert!(
                !effects
                    .iter()
                    .any(|e| matches!(e, Effect::CancelTurn { .. })),
                "{case}: {effects:?}"
            );
            assert_eq!(app.agents[&id].session.queue_len(), 1, "{case}");
            plan_turn_end(&mut app, false);
            let effects: Vec<Effect> = app.pending_effects.drain(..).collect();
            assert_eq!(
                sends(&effects),
                1,
                "{case}: the plan turn ended: {effects:?}"
            );
            assert_eq!(
                sends(&dispatch::dispatch(Action::DrainQueue, &mut app)),
                0,
                "{case}: sent twice"
            );
        }
    }

    #[test]
    fn r404_btw_reconnect_releases_history_completed_on_a_background_agent() {
        r404_btw_reconnect_during_resume(true);
    }

    #[test]
    fn r404_btw_reconnect_replaces_first_load_and_fetches_history() {
        r404_btw_reconnect_during_resume(false);
    }

    /// The bridge fails a lost history request BEFORE the status change, so the failure is handled with
    /// `reconnect_pending` still false. The question stays held, the reconnect asks once more, and only that answer releases it.
    #[test]
    fn r415_btw_history_lost_before_the_status_change_waits_for_the_reconnect() {
        use crate::app::actions::Effect;
        let mut app = crate::app::app_view::tests::test_app();
        dispatch::dispatch(Action::LoadSession("other".into(), None, false), &mut app);
        let ActiveView::Agent(other) = app.active_view else {
            panic!("other tab")
        };
        dispatch::dispatch(Action::LoadSession("side".into(), None, false), &mut app);
        let ActiveView::Agent(id) = app.active_view else {
            panic!("side tab")
        };
        let attempt = app.agents[&id].load_attempt;
        assert!(
            dispatch::dispatch(Action::SendPrompt("/btw held question".into()), &mut app)
                .is_empty()
        );
        let initial = dispatch::dispatch(
            Action::TaskComplete(TaskResult::SessionLoaded {
                attempt,
                agent_id: id,
                session_id: acp::SessionId::new("side"),
                models: None,
                code_restored: false,
                restore_summary: None,
                restore_degree: None,
                running_prompt_id: None,
                scheduler_background_loops: None,
                restored_permission_mode: None,
                plan_review_restoring: false,
            }),
            &mut app,
        );
        let fetch_epochs = |effects: &[Effect]| -> Vec<u32> {
            effects
                .iter()
                .filter_map(|effect| match effect {
                    Effect::FetchBtwHistory {
                        agent_id,
                        binding_epoch,
                        ..
                    } if *agent_id == id => Some(*binding_epoch),
                    _ => None,
                })
                .collect()
        };
        let sends = |effects: &[Effect]| {
            effects
                .iter()
                .filter(|effect| matches!(effect, Effect::SendBtw { .. }))
                .count()
        };
        let first = fetch_epochs(&initial);
        assert_eq!(first.len(), 1);
        assert!(!app.reconnect_pending);
        let failed = dispatch::dispatch(
            Action::TaskComplete(TaskResult::BtwHistoryLoaded {
                agent_id: id,
                binding_epoch: first[0],
                result: Err(crate::acp::leader_bridge::LOST_REQUEST_ERROR_MESSAGE.into()),
            }),
            &mut app,
        );
        assert_eq!(sends(&failed), 0, "no send into the dead connection");
        assert_eq!(app.agents[&id].session.pending_prompts.len(), 1);

        app.agents.get_mut(&id).unwrap().begin_session_reload(7);
        app.reconnect_pending = true;
        dispatch::switch_to_agent(&mut app, other, dispatch::SwitchCause::Load);
        let mut effects = finish_reconnect(
            &mut app,
            7,
            &[id],
            ReinitOutcome {
                init_ok: true,
                loads: vec![AgentLoadOutcome {
                    agent_id: id,
                    success: true,
                    running_prompt_id: None,
                    scheduler_background_loops: None,
                    reported_permission_mode: None,
                    plan_review_restoring: false,
                    reload_owed: false,
                }],
            },
        );
        effects.append(&mut app.pending_effects);
        let again = fetch_epochs(&effects);
        assert_eq!(again.len(), 1, "the new connection asks exactly once");
        assert_eq!(sends(&effects), 0);
        assert_eq!(app.agents[&id].session.pending_prompts.len(), 1);
        let released = dispatch::dispatch(
            Action::TaskComplete(TaskResult::BtwHistoryLoaded {
                agent_id: id,
                binding_epoch: again[0],
                result: Ok(Default::default()),
            }),
            &mut app,
        );
        assert_eq!(sends(&released), 1);
        assert!(app.agents[&id].session.pending_prompts.is_empty());
    }

    /// A folder-trust grant made while the connection was down is owed to the reloaded session: the reconnect load's
    /// answer says so, and the reload is taken up as after a first load.
    #[test]
    fn a_reconnect_load_that_owes_a_folder_trust_reload_takes_it_up() {
        let mut app = crate::app::app_view::tests::test_app();
        dispatch::dispatch(Action::LoadSession("sess-1".into(), None, false), &mut app);
        let ActiveView::Agent(id) = app.active_view else {
            panic!("tab")
        };
        assert!(
            app.agents[&id].session.session_id.is_some(),
            "premise: the tab shows its session"
        );
        app.agents.get_mut(&id).unwrap().begin_session_reload(7);
        app.reconnect_pending = true;
        let _ = finish_reconnect(
            &mut app,
            7,
            &[id],
            ReinitOutcome {
                init_ok: true,
                loads: vec![AgentLoadOutcome {
                    agent_id: id,
                    success: true,
                    running_prompt_id: None,
                    scheduler_background_loops: None,
                    reported_permission_mode: None,
                    plan_review_restoring: false,
                    reload_owed: true,
                }],
            },
        );
        assert!(
            app.agents[&id].folder_trust_reload.is_some(),
            "the reload the grant owes is taken up"
        );
        // The session is idle, so the reload starts now: its close request is sent.
        assert!(
            app.pending_effects.iter().any(|e| matches!(
                e,
                crate::app::actions::Effect::FolderTrustClose { agent_id, .. } if *agent_id == id
            )),
            "the owed reload sends its close request"
        );
    }

    // ── reconnect_restore_outcome ────────────────────────────────────────

    #[tokio::test(start_paused = true)]
    async fn a_stalled_tab_does_not_hold_a_reloaded_tabs_live_rows() {
        use crate::app::agent::AgentId;
        let mut app = crate::app::app_view::tests::test_app();
        let dir = tempfile::tempdir().unwrap();
        let (slow, ready) = (AgentId(0), AgentId(1));
        let mut plans = Vec::new();
        for (id, name) in [(slow, "slow"), (ready, "ready")] {
            let mut agent =
                crate::test_util::make_agent_view(Some(name), dir.path().to_str().unwrap());
            agent.session.id = id;
            agent.session.yolo_mode = true;
            agent.session.enqueue_prompt(name.into());
            plans.push((id, plan_reconnect_load(&agent, dir.path()).unwrap(), None));
            agent.begin_session_reload(1);
            app.agents.insert(id, agent);
        }
        app.active_view = ActiveView::Agent(ready);
        app.reconnect_pending = true;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (progress, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let reload = reload_reconnected_tabs(
            plans,
            tx,
            Instant::now() + Duration::from_secs(90),
            &progress,
        );
        let leader = async {
            let mut stalled = None;
            while let Some(fuigo_acp_lib::AcpAgentMessage::LoadSession(args)) = rx.recv().await {
                if args.request.session_id.0.as_ref() == "slow" {
                    stalled = Some(args.response_tx);
                } else {
                    let meta = serde_json::json!({ "fuigo/restorePermissionMode": "ask" });
                    let reply = acp::LoadSessionResponse::new().meta(meta.as_object().cloned());
                    args.response_tx.send(Ok(reply)).unwrap();
                }
            }
            assert!(stalled.is_some());
        };
        let update = |text, buffered| {
            let params = serde_json::json!({
                "sessionId": "ready",
                "update": { "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": text } },
            });
            if buffered {
                let line = serde_json::json!({ "method": "session/update", "params": params });
                fuigo_acp_lib::AcpArgs {
                    request: acp::ExtNotification::new(
                        crate::acp::leader_bridge::BUFFERED_LOAD_UPDATE,
                        serde_json::value::to_raw_value(&line).unwrap().into(),
                    ),
                    response_tx: tokio::sync::oneshot::channel().0,
                }
                .into()
            } else {
                fuigo_acp_lib::AcpArgs {
                    request: serde_json::from_value::<acp::SessionNotification>(params).unwrap(),
                    response_tx: tokio::sync::oneshot::channel().0,
                }
                .into()
            }
        };
        let ready_tab = async {
            acp_handler::handle(update("buffered ", true), &mut app);
            assert_eq!(app.agents[&ready].buffered_load_updates.len(), 1);
            let Some(ReconnectProgress::Loaded(load)) = progress_rx.recv().await else {
                panic!("expected the ready tab's load");
            };
            assert_eq!(load.agent_id, ready);
            finish_reconnect_tab(&mut app, 1, load);
            assert!(!app.agents[&ready].session.loading_replay);
            assert!(app.agents[&slow].session.loading_replay);
            assert!(app.agents[&ready].buffered_load_updates.is_empty());
            acp_handler::handle(update("live", false), &mut app);
            let scrollback = &app.agents[&ready].scrollback;
            let answer: String = (0..scrollback.len())
                .filter_map(|index| match &scrollback.entry(index)?.block {
                    crate::scrollback::block::RenderBlock::AgentMessage(block) => {
                        Some(block.text())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(answer, "buffered live");
            assert!(app.agents[&ready].buffered_load_updates.is_empty());
        };
        let (loads, (), ()) = tokio::join!(reload, leader, ready_tab);
        let effects = finish_reconnect(
            &mut app,
            1,
            &[slow, ready],
            ReinitOutcome {
                init_ok: true,
                loads,
            },
        );
        assert!(app.agents[&slow].load_failed);
        assert!(!app.agents[&ready].session.is_yolo());
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::SendPrompt { text, .. } if text.text == "ready"))
        );
    }

    /// The regression guard: one background tab fails, the active tab succeeds.
    /// The whole-reconnect flag goes false (toast says "failed"), but the active tab's OWN drain must still fire.
    /// A failed background tab must not strand prompts queued on the healthy active tab.
    #[test]
    fn reconnect_drain_gates_on_active_agent_not_all_agents() {
        use super::super::agent::AgentId;
        let active = AgentId(0);
        let background = AgentId(1);
        let mut loads = std::collections::HashMap::new();
        loads.insert(active, true);
        loads.insert(background, false);
        let pending = vec![active, background];

        let (all_restored, active_restored) = reconnect_restore_outcome(
            true,
            &pending,
            |id| loads.get(id).copied().unwrap_or(false),
            Some(active),
        );
        assert!(
            !all_restored,
            "a failed background tab keeps the whole-reconnect flag false (toast)"
        );
        assert!(
            active_restored,
            "the active tab's own success still drains its queue"
        );
    }

    /// The active tab's OWN reload failed: its drain stays suppressed even though a background tab succeeded.
    #[test]
    fn reconnect_drain_blocked_when_active_agent_failed() {
        use super::super::agent::AgentId;
        let active = AgentId(0);
        let background = AgentId(1);
        let mut loads = std::collections::HashMap::new();
        loads.insert(active, false);
        loads.insert(background, true);
        let pending = vec![active, background];

        let (all_restored, active_restored) = reconnect_restore_outcome(
            true,
            &pending,
            |id| loads.get(id).copied().unwrap_or(false),
            Some(active),
        );
        assert!(!all_restored);
        assert!(
            !active_restored,
            "the active tab's own failure must block its drain"
        );
    }

    /// Single-agent behavior is preserved: the lone active tab succeeding sets both flags true (toast "restored" and drain).
    #[test]
    fn reconnect_drain_single_agent_success_preserved() {
        use super::super::agent::AgentId;
        let active = AgentId(0);
        let mut loads = std::collections::HashMap::new();
        loads.insert(active, true);
        let pending = vec![active];

        let (all_restored, active_restored) = reconnect_restore_outcome(
            true,
            &pending,
            |id| loads.get(id).copied().unwrap_or(false),
            Some(active),
        );
        assert!(all_restored);
        assert!(active_restored);
    }

    /// A failed init (`init_ok == false`, empty `loads`) suppresses everything.
    #[test]
    fn reconnect_drain_blocked_when_init_failed() {
        use super::super::agent::AgentId;
        let active = AgentId(0);
        let loads = std::collections::HashMap::<AgentId, bool>::new();
        let pending = vec![active];

        let (all_restored, active_restored) = reconnect_restore_outcome(
            false,
            &pending,
            |id| loads.get(id).copied().unwrap_or(false),
            Some(active),
        );
        assert!(!all_restored);
        assert!(!active_restored);
    }

    /// No active agent (dashboard/welcome view): nothing to drain, even when every reloaded tab restored.
    #[test]
    fn reconnect_drain_blocked_when_no_active_agent() {
        use super::super::agent::AgentId;
        let background = AgentId(1);
        let mut loads = std::collections::HashMap::new();
        loads.insert(background, true);
        let pending = vec![background];

        let (all_restored, active_restored) = reconnect_restore_outcome(
            true,
            &pending,
            |id| loads.get(id).copied().unwrap_or(false),
            None,
        );
        assert!(all_restored);
        assert!(
            !active_restored,
            "no active agent → no active-tab drain to fire"
        );
    }

    fn timed(event: Event, arrived_at: std::time::Instant) -> TimedInputEvent {
        TimedInputEvent { event, arrived_at }
    }

    fn key_event(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> TimedInputEvent {
        TimedInputEvent::now(Event::Key(KeyEvent {
            code,
            modifiers,
            kind,
            state: KeyEventState::NONE,
        }))
    }

    fn scroll_event(
        kind: crossterm::event::MouseEventKind,
        arrived_at: std::time::Instant,
    ) -> TimedInputEvent {
        timed(
            Event::Mouse(crossterm::event::MouseEvent {
                kind,
                column: 7,
                row: 11,
                modifiers: KeyModifiers::NONE,
            }),
            arrived_at,
        )
    }

    fn press(code: KeyCode) -> TimedInputEvent {
        key_event(code, KeyModifiers::NONE, KeyEventKind::Press)
    }

    fn release(code: KeyCode) -> TimedInputEvent {
        key_event(code, KeyModifiers::NONE, KeyEventKind::Release)
    }

    fn press_shift(code: KeyCode) -> TimedInputEvent {
        key_event(code, KeyModifiers::SHIFT, KeyEventKind::Press)
    }

    fn press_ctrl(code: KeyCode) -> TimedInputEvent {
        key_event(code, KeyModifiers::CONTROL, KeyEventKind::Press)
    }

    #[cfg(target_os = "linux")]
    fn mouse_event(
        kind: crossterm::event::MouseEventKind,
        modifiers: KeyModifiers,
    ) -> TimedInputEvent {
        TimedInputEvent::now(Event::Mouse(crossterm::event::MouseEvent {
            kind,
            column: 7,
            row: 11,
            modifiers,
        }))
    }

    #[test]
    fn park_input_reader_timeout_clears_stale_acknowledgement() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let input_paused = AtomicBool::new(false);
        let reader_parked = AtomicBool::new(true);
        let acknowledged = park_input_reader(&input_paused, &reader_parked, Duration::ZERO);

        assert!(!acknowledged);
        assert!(!reader_parked.load(Ordering::Acquire));
        assert!(input_paused.load(Ordering::Acquire));
    }

    #[test]
    fn suspend_retry_gate_blocks_until_deadline() {
        let now = Instant::now();
        let mut retry_after = None;
        let mut wait_reported = false;

        assert!(defer_suspend_retry(
            &mut retry_after,
            &mut wait_reported,
            now
        ));
        assert!(!suspend_retry_ready(retry_after, now));
        assert_eq!(retry_after, Some(now + SUSPEND_RETRY_DELAY));
        assert!(suspend_retry_ready(retry_after, now + SUSPEND_RETRY_DELAY));
        assert!(wait_reported);

        // Mirrors the timer arm: expiry opens the gate for the next loop top.
        retry_after = None;
        assert!(suspend_retry_ready(retry_after, now));
        assert!(!defer_suspend_retry(
            &mut retry_after,
            &mut wait_reported,
            now
        ));
        assert_eq!(retry_after, Some(now + SUSPEND_RETRY_DELAY));
        assert!(!suspend_retry_ready(retry_after, now));
    }

    #[test]
    fn suspend_timeout_requeues_request() {
        let mut pending = None;

        requeue_after_suspend_timeout(&mut pending, "request");

        assert_eq!(pending, Some("request"));
    }

    #[test]
    fn suspend_wait_feedback_is_reported_only_once_across_retries() {
        let now = Instant::now();
        let mut retry_after = None;
        let mut reports = SuspendWaitReports::default();

        assert!(defer_suspend_retry(
            &mut retry_after,
            &mut reports.editor_reported,
            now
        ));
        retry_after = None;
        assert!(!defer_suspend_retry(
            &mut retry_after,
            &mut reports.editor_reported,
            now
        ));

        reports.reset_missing(false, false);
        assert!(!reports.editor_reported);
        retry_after = None;
        assert!(defer_suspend_retry(
            &mut retry_after,
            &mut reports.editor_reported,
            now
        ));
    }

    #[test]
    fn editor_report_then_success_does_not_suppress_pager_first_timeout() {
        let now = Instant::now();
        let mut retry_after = None;
        let mut reports = SuspendWaitReports::default();

        assert!(defer_suspend_retry(
            &mut retry_after,
            &mut reports.editor_reported,
            now
        ));
        // The editor retry succeeds while the pager request remains pending.
        retry_after = None;
        reports.editor_reported = false;

        assert!(defer_suspend_retry(
            &mut retry_after,
            &mut reports.pager_reported,
            now
        ));
        retry_after = None;
        assert!(!defer_suspend_retry(
            &mut retry_after,
            &mut reports.pager_reported,
            now
        ));
    }

    #[test]
    fn suspend_wait_sink_is_mode_appropriate() {
        assert_eq!(
            suspend_wait_sink(crate::app::ScreenMode::Minimal),
            SuspendWaitSink::SystemBlock
        );
        assert_eq!(
            suspend_wait_sink(crate::app::ScreenMode::Inline),
            SuspendWaitSink::Toast
        );
        assert_eq!(
            suspend_wait_sink(crate::app::ScreenMode::Fullscreen),
            SuspendWaitSink::Toast
        );
    }

    #[test]
    fn suspend_wait_report_uses_system_block_in_minimal_mode() {
        use crate::scrollback::block::RenderBlock;

        let mut app = crate::app::app_view::tests::test_app();
        let id = crate::app::agent::AgentId(0);
        let agent = crate::test_util::make_agent_view(Some("session"), "/tmp");
        app.agents.insert(id, agent);
        app.active_view = ActiveView::Agent(id);
        app.screen_mode = crate::app::ScreenMode::Minimal;

        report_suspend_wait(&mut app, EDITOR_SUSPEND_WAIT);

        let agent = app.agents.get(&id).expect("active agent");
        let entry = agent.scrollback.last().expect("system block");
        assert!(matches!(
            &entry.block,
            RenderBlock::System(block) if block.text == EDITOR_SUSPEND_WAIT
        ));
        assert!(agent.toast.is_none());
    }

    #[test]
    fn suspend_wait_report_uses_toast_outside_minimal_mode() {
        let mut app = crate::app::app_view::tests::test_app();
        let id = crate::app::agent::AgentId(0);
        let agent = crate::test_util::make_agent_view(Some("session"), "/tmp");
        app.agents.insert(id, agent);
        app.active_view = ActiveView::Agent(id);
        app.screen_mode = crate::app::ScreenMode::Inline;

        report_suspend_wait(&mut app, EDITOR_SUSPEND_WAIT);

        let agent = app.agents.get(&id).expect("active agent");
        assert_eq!(
            agent.toast.as_ref().map(|(message, _)| message.as_str()),
            Some(EDITOR_SUSPEND_WAIT)
        );
        assert!(agent.scrollback.last().is_none());
    }

    #[test]
    fn writer_failure_event_returns_original_error() {
        let error = writer_event_sequence(crate::render::draw::WriterEvent::Failed(
            std::io::Error::other("injected writer failure"),
        ))
        .expect_err("writer failure must terminate the event loop");

        assert_eq!(error.to_string(), "injected writer failure");
    }

    /// A forced repaint clears the screen, and Ghostty drops Kitty image data on `ESC[2J`:
    /// the presenter must make the next frame re-transmit instead of placing ids that no longer exist.
    /// A plain frame keeps what was transmitted, so images are not re-uploaded every draw.
    #[test]
    fn forced_repaint_forgets_transmitted_inline_media_and_a_plain_frame_keeps_it() {
        use crate::terminal::image::{GraphicsProtocol, set_protocol_for_test};
        use ratatui::{TerminalOptions, Viewport};
        let _protocol = set_protocol_for_test(GraphicsProtocol::Kitty);
        let (tx, _rx) = std::sync::mpsc::channel::<crate::render::draw::WriterPayload>();
        let backend = ratatui::backend::CrosstermBackend::new(
            crate::render::draw::TermWriter::new(tx, crate::render::draw::WriterSync::new())
                .expect("single test writer"),
        );
        let mut terminal = fuigo_ratatui_inline::Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 80, 24)),
            },
        )
        .expect("test terminal");
        let mut app = crate::app::app_view::tests::test_app_with_agent();
        let id = crate::app::agent::AgentId(0);
        let seed = |app: &mut AppView| {
            if let Some(agent) = app.agents.get_mut(&id) {
                agent
                    .inline_media_ids
                    .insert(std::path::PathBuf::from("/tmp/media.png").into(), 5);
                agent.last_placed_ids.insert(5);
            }
        };
        let transmitted = |app: &AppView| {
            app.agents
                .get(&id)
                .is_some_and(|a| !a.inline_media_ids.is_empty() && !a.last_placed_ids.is_empty())
        };

        let mut presenter = Presenter::new();
        seed(&mut app);
        presenter.request(false);
        presenter.present_if_dirty(&mut app, &mut terminal);
        assert!(
            transmitted(&app),
            "a plain frame must not forget what was transmitted"
        );

        presenter.in_flight_target = None;
        presenter.request(true);
        presenter.present_if_dirty(&mut app, &mut terminal);
        assert!(
            !transmitted(&app),
            "a forced repaint must forget what was transmitted"
        );
    }

    #[test]
    fn presenter_coalesces_until_ack() {
        let mut presenter = Presenter::new();
        let mut draws = 0;

        presenter.request(false);
        assert!(presenter.try_present(0, |_| draws += 1, || 1));
        assert_eq!(presenter.in_flight_target, Some(1));
        for _ in 0..5 {
            presenter.request(false);
            assert!(!presenter.try_present(1, |_| draws += 1, || 2));
        }
        assert_eq!(draws, 1);
        assert!(presenter.dirty);

        presenter.acknowledge(1);
        assert!(presenter.try_present(1, |_| draws += 1, || 2));
        assert_eq!(draws, 2);
        assert_eq!(presenter.in_flight_target, Some(2));
    }

    #[test]
    fn presenter_no_output_does_not_wedge() {
        let mut presenter = Presenter::new();
        presenter.request(false);

        assert!(presenter.try_present(4, |_| {}, || 4));
        assert_eq!(presenter.in_flight_target, None);
        assert!(!presenter.dirty);

        presenter.request(false);
        assert!(presenter.try_present(4, |_| {}, || 5));
        assert_eq!(presenter.in_flight_target, Some(5));
    }

    #[test]
    fn presenter_keeps_forced_repaint_sticky() {
        let mut presenter = Presenter {
            in_flight_target: Some(8),
            ..Presenter::new()
        };
        presenter.request(false);
        presenter.request(true);
        let mut forced = false;

        presenter.acknowledge(8);
        assert!(presenter.try_present(8, |force| forced = force, || 9));
        assert!(forced);
        assert!(!presenter.force_full_repaint);
    }

    /// W-TUI-36: tool end and turn end each make the next draw rewrite the screen in place; focus regain keeps its clear.
    #[test]
    fn w_tui_36_a_tool_end_and_a_turn_end_rewrite_the_next_draw() {
        let mut app = crate::app::app_view::tests::test_app_with_agent();
        app.agents[&crate::app::agent::AgentId(0)]
            .session
            .session_id = Some(acp::SessionId::new("s"));
        let mut presenter = Presenter::new();
        let mut update = |presenter: &mut Presenter, update: acp::SessionUpdate| {
            let (response_tx, _rx) = tokio::sync::oneshot::channel();
            let msg = AcpClientMessage::SessionNotification(fuigo_acp_lib::AcpArgs {
                request: acp::SessionNotification::new(acp::SessionId::new("s"), update),
                response_tx,
            });
            handle_acp(msg, &mut app, presenter)
        };
        let id = acp::ToolCallId::new("t1");
        update(
            &mut presenter,
            acp::SessionUpdate::ToolCall(acp::ToolCall::new(id.clone(), "ls")),
        );
        for (status, rewrites) in [
            (acp::ToolCallStatus::InProgress, false),
            (acp::ToolCallStatus::Completed, true),
            (acp::ToolCallStatus::Failed, true),
        ] {
            presenter.rewrite_in_place = false;
            let fields = acp::ToolCallUpdateFields::new().status(Some(status));
            let call = acp::ToolCallUpdate::new(id.clone(), fields);
            let changed = update(&mut presenter, acp::SessionUpdate::ToolCallUpdate(call));
            assert_eq!(
                presenter.rewrite_in_place,
                rewrites && changed,
                "{status:?}"
            );
            assert!(changed || !rewrites, "{status:?} changes the screen");
            assert!(!presenter.force_full_repaint && !presenter.dirty);
        }

        let src = include_str!("event_loop.rs");
        let arm = |from: &str, to: &str| {
            let rest = src.split(from).nth(1).expect("arm start");
            rest.split(to).next().expect("arm end").to_owned()
        };
        let turn_end = arm("if matches!(result, TaskResult::PromptResponse", "let effs");
        assert!(
            turn_end.contains("presenter.rewrite_on_next_draw()"),
            "{turn_end}"
        );
        let focus = arm("if result.force_repaint {", "} else if result.resize_only");
        assert!(focus.contains("presenter.request(true)"), "{focus}");
    }

    /// W-TUI-36: the flag reaches the terminal. The next accepted draw writes every cell again, without a clear, and the
    /// one after it is a plain diff; a draw refused while a frame is in flight keeps the flag; iTerm2 pixels are spared.
    #[test]
    fn w_tui_36_the_rewrite_flag_rewrites_one_accepted_draw() {
        // The two frames are compared byte for byte: a concurrent theme test flipping the global theme between them
        // repaints every cell, so `plain` was a full frame and the "every cell again" bound failed under load.
        let _theme = crate::theme::cache::pin_theme();
        use crate::terminal::image::{GraphicsProtocol, set_protocol_for_test};
        use ratatui::{TerminalOptions, Viewport};
        let protocol = set_protocol_for_test(GraphicsProtocol::Kitty);
        let (tx, rx) = std::sync::mpsc::channel::<crate::render::draw::WriterPayload>();
        let backend = ratatui::backend::CrosstermBackend::new(
            crate::render::draw::TermWriter::new(tx, crate::render::draw::WriterSync::new())
                .expect("single test writer"),
        );
        let mut terminal = fuigo_ratatui_inline::Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 80, 24)),
            },
        )
        .expect("test terminal");
        let mut app = crate::app::app_view::tests::test_app_with_agent();
        let id = crate::app::agent::AgentId(0);
        app.active_view = ActiveView::Agent(id);
        let mut presenter = Presenter::new();
        let mut present = |presenter: &mut Presenter, app: &mut AppView| {
            presenter.request(false);
            presenter.present_if_dirty(app, &mut terminal);
            rx.try_iter()
                .map(|p| p.data().to_vec())
                .collect::<Vec<_>>()
                .concat()
        };
        present(&mut presenter, &mut app);
        presenter.in_flight_target = None;
        let plain = present(&mut presenter, &mut app).len();

        presenter.rewrite_on_next_draw();
        presenter.in_flight_target = Some(u64::MAX);
        assert!(present(&mut presenter, &mut app).is_empty(), "refused");
        assert!(presenter.rewrite_in_place, "kept for the next draw");

        presenter.in_flight_target = None;
        let rewrite = present(&mut presenter, &mut app);
        assert!(
            rewrite.len() >= plain + 80 * 20,
            "every cell again: {} after {plain}",
            rewrite.len()
        );
        assert!(!rewrite.windows(4).any(|w| w == b"\x1b[2J"), "no clear");

        presenter.in_flight_target = None;
        let after = present(&mut presenter, &mut app).len();
        assert!(after < plain + 80 * 20, "one rewrite only: {after}");

        drop(protocol);
        let _protocol = set_protocol_for_test(GraphicsProtocol::ITerm2);
        app.agents[&id].inline_media_active = true;
        presenter.in_flight_target = None;
        presenter.rewrite_on_next_draw();
        let iterm = present(&mut presenter, &mut app).len();
        assert!(
            iterm < plain + 80 * 20,
            "pixels are not overwritten: {iterm}"
        );
        assert!(!presenter.rewrite_in_place);
    }

    /// W-TUI-22: a settled resize asks for exactly one forced full repaint.
    #[test]
    fn settled_resize_forces_exactly_one_full_repaint() {
        let mut presenter = Presenter::new();
        let mut forced = Vec::new();
        presenter.request_after_resize();
        assert!(presenter.try_present(0, |force| forced.push(force), || 0));
        presenter.request(false);
        assert!(presenter.try_present(0, |force| forced.push(force), || 0));
        assert_eq!(forced, [true, false]);

        let arm = include_str!("event_loop.rs")
            .split("PriorityWake::ResizeDebounce => {")
            .nth(1)
            .and_then(|rest| rest.split("PriorityWake::StatusLineRefresh").next())
            .expect("the debounce arm");
        assert!(arm.contains("presenter.request_after_resize()"), "{arm}");
    }

    #[test]
    fn presenter_immediate_ack_before_request_is_not_lost() {
        let mut presenter = Presenter {
            in_flight_target: Some(3),
            ..Presenter::new()
        };
        presenter.acknowledge(3);
        presenter.request(false);

        assert!(presenter.try_present(3, |_| {}, || 4));
        assert_eq!(presenter.in_flight_target, Some(4));
    }

    #[test]
    fn presenter_later_ack_clears_target() {
        let mut presenter = Presenter {
            in_flight_target: Some(3),
            ..Presenter::new()
        };

        presenter.acknowledge(4);

        assert_eq!(presenter.in_flight_target, None);
    }

    #[test]
    fn presenter_waits_for_last_payload_in_turn() {
        let mut presenter = Presenter::new();
        presenter.request(false);
        assert!(presenter.try_present(10, |_| {}, || 13));
        presenter.request(false);

        presenter.acknowledge(11);
        assert!(!presenter.try_present(13, |_| panic!("target not acknowledged"), || 14));
        presenter.acknowledge(13);
        assert!(presenter.try_present(13, |_| {}, || 14));
        assert_eq!(presenter.in_flight_target, Some(14));
    }

    #[test]
    fn timed_paste_uses_first_contributing_event() {
        let start = std::time::Instant::now();
        let events = vec![
            timed(
                Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
                start,
            ),
            timed(
                Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                start + Duration::from_millis(4),
            ),
            timed(
                Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE)),
                start + Duration::from_millis(8),
            ),
        ];

        let coalesced = coalesce_rapid_keys(events);
        assert_eq!(coalesced.len(), 1);
        assert_eq!(coalesced[0].arrived_at, start);
        assert_eq!(coalesced[0].event, Event::Paste("a\nb".to_owned()));

        let fragments = vec![
            timed(Event::Paste("a".to_owned()), start),
            timed(
                Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                start + Duration::from_millis(4),
            ),
            timed(
                Event::Key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE)),
                start + Duration::from_millis(8),
            ),
        ];
        let merged = merge_paste_fragments(fragments);
        assert_eq!(merged[0].arrived_at, start);
        assert_eq!(merged[0].event, Event::Paste("a\nb".to_owned()));
    }

    #[test]
    fn delayed_scroll_batch_preserves_arrival_spacing_and_reversal() {
        use crossterm::event::MouseEventKind::{ScrollDown, ScrollUp};

        let mut app = crate::app::app_view::tests::test_app();
        let start = std::time::Instant::now() + Duration::from_secs(1);
        app.scroll_state = Default::default();
        for event in [
            scroll_event(ScrollUp, start),
            scroll_event(ScrollUp, start + Duration::from_millis(4)),
            scroll_event(ScrollUp, start + Duration::from_millis(12)),
        ] {
            let routed = normalize_input_event(event, test_live_input_start());
            let _ = app.handle_input_at_with_paste_provenance(
                &routed.event,
                routed.arrived_at,
                routed.paste_provenance,
            );
        }
        let spaced = app
            .scroll_state
            .debug_snapshot(&app.scroll_config, start + Duration::from_millis(12));
        assert_eq!(
            spaced.stream.expect("up stream active").avg_interval_ms,
            Some(8.0)
        );

        let routed = normalize_input_event(
            scroll_event(ScrollDown, start + Duration::from_millis(40)),
            test_live_input_start(),
        );
        let _ = app.handle_input_at_with_paste_provenance(
            &routed.event,
            routed.arrived_at,
            routed.paste_provenance,
        );

        let snapshot = app
            .scroll_state
            .debug_snapshot(&app.scroll_config, start + Duration::from_millis(40));
        let stream = snapshot.stream.expect("reversal starts a new stream");
        assert_eq!(snapshot.last_stream.expect("up stream finalized").events, 3);
        assert_eq!(stream.events, 1);
        assert_eq!(stream.gap_remaining_ms, 80);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unmodified_middle_down_reads_primary_once() {
        use crossterm::event::{MouseButton, MouseEventKind};
        crate::clipboard::set_clipboard_probe_hook(crate::clipboard::ClipboardProbeHook {
            text: Some("CLIPBOARD".to_owned()),
            primary_text: Some("PRIMARY\nexact".to_owned()),
            x11_primary_available: true,
            ..Default::default()
        });

        let input = mouse_event(
            MouseEventKind::Down(MouseButton::Middle),
            KeyModifiers::NONE,
        );
        let arrived_at = input.arrived_at;
        let normalized = normalize_input_event(input, test_live_input_start());

        assert_eq!(normalized.event, Event::Paste("PRIMARY\nexact".to_owned()));
        assert_eq!(normalized.arrived_at, arrived_at);
        assert_eq!(normalized.paste_provenance, PasteProvenance::X11Primary);
        assert_eq!(crate::clipboard::primary_selection_read_call_count(), 1);
        crate::clipboard::clear_clipboard_probe_hook();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nonqualifying_mouse_events_do_not_read_primary() {
        use crossterm::event::{MouseButton, MouseEventKind};
        crate::clipboard::set_clipboard_probe_hook(crate::clipboard::ClipboardProbeHook {
            primary_text: Some("PRIMARY".to_owned()),
            x11_primary_available: true,
            ..Default::default()
        });

        let release = mouse_event(MouseEventKind::Up(MouseButton::Middle), KeyModifiers::NONE);
        let normalized = normalize_input_event(release.clone(), test_live_input_start());
        assert_eq!(normalized.event, release.event);
        assert_eq!(normalized.paste_provenance, PasteProvenance::Terminal);
        let modified = mouse_event(
            MouseEventKind::Down(MouseButton::Middle),
            KeyModifiers::SHIFT,
        );
        let normalized = normalize_input_event(modified.clone(), test_live_input_start());
        assert_eq!(normalized.event, modified.event);
        assert_eq!(normalized.paste_provenance, PasteProvenance::Terminal);
        let left = mouse_event(MouseEventKind::Down(MouseButton::Left), KeyModifiers::NONE);
        let normalized = normalize_input_event(left.clone(), test_live_input_start());
        assert_eq!(normalized.event, left.event);
        assert_eq!(normalized.paste_provenance, PasteProvenance::Terminal);
        assert_eq!(crate::clipboard::primary_selection_read_call_count(), 0);
        crate::clipboard::clear_clipboard_probe_hook();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn empty_primary_preserves_original_middle_event() {
        use crossterm::event::{MouseButton, MouseEventKind};
        crate::clipboard::set_clipboard_probe_hook(crate::clipboard::ClipboardProbeHook {
            primary_text: Some(String::new()),
            x11_primary_available: true,
            ..Default::default()
        });
        let middle = mouse_event(
            MouseEventKind::Down(MouseButton::Middle),
            KeyModifiers::NONE,
        );

        let normalized = normalize_input_event(middle.clone(), test_live_input_start());
        assert_eq!(normalized.event, middle.event);
        assert_eq!(normalized.paste_provenance, PasteProvenance::Terminal);
        assert_eq!(crate::clipboard::primary_selection_read_call_count(), 1);
        crate::clipboard::clear_clipboard_probe_hook();
    }

    #[test]
    fn coalesce_multiline_paste_without_bracketed_paste() {
        let events = vec![
            press(KeyCode::Char('a')),
            press(KeyCode::Char('b')),
            press(KeyCode::Enter),
            press(KeyCode::Char('c')),
            press(KeyCode::Char('d')),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].event, Event::Paste("ab\ncd".to_string()));
    }

    #[test]
    fn coalesce_filters_release_events() {
        // Press and Release pairs (Windows Terminal, Kitty) must not break runs
        let events = vec![
            press(KeyCode::Char('a')),
            release(KeyCode::Char('a')),
            press(KeyCode::Char('b')),
            release(KeyCode::Char('b')),
            press(KeyCode::Enter),
            release(KeyCode::Enter),
            press(KeyCode::Char('c')),
            release(KeyCode::Char('c')),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].event, Event::Paste("ab\nc".to_string()));
    }

    #[test]
    fn coalesce_preserves_shifted_chars() {
        let events = vec![
            press_shift(KeyCode::Char('H')),
            press(KeyCode::Char('i')),
            press(KeyCode::Enter),
            press_shift(KeyCode::Char('B')),
            press(KeyCode::Char('y')),
            press(KeyCode::Char('e')),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].event, Event::Paste("Hi\nBye".to_string()));
    }

    #[test]
    fn coalesce_below_threshold_no_change() {
        let events = vec![press(KeyCode::Char('a')), press(KeyCode::Enter)];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 2);
        assert!(matches!(&result[0].event, Event::Key(ke) if ke.code == KeyCode::Char('a')));
        assert!(matches!(&result[1].event, Event::Key(ke) if ke.code == KeyCode::Enter));
    }

    #[test]
    fn coalesce_no_enter_no_change() {
        // No Enter in the run: no premature-send risk
        let events = vec![
            press(KeyCode::Char('h')),
            press(KeyCode::Char('e')),
            press(KeyCode::Char('l')),
            press(KeyCode::Char('l')),
            press(KeyCode::Char('o')),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 5);
        for ev in &result {
            assert!(matches!(&ev.event, Event::Key(_)));
        }
    }

    #[test]
    fn coalesce_only_enters_no_change() {
        // All-Enter runs must not coalesce (held Enter key repeat).
        let events = vec![
            press(KeyCode::Enter),
            press(KeyCode::Enter),
            press(KeyCode::Enter),
            press(KeyCode::Enter),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 4);
    }

    #[test]
    fn coalesce_preserves_non_key_events() {
        let events = vec![
            TimedInputEvent::now(Event::Resize(80, 24)),
            press(KeyCode::Char('a')),
            press(KeyCode::Enter),
            press(KeyCode::Char('b')),
            TimedInputEvent::now(Event::Resize(100, 30)),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 3);
        assert!(matches!(&result[0].event, Event::Resize(80, 24)));
        assert_eq!(result[1].event, Event::Paste("a\nb".to_string()));
        assert!(matches!(&result[2].event, Event::Resize(100, 30)));
    }

    #[test]
    fn coalesce_ctrl_key_breaks_run() {
        let events = vec![
            press(KeyCode::Char('a')),
            press(KeyCode::Char('b')),
            press_ctrl(KeyCode::Char('c')),
            press(KeyCode::Enter),
            press(KeyCode::Char('d')),
        ];
        let result = coalesce_rapid_keys(events);
        // "ab" (2, no Enter) | Ctrl+C | "\nd" (2): both runs below threshold
        assert_eq!(result.len(), 5);
    }

    #[test]
    fn coalesce_tabs_in_pasted_code() {
        let events = vec![
            press(KeyCode::Char('i')),
            press(KeyCode::Char('f')),
            press(KeyCode::Enter),
            press(KeyCode::Tab),
            press(KeyCode::Char('x')),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].event, Event::Paste("if\n\tx".to_string()));
    }

    #[test]
    fn coalesce_exactly_at_threshold() {
        let events = vec![
            press(KeyCode::Char('a')),
            press(KeyCode::Enter),
            press(KeyCode::Char('b')),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].event, Event::Paste("a\nb".to_string()));
    }

    #[test]
    fn coalesce_type_then_submit_not_coalesced() {
        // Enter is the LAST event with no trailing LF: a real submit (lone `\r`), not a paste
        // Must pass through so Enter sends
        let events = vec![
            press(KeyCode::Char('a')),
            press(KeyCode::Char('b')),
            press(KeyCode::Char('c')),
            press(KeyCode::Enter),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 4);
        assert!(matches!(&result[3].event, Event::Key(ke) if ke.code == KeyCode::Enter));
    }

    #[test]
    fn coalesce_large_single_line_paste_preserves_submit() {
        let text = "abcdefghijklmnopqrstuvwxyz".repeat(8_000);
        let mut events = press_run(&text);
        events.push(press(KeyCode::Enter));
        let result = coalesce_rapid_keys(events);
        assert_eq!(
            result.len(),
            2,
            "large text must not be handled one key at a time"
        );
        assert_eq!(result[0].event, Event::Paste(text));
        assert!(matches!(result[1].event, Event::Key(key) if key.code == KeyCode::Enter));
    }

    #[test]
    fn coalesce_large_slow_typing_keeps_key_semantics() {
        let started = std::time::Instant::now();
        let events: Vec<_> = (0..512)
            .map(|i| {
                let mut event = press(KeyCode::Char('x'));
                event.arrived_at = started + Duration::from_millis(i * 50);
                event
            })
            .collect();
        assert_eq!(coalesce_rapid_keys(events).len(), 512);
    }

    #[test]
    fn coalesce_large_bursts_preserve_shortcuts() {
        let text = "x".repeat(512);
        let mut events = press_run(&text);
        events.push(press_ctrl(KeyCode::Char('c')));
        events.extend(press_run(&text));
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].event, Event::Paste(text.clone()));
        assert!(
            matches!(result[1].event, Event::Key(key) if key.modifiers == KeyModifiers::CONTROL)
        );
        assert_eq!(result[2].event, Event::Paste(text));
    }

    #[test]
    fn coalesce_crlf_paste_ending_in_newline_is_paste() {
        // Windows paste of "foo\r\n": Enter (`\r`) then Ctrl+J (`\n`)
        // The CRLF pair marks a paste, so the trailing Enter inserts as text instead of submitting
        let events = vec![
            press(KeyCode::Char('f')),
            press(KeyCode::Char('o')),
            press(KeyCode::Char('o')),
            press(KeyCode::Enter),
            press_ctrl(KeyCode::Char('j')),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].event, Event::Paste("foo\n".to_string()));
    }

    #[test]
    fn coalesce_crlf_multiline_collapses_pairs() {
        // In "a\r\nb\r\n" each CRLF pair (Enter then Ctrl+J) is one newline; no doubled blanks
        let events = vec![
            press(KeyCode::Char('a')),
            press(KeyCode::Enter),
            press_ctrl(KeyCode::Char('j')),
            press(KeyCode::Char('b')),
            press(KeyCode::Enter),
            press_ctrl(KeyCode::Char('j')),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].event, Event::Paste("a\nb\n".to_string()));
    }

    #[test]
    fn coalesce_lone_ctrl_j_not_after_enter_preserved() {
        // A deliberate Ctrl+J (file-search "down") is not part of a CRLF and must reach its binding: not absorbed, run does not coalesce
        let events = vec![
            press(KeyCode::Char('a')),
            press(KeyCode::Char('b')),
            press_ctrl(KeyCode::Char('j')),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 3);
        assert!(matches!(&result[2].event,
            Event::Key(ke) if ke.code == KeyCode::Char('j')
                && ke.modifiers == KeyModifiers::CONTROL));
    }

    #[test]
    fn fragmented_paste_merged_with_keys() {
        // Event::Paste mixed with key events: merge into one paste
        let events = vec![
            TimedInputEvent::now(Event::Paste("real paste".into())),
            press(KeyCode::Char('a')),
            press(KeyCode::Enter),
            press(KeyCode::Char('b')),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].event, Event::Paste("real pastea\nb".to_string()));
    }

    #[test]
    fn coalesce_single_event_passthrough() {
        let events = vec![press(KeyCode::Enter)];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 1);
        assert!(matches!(&result[0].event, Event::Key(_)));
    }

    #[test]
    fn coalesce_empty_input() {
        let result = coalesce_rapid_keys(vec![]);
        assert!(result.is_empty());
    }

    // ── Multi-newline coalescing tests ───────────────────────────────

    #[test]
    fn coalesce_three_lines() {
        // "foo\nbar\nbaz": 3 lines, 2 newlines
        let events = vec![
            press(KeyCode::Char('f')),
            press(KeyCode::Char('o')),
            press(KeyCode::Char('o')),
            press(KeyCode::Enter),
            press(KeyCode::Char('b')),
            press(KeyCode::Char('a')),
            press(KeyCode::Char('r')),
            press(KeyCode::Enter),
            press(KeyCode::Char('b')),
            press(KeyCode::Char('a')),
            press(KeyCode::Char('z')),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].event, Event::Paste("foo\nbar\nbaz".to_string()));
    }

    #[test]
    fn coalesce_four_lines_trailing_newline() {
        // "a\nb\nc\nd\n": 4 lines and a trailing newline
        let events = vec![
            press(KeyCode::Char('a')),
            press(KeyCode::Enter),
            press(KeyCode::Char('b')),
            press(KeyCode::Enter),
            press(KeyCode::Char('c')),
            press(KeyCode::Enter),
            press(KeyCode::Char('d')),
            press(KeyCode::Enter),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].event, Event::Paste("a\nb\nc\nd\n".to_string()));
    }

    // ── should_extend_for_paste tests ───────────────────────────────

    #[test]
    fn extend_triggered_with_single_pasteable_key() {
        let events = vec![press(KeyCode::Char('a'))];
        assert!(should_extend_for_paste(&events));
    }

    #[test]
    fn extend_triggered_with_enter_key() {
        let events = vec![press(KeyCode::Enter)];
        assert!(should_extend_for_paste(&events));
    }

    #[test]
    fn extend_not_triggered_with_bracketed_paste() {
        let events = vec![
            TimedInputEvent::now(Event::Paste("hello".into())),
            press(KeyCode::Char('a')),
            press(KeyCode::Enter),
            press(KeyCode::Char('b')),
        ];
        assert!(!should_extend_for_paste(&events));
    }

    #[test]
    fn extend_not_triggered_with_only_non_pasteable() {
        let events = vec![TimedInputEvent::now(Event::Resize(80, 24))];
        assert!(!should_extend_for_paste(&events));
    }

    // ── merge_paste_fragments tests ─────────────────────────────────

    #[test]
    fn merge_paste_and_key_fragments() {
        // Fragmented bracketed paste: Event::Paste and loose key events
        let events = vec![
            TimedInputEvent::now(Event::Paste("hello\nwor".into())),
            press(KeyCode::Char('l')),
            press(KeyCode::Char('d')),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].event, Event::Paste("hello\nworld".to_string()));
    }

    #[test]
    fn merge_multiple_paste_fragments() {
        let events = vec![
            TimedInputEvent::now(Event::Paste("aa\n".into())),
            TimedInputEvent::now(Event::Paste("bb\n".into())),
            press(KeyCode::Char('c')),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].event, Event::Paste("aa\nbb\nc".to_string()));
    }

    #[test]
    fn merge_preserves_non_key_events() {
        let events = vec![
            TimedInputEvent::now(Event::Paste("hello".into())),
            TimedInputEvent::now(Event::Resize(80, 24)),
            press(KeyCode::Char('x')),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].event, Event::Paste("hello".to_string()));
        assert!(matches!(result[1].event, Event::Resize(80, 24)));
        assert_eq!(result[2].event, Event::Paste("x".to_string()));
    }

    #[test]
    fn merge_skips_release_events() {
        let events = vec![
            TimedInputEvent::now(Event::Paste("ab".into())),
            press(KeyCode::Char('c')),
            release(KeyCode::Char('c')),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].event, Event::Paste("abc".to_string()));
    }

    #[test]
    fn pure_paste_no_merge_needed() {
        let events = vec![TimedInputEvent::now(Event::Paste("hello\nworld".into()))];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].event, Event::Paste("hello\nworld".to_string()));
    }

    // ── is_pasteable_key_event filtering tests ─────────────────────────

    #[test]
    fn pasteable_rejects_mouse_events() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let ev = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        assert!(!is_pasteable_key_event(&ev));
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        assert!(!is_pasteable_key_event(&click));
    }

    #[test]
    fn pasteable_rejects_focus_events() {
        assert!(!is_pasteable_key_event(&Event::FocusGained));
        assert!(!is_pasteable_key_event(&Event::FocusLost));
    }

    #[test]
    fn pasteable_rejects_release_events() {
        assert!(!is_pasteable_key_event(&release(KeyCode::Char('a')).event));
        assert!(!is_pasteable_key_event(&release(KeyCode::Enter).event));
    }

    #[test]
    fn pasteable_rejects_resize() {
        assert!(!is_pasteable_key_event(&Event::Resize(80, 24)));
    }

    #[test]
    fn pasteable_rejects_repeat_events() {
        let ev = Event::Key(KeyEvent {
            code: KeyCode::Char('a'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Repeat,
            state: KeyEventState::NONE,
        });
        assert!(!is_pasteable_key_event(&ev));
    }

    #[test]
    fn pasteable_accepts_valid_key_presses() {
        assert!(is_pasteable_key_event(&press(KeyCode::Char('a')).event));
        assert!(is_pasteable_key_event(
            &press_shift(KeyCode::Char('A')).event
        ));
        assert!(is_pasteable_key_event(&press(KeyCode::Enter).event));
        assert!(is_pasteable_key_event(&press(KeyCode::Tab).event));
    }

    #[test]
    fn extend_not_triggered_with_only_mouse_and_focus() {
        use crossterm::event::{MouseEvent, MouseEventKind};
        let events = vec![
            TimedInputEvent::now(Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            })),
            TimedInputEvent::now(Event::FocusGained),
        ];
        assert!(!should_extend_for_paste(&events));
    }

    #[test]
    fn extend_triggered_only_when_key_present_in_mixed_batch() {
        use crossterm::event::{MouseEvent, MouseEventKind};
        let events = vec![
            TimedInputEvent::now(Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })),
            press(KeyCode::Char('a')),
            TimedInputEvent::now(Event::FocusLost),
        ];
        assert!(should_extend_for_paste(&events));
    }

    #[test]
    fn coalesce_mouse_events_interleaved_with_paste_chars() {
        // Simulates the batch detect_paste produces: a key press followed by mouse events
        // The mouse events should not prevent the key from being processed
        use crossterm::event::{MouseEvent, MouseEventKind};
        let events = vec![
            press(KeyCode::Char('a')),
            TimedInputEvent::now(Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            })),
            TimedInputEvent::now(Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column: 11,
                row: 5,
                modifiers: KeyModifiers::NONE,
            })),
        ];
        let result = coalesce_rapid_keys(events);
        // Below coalesce threshold, all events pass through unchanged.
        assert_eq!(result.len(), 3);
        assert!(matches!(&result[0].event, Event::Key(ke) if ke.code == KeyCode::Char('a')));
        assert!(matches!(&result[1].event, Event::Mouse(_)));
        assert!(matches!(&result[2].event, Event::Mouse(_)));
    }

    #[test]
    fn coalesce_mouse_breaks_key_run_preserves_events() {
        // A mouse event splits a key run
        // [a, b, Enter] has a trailing Enter with no LF (a submit, not coalesced); then [mouse], then [c]
        use crossterm::event::{MouseEvent, MouseEventKind};
        let events = vec![
            press(KeyCode::Char('a')),
            press(KeyCode::Char('b')),
            press(KeyCode::Enter),
            TimedInputEvent::now(Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column: 5,
                row: 3,
                modifiers: KeyModifiers::NONE,
            })),
            press(KeyCode::Char('c')),
        ];
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 5);
    }

    // ── Windows path-shape coalescing (drag-drop without bracketed paste) ─
    //
    // Windows-gated: the path-shape branch only exists on Windows (other platforms reliably get bracketed paste for drag-drop)

    fn press_run(text: &str) -> Vec<TimedInputEvent> {
        text.chars().map(|c| press(KeyCode::Char(c))).collect()
    }

    /// Each anchor variant the branch should match coalesces to a single paste.
    /// Covered: drive-letter (both separators), UNC, Unix absolute, `file://`, and the Windows-Terminal-quoted form for paths with spaces.
    #[cfg(target_os = "windows")]
    #[test]
    fn coalesce_path_shape_matches_each_anchor() {
        for input in [
            r"C:\foo.png",
            "C:/foo.png",
            r"\\srv\share\a.png",
            "/Users/a/b.png",
            "file:///tmp/x.png",
            "\"C:\\My Pics\\a.png\"",
        ] {
            let result = coalesce_rapid_keys(press_run(input));
            assert_eq!(result.len(), 1, "input {input:?} should coalesce");
            assert_eq!(result[0].event, Event::Paste(input.to_string()));
        }
    }

    /// Below-threshold path-shape (under 8 chars) and non-path prose of any length must NOT coalesce: keep typed editing intact.
    #[cfg(target_os = "windows")]
    #[test]
    fn coalesce_path_shape_rejects_short_or_non_path() {
        let short = "/foo.tx"; // 7 chars, below PATH_COALESCE_THRESHOLD
        assert!(
            coalesce_rapid_keys(press_run(short))
                .iter()
                .all(|e| matches!(e.event, Event::Key(_)))
        );
        let prose = "helloworld"; // 10 chars, no path anchor
        assert!(
            coalesce_rapid_keys(press_run(prose))
                .iter()
                .all(|e| matches!(e.event, Event::Key(_)))
        );
    }

    /// `:` in a US-layout drive-letter path arrives as Shift+`;`.
    /// `is_pasteable_key_event` accepts SHIFT so the run must assemble cleanly.
    #[cfg(target_os = "windows")]
    #[test]
    fn coalesce_path_shape_handles_shift_modifier() {
        let mut events = vec![press(KeyCode::Char('C'))];
        events.push(press_shift(KeyCode::Char(':')));
        events.extend(press_run(r"\foo.png"));
        let result = coalesce_rapid_keys(events);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].event, Event::Paste(r"C:\foo.png".to_string()));
    }

    // ── finish_run exit info ──────────────────────────────────────────────

    /// App focused on an agent (session `test-session`) with a seeded prompt, prompt, response exchange in its scrollback.
    fn seeded_quit_app(screen_mode: crate::app::ScreenMode) -> AppView {
        use crate::scrollback::block::RenderBlock;
        let mut app = crate::app::app_view::tests::test_app_with_agent();
        app.screen_mode = screen_mode;
        let ActiveView::Agent(id) = app.active_view else {
            panic!("test app must start on an agent");
        };
        let scrollback = &mut app.agents.get_mut(&id).unwrap().scrollback;
        scrollback.push_block(RenderBlock::user_prompt("fix the flaky CI test"));
        scrollback.push_block(RenderBlock::user_prompt("make the suite deterministic"));
        scrollback.push_block(RenderBlock::agent_message("Pinned the seed.\nSecond line."));
        app
    }

    #[test]
    fn finish_run_fullscreen_quit_builds_summary() {
        let mut app = seeded_quit_app(crate::app::ScreenMode::Fullscreen);
        let info = finish_run(&mut app).exit_info.expect("agent exit info");
        assert_eq!(info.session_id, "test-session");
        assert!(!info.minimal);
        let summary = info.summary.expect("summary on fullscreen quit");
        // Deliberate: title comes from the first prompt, last_prompt from the newest.
        assert_eq!(summary.title, "fix the flaky CI test");
        assert_eq!(
            summary.last_prompt.as_deref(),
            Some("make the suite deterministic")
        );
        assert_eq!(summary.last_response.as_deref(), Some("Pinned the seed."));
    }

    #[test]
    fn finish_run_unanswered_prompt_omits_stale_response() {
        use crate::scrollback::block::RenderBlock;
        let mut app = seeded_quit_app(crate::app::ScreenMode::Fullscreen);
        let ActiveView::Agent(id) = app.active_view else {
            panic!("test app must start on an agent");
        };
        app.agents
            .get_mut(&id)
            .unwrap()
            .scrollback
            .push_block(RenderBlock::user_prompt("now rerun the whole suite"));
        let info = finish_run(&mut app).exit_info.expect("agent exit info");
        let summary = info.summary.expect("prompt alone still summarizes");
        assert_eq!(
            summary.last_prompt.as_deref(),
            Some("now rerun the whole suite")
        );
        // The earlier reply answered an older prompt; it must not appear here
        assert!(summary.last_response.is_none());
    }

    #[test]
    fn finish_run_inline_and_minimal_quits_omit_summary() {
        let mut app = seeded_quit_app(crate::app::ScreenMode::Inline);
        let info = finish_run(&mut app).exit_info.expect("agent exit info");
        assert!(info.summary.is_none());
        assert!(!info.minimal);

        let mut app = seeded_quit_app(crate::app::ScreenMode::Minimal);
        let info = finish_run(&mut app).exit_info.expect("agent exit info");
        assert!(info.summary.is_none());
        assert!(info.minimal);
    }

    #[test]
    fn finish_run_empty_session_omits_summary() {
        let mut app = crate::app::app_view::tests::test_app_with_agent();
        app.screen_mode = crate::app::ScreenMode::Fullscreen;
        let info = finish_run(&mut app).exit_info.expect("agent exit info");
        assert!(info.summary.is_none());
    }

    #[test]
    fn finish_run_non_agent_views_have_no_exit_info() {
        for view in [ActiveView::Welcome, ActiveView::AgentDashboard] {
            let mut app = seeded_quit_app(crate::app::ScreenMode::Fullscreen);
            app.active_view = view;
            assert!(finish_run(&mut app).exit_info.is_none());
        }
    }

    /// The welcome screen prepares a session in the background so the first keystroke lands in a
    /// live composer. Removing the event-loop startup hook must fail this test.
    #[test]
    fn authenticated_startup_hook_creates_home() {
        let mut app = crate::app::app_view::tests::test_app();
        assert!(should_create_home_on_authenticated_startup(&app));
        let effects = crate::app::dispatch::maybe_create_home_session(&mut app);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, crate::app::actions::Effect::CreateSession { .. })),
            "removing the event-loop startup hook must fail this test"
        );
        assert!(matches!(app.active_view, ActiveView::Welcome));
    }

    /// The husk is invisible: quitting from the welcome screen must not print a resume hint for a
    /// session the user never used.
    #[test]
    fn finish_run_unused_home_session_has_no_exit_info() {
        let mut app = crate::app::app_view::tests::test_app();
        app.screen_mode = crate::app::ScreenMode::Fullscreen;
        crate::app::dispatch::maybe_create_home_session(&mut app);
        let home = app.home_session_agent.expect("home session");
        app.agents.get_mut(&home).unwrap().session.session_id =
            Some(acp::SessionId::new("unused-home"));
        assert!(matches!(app.active_view, ActiveView::Welcome));
        assert!(
            finish_run(&mut app).exit_info.is_none(),
            "quit from home must not hint an unused optimistic session"
        );
        assert!(app.active_session_id().is_none());
    }

    #[test]
    fn plugin_cta_marketplace_from_managed_layer() {
        let layers = fuigo_config::ConfigLayers {
            managed: toml::from_str(
                "[marketplace]\nplugin_cta_marketplace = \"SpaceX Marketplace\"\n",
            )
            .unwrap(),
            ..Default::default()
        };
        assert_eq!(
            plugin_cta_marketplace_from(&layers.effective_config_base()),
            Some("SpaceX Marketplace".to_string())
        );
    }

    #[test]
    fn plugin_cta_marketplace_from_user_wins_over_managed() {
        let layers = fuigo_config::ConfigLayers {
            managed: toml::from_str(
                "[marketplace]\nplugin_cta_marketplace = \"Managed Marketplace\"\n",
            )
            .unwrap(),
            user: toml::from_str("[marketplace]\nplugin_cta_marketplace = \"User Marketplace\"\n")
                .unwrap(),
            ..Default::default()
        };
        assert_eq!(
            plugin_cta_marketplace_from(&layers.effective_config_base()),
            Some("User Marketplace".to_string())
        );
    }

    #[test]
    fn plugin_cta_marketplace_from_unset_or_empty_is_none() {
        let unset = fuigo_config::ConfigLayers::default();
        assert_eq!(
            plugin_cta_marketplace_from(&unset.effective_config_base()),
            None
        );
        let empty = fuigo_config::ConfigLayers {
            managed: toml::from_str("[marketplace]\nplugin_cta_marketplace = \"\"\n").unwrap(),
            ..Default::default()
        };
        assert_eq!(
            plugin_cta_marketplace_from(&empty.effective_config_base()),
            None
        );
        let blank = fuigo_config::ConfigLayers {
            user: toml::from_str("[marketplace]\nplugin_cta_marketplace = \"   \"\n").unwrap(),
            ..Default::default()
        };
        assert_eq!(
            plugin_cta_marketplace_from(&blank.effective_config_base()),
            None
        );
    }

    // ── P196: recovery timers sit above the ACP arm in the biased select ──

    /// Byte offset of `needle` (built from parts so this test's own text never matches) inside `hay`.
    fn at(hay: &str, needle: &str) -> usize {
        hay.find(needle)
            .unwrap_or_else(|| panic!("`{needle}` not found"))
    }

    fn priority_wake_src() -> &'static str {
        let src = include_str!("event_loop.rs");
        let from = at(src, &format!("async fn {}<T>(", "priority_wake_with"));
        let to = from + at(&src[from..], "\n}\n");
        &src[from..to]
    }

    /// Second guard (source order): inside `priority_wake` every timer arm precedes the ACP arm, the input gates
    /// are present, and in `run()` the cancel/quit/writer arms stay above the `priority_wake` arm, which stays above the rest.
    #[test]
    fn source_order_timers_then_acp_and_cancel_quit_first() {
        let f = priority_wake_src();
        let acp = at(f, "msg = acp");
        for name in [
            "_ = scroll_tick",
            "_ = deferred_draw",
            "_ = animation_tick",
            "_ = resize_debounce",
            "_ = status_line_refresh",
        ] {
            assert!(
                at(f, name) < acp,
                "timer arm `{name}` sits below the ACP arm"
            );
        }
        assert!(
            f.contains("_ = scroll_tick, if gates.scroll_ok"),
            "scroll gate lost"
        );
        assert!(
            f.contains("_ = resize_debounce, if gates.input_empty"),
            "resize gate lost"
        );
        assert!(
            f.contains("msg = acp, if gates.input_empty"),
            "ACP gate lost"
        );
        let src = include_str!("event_loop.rs");
        let sel = at(
            src,
            &format!("tokio::select! {{\n{}biased;", " ".repeat(12)),
        );
        let region = &src[sel..];
        let order = [
            at(region, "_ = connection_cancel"),
            at(region, "_ = quit_notify"),
            at(region, "writer_event = writer_event_rx"),
            at(region, "wake = priority_wake_with("),
            at(region, "Some(join_result) = tasks.join_next()"),
            at(region, "maybe_ev = input_rx.recv()"),
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "order: {order:?}");
    }

    /// The timer arm bodies in `run()` must not touch the ACP channel or its peek slot.
    #[test]
    fn timer_arm_bodies_never_touch_the_acp_channel() {
        let src = include_str!("event_loop.rs");
        let sel = at(
            src,
            &format!("tokio::select! {{\n{}biased;", " ".repeat(12)),
        );
        let region = &src[sel..];
        let from = at(region, "PriorityWake::ScrollTick =>");
        let to = at(region, "PriorityWake::Acp(msg) =>");
        assert!(from < to);
        let moved = &region[from..to];
        // Read-only peeks (`is_empty`, `is_some`) are the ACP-first hold's; consuming the channel is what must not happen.
        for forbidden in [
            "acp_rx.recv",
            "acp_rx.try_recv",
            "acp_peek.take",
            "acp_peek =",
        ] {
            assert!(
                !moved.contains(forbidden),
                "timer arms consume ACP: {forbidden}"
            );
        }
    }

    use std::future::{pending, ready};

    /// A due-or-never timer future.
    async fn timer(due: bool) {
        if !due {
            pending::<()>().await;
        }
    }

    /// Behavioural: with the ACP future ready on every poll (a flood), a due recovery timer is returned on the very
    /// next call, not after the flood. ACP messages come back one per call, in order, with none lost or repeated.
    #[tokio::test]
    async fn acp_flood_does_not_delay_a_due_recovery_timer_and_keeps_order() {
        const N: u32 = 2000;
        const TIMER_DUE_AT: u32 = 700;
        let mut next = 0u32;
        let mut seen = Vec::new();
        let mut fired_at = None;
        let mut calls = 0u32;
        while next < N {
            calls += 1;
            let due = calls == TIMER_DUE_AT;
            let acp = async {
                let m = next;
                Some(m)
            };
            match priority_wake(
                pending::<()>(),
                pending::<()>(),
                timer(due),
                pending::<()>(),
                pending::<()>(),
                true,
                acp,
            )
            .await
            {
                PriorityWake::AnimationTick => {
                    assert!(fired_at.is_none());
                    fired_at = Some(calls);
                }
                PriorityWake::Acp(Some(m)) => {
                    seen.push(m);
                    next += 1;
                }
                _ => panic!("unexpected wake"),
            }
        }
        assert_eq!(
            fired_at,
            Some(TIMER_DUE_AT),
            "due timer was delayed by the flood"
        );
        assert_eq!(
            seen,
            (0..N).collect::<Vec<_>>(),
            "ACP messages lost or reordered"
        );
    }

    /// A gated ACP future must leave its held message and the receiver queue untouched.
    /// A due timer wins without consuming the peeked message; the message is then delivered first, in order.
    #[tokio::test]
    async fn timer_wake_leaves_peeked_and_queued_acp_messages_untouched() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<u32>();
        for i in 1..=5 {
            tx.send(i).unwrap();
        }
        let mut peek: Option<u32> = Some(0);
        let wake = priority_wake(
            pending::<()>(),
            pending::<()>(),
            timer(true),
            pending::<()>(),
            pending::<()>(),
            true,
            async {
                match peek.take() {
                    Some(m) => Some(m),
                    None => rx.recv().await,
                }
            },
        )
        .await;
        assert!(matches!(wake, PriorityWake::AnimationTick));
        assert_eq!(peek, Some(0), "timer wake consumed the peeked message");
        drop(tx);
        let mut seen = Vec::new();
        loop {
            let w = priority_wake(
                pending::<()>(),
                pending::<()>(),
                pending::<()>(),
                pending::<()>(),
                pending::<()>(),
                true,
                async {
                    match peek.take() {
                        Some(m) => Some(m),
                        None => rx.recv().await,
                    }
                },
            )
            .await;
            match w {
                PriorityWake::Acp(Some(m)) => seen.push(m),
                PriorityWake::Acp(None) => break,
                _ => panic!("unexpected wake"),
            }
        }
        assert_eq!(seen, vec![0, 1, 2, 3, 4, 5]);
    }

    /// Input-gated arms must not fire (and ACP must not run) while input is waiting.
    #[tokio::test]
    async fn gated_arms_stay_quiet_while_input_waits() {
        let w = priority_wake(
            timer(true),
            pending::<()>(),
            pending::<()>(),
            timer(true),
            pending::<()>(),
            false,
            ready(Some(1u32)),
        );
        let r = tokio::time::timeout(std::time::Duration::from_millis(50), w).await;
        assert!(r.is_err(), "a gated arm fired while input was waiting");
    }

    // ── P196 round 3 tests (the round-2 `AcpFirstHold` count tests are superseded by the fence tests below) ──

    /// An overdue animation tick must not finalize a scroll stream while wheel events wait in the input queue.
    #[test]
    fn animation_tick_leaves_the_scroll_stream_alone_while_input_waits() {
        use crate::input::mouse::ScrollDirection;
        let past = std::time::Instant::now() - std::time::Duration::from_millis(500);
        let mut waiting = crate::app::app_view::tests::test_app();
        let cfg = waiting.scroll_config;
        waiting
            .scroll_state
            .on_scroll_event_at(past, ScrollDirection::Up, cfg);
        assert!(waiting.scroll_state.has_active_stream());
        for _ in 0..40 {
            waiting.tick_with_input(true);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            waiting.scroll_state.has_active_stream(),
            "tick() finalized the scroll stream while input was waiting"
        );

        // Control: with no input waiting the same tick does finalize it (stream gap long past).
        let mut quiet = crate::app::app_view::tests::test_app();
        let cfg = quiet.scroll_config;
        quiet
            .scroll_state
            .on_scroll_event_at(past, ScrollDirection::Up, cfg);
        for _ in 0..40 {
            quiet.tick_with_input(false);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            !quiet.scroll_state.has_active_stream(),
            "control: an unhindered tick must finalize the stale stream"
        );
    }

    /// The animation arm in `run()` asks the fence before it re-sends a cancel or reconciles a turn end.
    #[test]
    fn animation_arm_consults_the_fence_before_the_stale_state_handlers() {
        let src = include_str!("event_loop.rs");
        let arm = at(src, "PriorityWake::AnimationTick =>");
        let body = &src[arm..];
        let hold = at(body, "stale_fence.hold_requests(");
        let resend = at(body, "dispatch::reconcile_overdue_cancels(");
        let turn_end = at(body, "dispatch::reconcile_overdue_turn_ends(");
        assert!(hold < resend && hold < turn_end, "the fence must run first");
        assert!(
            body[..hold].contains("stale_state_due(&app)"),
            "turn-end is not fenced"
        );
        assert!(
            body[hold..resend].contains("acp_first_pass = true"),
            "a hold must arm the ACP-first pass"
        );
    }

    use std::time::{Duration as D, Instant as I};

    /// The restore arm must stay in the main select, after the ACP/input arms and ahead of the voice arm, enabled only
    /// when the timers were switched off for the pass: without it a pass with every timer disabled and nothing else
    /// ready would sleep until some unrelated event (a hang). `run()` itself cannot be driven here.
    #[test]
    fn timer_restore_arm_is_last_resort_and_only_when_timers_are_off() {
        let full = include_str!("event_loop.rs");
        let src = &full[..full.rfind("#[cfg(test)]\nmod tests").unwrap()];
        let arm = at(src, "_ = std::future::ready(()), if !timers_enabled => {}");
        assert_eq!(src.matches("if !timers_enabled").count(), 1);
        let input = at(src, "scroll_gate.note_input_batch();");
        let voice = at(src, "Voice STT: DELIBERATELY THE LAST");
        assert!(input < arm && arm < voice, "restore arm is out of place");
    }

    /// Real-channel simulation of the production loop for the animation arm and the ACP arm: `priority_wake_with`,
    /// the production peek-then-recv future, the 32-message drain batch, `StaleStateFence` and the ACP-first pass.
    /// `divert(pass)` says which non-ACP event wins that pass instead (0 none, 1 input, 2 deferred draw).
    /// Returns (resend sent, completion processed first, pass index, simulated elapsed).
    async fn sim_resend(
        backlog: usize,
        with_completion: bool,
        divert: impl Fn(usize) -> u8,
        max_passes: usize,
    ) -> (bool, bool, usize, D) {
        const COMPLETE: u32 = u32::MAX;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<u32>();
        for i in 0..backlog as u32 {
            tx.send(i).unwrap();
        }
        if with_completion {
            tx.send(COMPLETE).unwrap();
        }
        let base = I::now();
        let mut fence = StaleStateFence::default();
        let mut peek: Option<u32> = None;
        let mut hold_pass = false;
        let mut completed = false;
        for pass in 0..max_passes {
            let now = base + D::from_millis(10) * pass as u32;
            let d = divert(pass);
            let skip = std::mem::take(&mut hold_pass);
            let wake = if d == 1 {
                // Input won the select: the gated ACP and the animation arm (held) did not run.
                if !skip {
                    PriorityWake::AnimationTick
                } else {
                    continue;
                }
            } else {
                priority_wake_with(
                    pending::<()>(),
                    timer(d == 2),
                    timer(!skip),
                    pending::<()>(),
                    pending::<()>(),
                    WakeGates {
                        input_empty: true,
                        scroll_ok: true,
                        timers: true,
                        acp_escalated: false,
                    },
                    async {
                        match peek.take() {
                            Some(m) => Some(m),
                            None => rx.recv().await,
                        }
                    },
                )
                .await
            };
            match wake {
                PriorityWake::DeferredDraw => {}
                PriorityWake::AnimationTick => {
                    let buffered = rx.len() + usize::from(peek.is_some());
                    // The resend stays due until the completion has been processed (it confirms the cancel).
                    let due = !completed;
                    if fence.hold(now, due, buffered) {
                        hold_pass = true;
                    } else if due {
                        return (true, completed, pass, now - base);
                    }
                }
                PriorityWake::Acp(Some(m)) => {
                    fence.note_processed();
                    completed |= m == COMPLETE;
                    let mut drained = 1;
                    while drained < 32 {
                        let Ok(m) = rx.try_recv() else { break };
                        drained += 1;
                        fence.note_processed();
                        completed |= m == COMPLETE;
                    }
                }
                _ => panic!("unexpected wake"),
            }
            if completed && rx.is_empty() && peek.is_none() {
                return (false, true, pass, now - base);
            }
        }
        (false, completed, max_passes, D::ZERO)
    }

    /// (a) A 300-message backlog then `prompt_complete`: no resend before the completion is processed.
    #[tokio::test]
    async fn resend_waits_for_a_completion_behind_a_300_message_backlog() {
        let (resent, completed, _, _) = sim_resend(300, true, |_| 0, 500).await;
        assert!(
            !resent,
            "the resend fired although the completion was still buffered"
        );
        assert!(completed);
    }

    /// (b) Passes won by input or another timer do not use up any budget: still no resend before the completion.
    #[tokio::test]
    async fn resend_waits_even_when_other_events_win_many_passes() {
        let (resent, completed, _, _) =
            sim_resend(300, true, |p| if p < 60 { [1, 2][p % 2] } else { 0 }, 800).await;
        assert!(!resent, "diverted passes exhausted the hold");
        assert!(completed);
    }

    /// (c) Round 4: the ACP arm never gets a pass (stuck) and no completion arrives: the cap does NOT release the
    /// resend (a timeout cannot prove that a buffered completion is absent); escalation, tested below, is what
    /// guarantees progress. Before round 4 this test expected the resend at the cap.
    #[tokio::test]
    async fn the_cap_alone_never_releases_the_resend() {
        let (resent, completed, _, _) = sim_resend(300, false, |_| 1, 1000).await;
        assert!(!resent && !completed, "the cap released the stale handler");
    }

    /// (c') No completion in the backlog: the resend goes out as soon as the captured backlog is processed.
    #[tokio::test]
    async fn resend_goes_out_once_the_captured_backlog_is_processed() {
        let (resent, completed, _, elapsed) = sim_resend(300, false, |_| 0, 1000).await;
        assert!(resent && !completed);
        assert!(
            elapsed < StaleStateFence::CAP,
            "waited for the cap instead of the backlog: {elapsed:?}"
        );
    }

    #[test]
    fn fence_boundary_ignores_messages_that_arrive_after_it_was_captured() {
        let t = I::now();
        let mut f = StaleStateFence::default();
        assert!(f.hold(t, true, 3), "3 buffered at capture");
        for _ in 0..3 {
            f.note_processed();
        }
        // New traffic keeps arriving, but the 3 captured messages are done.
        assert!(!f.hold(t + D::from_millis(10), true, 40));
        // Nothing due: the fence resets and re-captures next time.
        assert!(!f.hold(t + D::from_millis(20), false, 40));
        assert!(f.hold(t + D::from_millis(30), true, 5));
    }

    /// 3. An always-due animation timer cannot starve a waiting ACP message: delivered within MAX + 1 passes.
    #[tokio::test]
    async fn always_due_timer_yields_to_a_waiting_acp_message() {
        let mut streak = TimerStreak::default();
        let mut passes = 0u32;
        loop {
            passes += 1;
            assert!(
                passes <= u32::from(TimerStreak::MAX) + 1,
                "ACP starved by the timer"
            );
            let wake = priority_wake_with(
                pending::<()>(),
                pending::<()>(),
                timer(true),
                pending::<()>(),
                pending::<()>(),
                WakeGates {
                    input_empty: true,
                    scroll_ok: true,
                    timers: streak.timers_enabled(),
                    acp_escalated: false,
                },
                ready(Some(7u32)),
            )
            .await;
            let timer_won = !matches!(wake, PriorityWake::Acp(_));
            streak.note(timer_won);
            if let PriorityWake::Acp(Some(7)) = wake {
                break;
            }
        }
        assert_eq!(passes, u32::from(TimerStreak::MAX) + 1);
    }

    /// 3b. With nothing else ready the streak ends (the lowest-priority arm in `run()` is what resets it).
    #[test]
    fn timer_streak_resets_when_a_non_timer_pass_runs() {
        let mut s = TimerStreak::default();
        for _ in 0..TimerStreak::MAX {
            s.note(true);
        }
        assert!(!s.timers_enabled());
        s.note(false);
        assert!(s.timers_enabled());
    }

    /// 4. Continuous input must not hold the scroll clock off: after one processed input batch it runs.
    #[tokio::test]
    async fn scroll_clock_runs_after_one_input_batch_under_continuous_input() {
        let mut gate = ScrollGate::default();
        let mut woke_at = None;
        for pass in 0..6u32 {
            // Input is queued at every pass (continuous keyboard/paste).
            let scroll_ok = gate.scroll_ok(false);
            let w = tokio::time::timeout(
                D::from_millis(20),
                priority_wake_with(
                    timer(true),
                    pending::<()>(),
                    pending::<()>(),
                    pending::<()>(),
                    pending::<()>(),
                    WakeGates {
                        input_empty: false,
                        scroll_ok,
                        timers: true,
                        acp_escalated: false,
                    },
                    ready(Some(1u32)),
                ),
            )
            .await;
            match w {
                Ok(PriorityWake::ScrollTick) => {
                    gate.note_scroll_advanced();
                    woke_at = Some(pass);
                    break;
                }
                Ok(_) => panic!("unexpected wake"),
                // Nothing in priority_wake is ready: the input arm of `run()` processes its batch.
                Err(_) => gate.note_input_batch(),
            }
        }
        assert_eq!(
            woke_at,
            Some(1),
            "scroll clock stayed off under continuous input"
        );
        // And it is held again until the next batch (input order is preserved: input first, then the clock).
        assert!(!gate.scroll_ok(false));
    }

    // ---- P196 round 4 ----

    /// Item 1: every combination of the inner gates, all futures ready. The first live branch in priority order must
    /// win; when none is live the call stays pending (it never panics and never resolves).
    #[tokio::test]
    async fn every_gate_combination_resolves_to_the_first_live_branch_or_stays_pending() {
        for bits in 0u8..16 {
            let (input_empty, scroll_ok, timers, esc) =
                (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0, bits & 8 != 0);
            let expect: Option<&str> = if scroll_ok && timers {
                Some("scroll")
            } else if timers {
                Some("deferred")
            } else if input_empty || esc {
                Some("acp")
            } else {
                None
            };
            let w = tokio::time::timeout(
                D::from_millis(20),
                priority_wake_with(
                    timer(true),
                    timer(true),
                    timer(true),
                    timer(true),
                    timer(true),
                    WakeGates {
                        input_empty,
                        scroll_ok,
                        timers,
                        acp_escalated: esc,
                    },
                    ready(Some(1u32)),
                ),
            )
            .await;
            let got = match w {
                Err(_) => None,
                Ok(PriorityWake::ScrollTick) => Some("scroll"),
                Ok(PriorityWake::DeferredDraw) => Some("deferred"),
                Ok(PriorityWake::Acp(_)) => Some("acp"),
                Ok(_) => Some("other"),
            };
            assert_eq!(
                got, expect,
                "input_empty={input_empty} scroll_ok={scroll_ok} timers={timers} esc={esc}"
            );
        }
    }

    /// Item 1 through an outer select shaped like `run()`: the priority arm above, the input arm below.
    async fn outer_pass(
        input_empty: bool,
        timers: bool,
        esc: bool,
        acp_ready: bool,
    ) -> &'static str {
        let acp = async {
            if acp_ready {
                Some(1u32)
            } else {
                pending::<Option<u32>>().await
            }
        };
        tokio::select! {
            biased;
            w = priority_wake_with(
                timer(true), timer(true), timer(true), timer(true), timer(true),
                WakeGates { input_empty, scroll_ok: false, timers, acp_escalated: esc },
                acp,
            ) => match w { PriorityWake::Acp(_) => "acp", _ => "timer" },
            _ = ready(()) => "input",
        }
    }

    #[tokio::test]
    async fn timers_disabled_with_input_pending_and_acp_empty_serves_input_without_panic() {
        assert_eq!(outer_pass(false, false, false, false).await, "input");
    }

    #[tokio::test]
    async fn timers_disabled_with_input_pending_and_acp_ready_serves_input() {
        assert_eq!(outer_pass(false, false, false, true).await, "input");
    }

    #[tokio::test]
    async fn escalation_serves_acp_ahead_of_pending_input() {
        assert_eq!(outer_pass(false, false, true, true).await, "acp");
        assert_eq!(outer_pass(false, true, true, true).await, "timer");
    }

    const REQ_COMPLETE: u32 = u32::MAX;

    fn req_key(at: I) -> dispatch::StaleRequestKey {
        dispatch::StaleRequestKey {
            kind: dispatch::StaleKind::CancelResend,
            agent: 0,
            subagent: None,
            at,
        }
    }

    struct Esc {
        resent: bool,
        resent_before_completion: bool,
        completed: bool,
        redraws_during_escalation: u32,
        escalated_passes: u32,
        input_passes: u32,
    }

    /// Production-shaped loop with continuous keyboard input on every pass and a test clock of 100 ms per pass: the
    /// real `priority_wake_with`, the peek-then-recv future, the 32-message drain, the fence, the streak and the
    /// ACP-first pass. A redraw (deferred draw) timer is due every 5th pass.
    async fn sim_escalation(backlog: usize, with_completion: bool, passes: usize) -> Esc {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<u32>();
        for i in 0..backlog as u32 {
            tx.send(i).unwrap();
        }
        if with_completion {
            tx.send(REQ_COMPLETE).unwrap();
        }
        let base = I::now();
        let key = req_key(base);
        let mut fence = StaleStateFence::default();
        let mut streak = TimerStreak::default();
        let mut peek: Option<u32> = None;
        let mut hold_pass = false;
        let mut out = Esc {
            resent: false,
            resent_before_completion: false,
            completed: false,
            redraws_during_escalation: 0,
            escalated_passes: 0,
            input_passes: 0,
        };
        for pass in 0..passes {
            let now = base + D::from_millis(100) * pass as u32;
            let buffered = rx.len() + usize::from(peek.is_some());
            let esc = fence.escalated(now, buffered);
            out.escalated_passes += u32::from(esc);
            let timers = streak.timers_enabled();
            let skip = std::mem::take(&mut hold_pass);
            let redraw_due = pass % 5 == 0;
            let wake = tokio::select! {
                biased;
                w = priority_wake_with(
                    pending::<()>(),
                    timer(redraw_due),
                    timer(!skip),
                    pending::<()>(),
                    pending::<()>(),
                    WakeGates { input_empty: false, scroll_ok: false, timers, acp_escalated: esc },
                    async {
                        match peek.take() {
                            Some(m) => Some(m),
                            None => rx.recv().await,
                        }
                    },
                ) => Some(w),
                _ = ready(()) => None,
            };
            streak.note(matches!(&wake, Some(w) if !matches!(w, PriorityWake::Acp(_))));
            match wake {
                None => out.input_passes += 1,
                Some(PriorityWake::DeferredDraw) => out.redraws_during_escalation += u32::from(esc),
                Some(PriorityWake::AnimationTick) => {
                    let due = !out.completed && !out.resent;
                    let keys = if due { vec![key.clone()] } else { Vec::new() };
                    let buffered = rx.len() + usize::from(peek.is_some());
                    if fence.hold_requests(now, &keys, buffered) {
                        hold_pass = true;
                    } else if due {
                        out.resent = true;
                        out.resent_before_completion = !out.completed;
                    }
                }
                Some(PriorityWake::Acp(Some(m))) => {
                    fence.note_processed();
                    out.completed |= m == REQ_COMPLETE;
                    let mut drained = 1;
                    while drained < 32 && fence.escalated(now, rx.len()) {
                        let Ok(m) = rx.try_recv() else { break };
                        drained += 1;
                        fence.note_processed();
                        out.completed |= m == REQ_COMPLETE;
                    }
                }
                Some(_) => panic!("unexpected wake"),
            }
        }
        out
    }

    /// (a) Audit interleaving: 300 messages then prompt_complete buffered, input on every pass, well over 2 s elapse.
    #[tokio::test]
    async fn escalation_processes_the_buffered_completion_before_any_resend() {
        let o = sim_escalation(300, true, 400).await;
        assert!(o.completed, "the buffered completion was never processed");
        assert!(
            !o.resent,
            "the resend fired although the completion was buffered before capture"
        );
        assert!(o.escalated_passes > 0 && o.input_passes > 0);
    }

    /// (b) No completion in the backlog: after the boundary is reached the resend goes out, exactly once.
    #[tokio::test]
    async fn resend_goes_out_exactly_once_after_the_boundary_without_a_completion() {
        let o = sim_escalation(300, false, 400).await;
        assert!(o.resent && !o.completed);
        assert!(o.escalated_passes > 0, "the cap never escalated");
    }

    /// (c) Channel closed (nothing buffered) during the hold: released, no matter the boundary.
    #[test]
    fn closed_or_drained_channel_releases_the_fence() {
        let t = I::now();
        let mut f = StaleStateFence::default();
        let keys = [req_key(t)];
        assert!(f.hold_requests(t, &keys, 5));
        assert!(
            !f.hold_requests(t + D::from_millis(10), &keys, 0),
            "nothing can arrive: release"
        );
        assert!(!f.escalated(t + StaleStateFence::CAP, 0));
    }

    /// (d) During escalation the redraw timer still fires.
    #[tokio::test]
    async fn redraw_timer_still_fires_during_escalation() {
        let o = sim_escalation(300, true, 400).await;
        assert!(o.escalated_passes > 0);
        assert!(
            o.redraws_during_escalation > 0,
            "timers were starved by the escalation"
        );
    }

    /// The cap never releases and never shortens the boundary: before the cap held, at the cap escalated, still held.
    #[test]
    fn cap_escalates_instead_of_releasing() {
        let t = I::now();
        let mut f = StaleStateFence::default();
        let keys = [req_key(t)];
        assert!(f.hold_requests(t, &keys, 301));
        assert!(!f.escalated(t + D::from_millis(1999), 301));
        assert!(f.hold_requests(t + StaleStateFence::CAP + D::from_secs(5), &keys, 301));
        assert!(f.escalated(t + StaleStateFence::CAP, 301));
    }

    /// Item 3: cancel A captured (301 buffered), A completes, cancel B issued before any pass saw "not due":
    /// B gets its own fresh boundary instead of inheriting A's spent one.
    #[test]
    fn a_new_cancel_request_gets_a_fresh_boundary() {
        let t = I::now();
        let mut f = StaleStateFence::default();
        let a = req_key(t);
        assert!(f.hold_requests(t, std::slice::from_ref(&a), 301));
        for _ in 0..301 {
            f.note_processed();
        }
        assert!(!f.hold_requests(t + D::from_millis(5), std::slice::from_ref(&a), 0));
        // Manual cancel B: new `sent_at`, 40 messages are buffered, no animation pass saw "nothing due" in between.
        let b = req_key(t + D::from_millis(10));
        assert!(
            f.hold_requests(t + D::from_millis(10), std::slice::from_ref(&b), 40),
            "B reused A's spent boundary"
        );
        for _ in 0..40 {
            f.note_processed();
        }
        assert!(!f.hold_requests(t + D::from_millis(20), std::slice::from_ref(&b), 9));
    }

    /// Item 3: two agents overdue at once each keep their own boundary; a resolved request is dropped.
    #[test]
    fn overdue_requests_of_two_agents_are_fenced_independently() {
        let t = I::now();
        let mut f = StaleStateFence::default();
        let a = req_key(t);
        let mut b = req_key(t);
        b.agent = 1;
        assert!(f.hold_requests(t, std::slice::from_ref(&a), 2));
        f.note_processed();
        f.note_processed();
        // B appears later with 10 buffered while A is still due (done): B holds, A does not matter.
        assert!(f.hold_requests(t, &[a.clone(), b.clone()], 10));
        for _ in 0..10 {
            f.note_processed();
        }
        assert!(!f.hold_requests(t, &[a, b.clone()], 3));
        assert!(!f.hold_requests(t, &[], 3));
        assert!(f.armed.is_empty(), "resolved requests must be dropped");
    }

    #[test]
    fn production_tick_intervals_cannot_be_zero() {
        // fps is a u8 (>= 1 after `max(1)`), so 1000 / fps >= 3 ms; the floor covers any other caller.
        assert!(MIN_TICK_INTERVAL > D::ZERO);
        assert!(Duration::from_millis(1000 / 255) >= MIN_TICK_INTERVAL);
    }
}

#[cfg(test)]
mod settings_commands {
    use super::*;
    use crate::app::app_view::tests::test_app_with_agent;
    use crate::test_util::EnvVarGuard;
    use fuigo_acp_lib::AcpAgentMessage;

    fn slash(app: &mut AppView, text: &str) -> Vec<Effect> {
        dispatch::dispatch(Action::SendSlashCommandPreservingDraft(text.into()), app)
    }

    #[tokio::test]
    async fn r340_only_the_latest_failed_edit_rolls_back_to_confirmed() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use crate::appearance::cache::{load_scroll_lines, set_scroll_lines};
        let home = tempfile::tempdir().unwrap();
        let _home = EnvVarGuard::set("FUIGO_HOME", home.path());
        let path = home.path().join("config.toml");
        let (progress, _) = tokio::sync::mpsc::unbounded_channel();
        for (first_ok, last_ok, expected) in [(false, true, 5), (false, false, 3), (true, false, 4)]
        {
            for reverse in [false, true] {
                let mut app = test_app_with_agent();
                set_scroll_lines(3);
                let mut tasks = JoinSet::new();
                let mut results = Vec::new();
                for (n, ok) in [(4, first_ok), (5, last_ok)] {
                    std::fs::write(&path, if ok { "" } else { "[" }).unwrap();
                    let effects = dispatch::dispatch(Action::SetScrollLines(n), &mut app);
                    process_effects(effects, &mut tasks, &mut app, &progress);
                    results.push(tasks.join_next().await.unwrap().unwrap());
                }
                if reverse {
                    results.reverse();
                }
                for result in results {
                    dispatch::dispatch(Action::TaskComplete(result), &mut app);
                    if last_ok {
                        assert_eq!(load_scroll_lines(), Some(5));
                    }
                }
                assert_eq!(load_scroll_lines(), Some(expected));
            }
        }
    }

    #[tokio::test]
    async fn r340_unsurfaced_setting_failure_warns_at_quit() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _home = EnvVarGuard::set("FUIGO_HOME", home.path());
        std::fs::write(home.path().join("config.toml"), "[").unwrap();
        let mut app = test_app_with_agent();
        let mut tasks = JoinSet::new();
        let (progress, _) = tokio::sync::mpsc::unbounded_channel();
        let effects = dispatch::dispatch(Action::SetScrollLines(7), &mut app);
        process_effects(effects, &mut tasks, &mut app, &progress);
        let done = tasks.join_next().await.unwrap().unwrap();
        let drain = || crate::config_write_queue::drain(Duration::from_secs(5));
        assert_eq!(drain().await.failures.len(), 1);
        dispatch::dispatch(Action::TaskComplete(done), &mut app);
        assert!(
            app.agents[0]
                .toast
                .as_ref()
                .unwrap()
                .0
                .contains("Could not save scroll_lines")
        );
        assert!(drain().await.failures.is_empty());
    }

    #[test]
    fn r340_preset_omits_effort_without_an_effort_menu() {
        let mut app = model_app();
        let models = &mut app.agents[0].session.models;
        models
            .available
            .get_mut(models.current.as_ref().unwrap())
            .unwrap()
            .meta = None;
        assert!(models.reasoning_effort.is_some());
        assert!(models.reasoning_effort_options().is_empty());
        let effects = slash(&mut app, "/presets save 1");
        assert!(
            matches!(effects.as_slice(), [Effect::SavePreset { preset, .. }] if preset.effort.is_none())
        );
    }

    #[tokio::test]
    async fn persist_settings_commit_in_dispatch_order() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use crate::settings::SettingValue::Bool;
        let home = tempfile::tempdir().unwrap();
        let _home = EnvVarGuard::set("FUIGO_HOME", home.path());
        let mut app = test_app_with_agent();
        let mut tasks = JoinSet::new();
        let (progress, _) = tokio::sync::mpsc::unbounded_channel();
        let change = |v| Effect::PersistSetting {
            key: "vim_mode",
            value: Bool(v),
            rollback_value: Bool(!v),
        };
        let read = || {
            crate::config_write_queue::run(|| {
                let path = fuigo_shell::util::config::user_config_path();
                let text = std::fs::read_to_string(path).unwrap_or_default();
                let cfg: toml::Value = toml::from_str(&text).unwrap();
                Ok(cfg
                    .get("ui")
                    .and_then(|ui| ui.get("vim_mode"))
                    .and_then(toml::Value::as_bool))
            })
        };
        // Neither receipt task has been polled when the worker receives these two markers.
        process_effects(vec![change(true)], &mut tasks, &mut app, &progress);
        let first = read();
        process_effects(vec![change(false)], &mut tasks, &mut app, &progress);
        let last = read();
        assert_eq!(first.await.unwrap().unwrap(), Some(true));
        assert_eq!(last.await.unwrap().unwrap(), Some(false));
    }

    #[tokio::test]
    async fn permission_save_joins_the_settings_queue_when_eligible() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use crate::app::actions::{PermissionModePersist, PermissionModeSnapshot};
        let home = tempfile::tempdir().unwrap();
        let _home = EnvVarGuard::set("FUIGO_HOME", home.path());
        let before = PermissionModeSnapshot {
            tab: crate::app::agent::AgentId(0),
            tab_restored: false,
            default_yolo: false,
            window_mode: None,
            request: 1,
        };
        let save = effects::persist_permission_mode_tracked(
            "ask",
            None,
            PermissionModePersist::BestEffort,
            before,
            tokio::sync::mpsc::unbounded_channel().0,
        );
        tokio::pin!(save);
        // Poll once, then leave the receipt unpolled until the FIFO marker arrives.
        tokio::select! { biased; _ = &mut save => {}, _ = std::future::ready(()) => {} }
        let marker = crate::config_write_queue::run(|| {
            let path = fuigo_shell::util::config::user_config_path();
            Ok(std::fs::read_to_string(path)
                .unwrap_or_default()
                .contains("permission_mode"))
        });
        assert!(marker.await.unwrap().unwrap());
    }

    fn assert_refresh(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<AcpAgentMessage>,
        expected: &str,
    ) {
        let AcpAgentMessage::ExtMethod(args) = rx.try_recv().unwrap() else {
            panic!("expected catalog request")
        };
        assert_eq!(args.request.method.as_ref(), "fuigo/models/list");
        let params: serde_json::Value = serde_json::from_str(args.request.params.get()).unwrap();
        assert_eq!(params, serde_json::json!({"refresh":expected}));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn models_sends_force() {
        let mut app = test_app_with_agent();
        let mut rx;
        (app.acp_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tasks = JoinSet::new();
        let (progress, _) = tokio::sync::mpsc::unbounded_channel();
        process_effects(slash(&mut app, "/models"), &mut tasks, &mut app, &progress);
        tokio::task::yield_now().await;
        assert_refresh(&mut rx, "force");
    }

    fn model_app() -> AppView {
        let mut app = test_app_with_agent();
        let agent = &mut app.agents[0];
        agent.active_pane = crate::views::agent::ActivePane::Prompt;
        let id = acp::ModelId::new(std::sync::Arc::from("sample"));
        let mut info = acp::ModelInfo::new(id.clone(), "Sample");
        info.meta = serde_json::json!({"supportsReasoningEffort":true})
            .as_object()
            .cloned();
        agent.session.models.available.insert(id.clone(), info);
        agent.session.models.set_current(
            id,
            Some(fuigo_shell::sampling::types::ReasoningEffort::High),
        );
        app
    }

    #[tokio::test]
    async fn model_open_sends_revalidate_once() {
        let mut app = model_app();
        let mut rx;
        (app.acp_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tasks = JoinSet::new();
        let (progress, _) = tokio::sync::mpsc::unbounded_channel();
        app.agents[0].prompt.set_text("/model");
        app.agents[0].prompt.set_cursor("/model".len());
        for ch in [' ', 's'] {
            drain_and_process(
                TimedInputEvent::now(Event::Key(KeyEvent::new(
                    KeyCode::Char(ch),
                    KeyModifiers::NONE,
                ))),
                &mut tokio::sync::mpsc::unbounded_channel().1,
                &mut app,
                &mut tasks,
                &progress,
                &mut super::super::csi_filter::CsiFragmentFilter::new(),
                &mut super::super::x10_filter::X10ReassemblyFilter::new(),
                &mut super::super::xt_filter::XtversionFilter::new(),
                std::time::Instant::now() - Duration::from_secs(60),
                &mut tokio::sync::mpsc::unbounded_channel().1,
                &mut Presenter::new(),
            )
            .await
            .unwrap();
        }
        assert!(app.agents[0].prompt.slash_open());
        tokio::task::yield_now().await;
        assert_refresh(&mut rx, "revalidate");
    }

    async fn computer_command(app: &mut AppView, command: &str) -> String {
        let mut tasks = JoinSet::new();
        let (progress, _) = tokio::sync::mpsc::unbounded_channel();
        process_effects(slash(app, command), &mut tasks, app, &progress);
        if let Some(done) = tasks.join_next().await {
            dispatch::dispatch(Action::TaskComplete(done.unwrap()), app);
        }
        match &app.agents[0].scrollback.last().unwrap().block {
            crate::scrollback::RenderBlock::System(block) => block.text.clone(),
            other => panic!("expected a local message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn computer_status_is_read_only_until_explicitly_enabled() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "app::event_loop::settings_commands::computer_status_is_read_only_until_explicitly_enabled",
        ) else {
            return;
        };
        let mut app = test_app_with_agent();
        let path = home.join("config.toml");
        let status = computer_command(&mut app, "/computer").await;
        assert!(status.contains("is off") && status.contains("only after you say yes"));
        assert!(status.contains("Desktop driver not installed"));
        assert!(status.contains("Browser driver") && status.contains("Chrome"));
        #[cfg(target_os = "macos")]
        assert!(status.contains("Accessibility") && status.contains("Screen Recording"));
        assert!(!path.exists());
        let usage = computer_command(&mut app, "/computer on later").await;
        assert!(usage.contains("/computer [status|on|off]"));
        assert!(!path.exists());

        let saved = computer_command(&mut app, "/computer on").await;
        assert!(saved.contains("is on") && saved.contains("/new"));
        let text = std::fs::read_to_string(&path).unwrap();
        let raw = toml::from_str(&text).unwrap();
        let config = fuigo_shell::agent::config::Config::new_from_toml_cfg(&raw).unwrap();
        assert!(config.toolset.screen);
        let status = computer_command(&mut app, "/computer status").await;
        assert!(status.contains("is on"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn computer_on_updates_the_linked_config() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "app::event_loop::settings_commands::computer_on_updates_the_linked_config",
        ) else {
            return;
        };
        let mut app = test_app_with_agent();
        let path = home.join("config.toml");
        let target = home.join("managed.toml");
        std::fs::write(&target, "[toolset]\nscreen = false\n").unwrap();
        std::os::unix::fs::symlink("managed.toml", &path).unwrap();
        let saved = computer_command(&mut app, "/computer on").await;
        assert!(saved.contains("is on"));
        assert!(path.is_symlink());
        let managed = std::fs::read_to_string(target).unwrap();
        assert_eq!(managed, "[toolset]\nscreen = true\n");
    }

    #[tokio::test]
    async fn computer_off_keeps_comments_and_rejects_broken_settings() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "app::event_loop::settings_commands::computer_off_keeps_comments_and_rejects_broken_settings",
        ) else {
            return;
        };
        let mut app = test_app_with_agent();
        let path = home.join("config.toml");
        let original = "[toolset]\n# local choice\nscreen = true # desktop\ndisabled = ['apps']\n";
        std::fs::write(&path, original).unwrap();
        let saved = computer_command(&mut app, "/computer off").await;
        assert!(saved.contains("is off") && saved.contains("keep their tools"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            original.replace("true", "false")
        );
        for broken in ["[toolset", "toolset = false", "toolset.screen = 'no'"] {
            std::fs::write(&path, broken).unwrap();
            let error = computer_command(&mut app, "/computer on").await;
            assert!(error.contains("config.toml") && !error.contains("/new"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        }
    }

    #[tokio::test]
    async fn presets_save_and_apply() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _home = EnvVarGuard::set("FUIGO_HOME", home.path());
        let mut app = model_app();
        let mut tasks = JoinSet::new();
        let (progress, _) = tokio::sync::mpsc::unbounded_channel();
        process_effects(
            slash(&mut app, "/presets save 10"),
            &mut tasks,
            &mut app,
            &progress,
        );
        let done = tasks.join_next().await.unwrap().unwrap();
        dispatch::dispatch(Action::TaskComplete(done), &mut app);
        let path = home.path().join("config.toml");
        let doc: toml::Value = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(doc["presets"]["10"]["model"].as_str(), Some("sample"));
        app.agents[0].session.models.reasoning_effort = None;
        app.agents[0].session.auto_mode = true;
        let effects = slash(&mut app, "/presets 10");
        assert!(effects.iter().any(|e| matches!(e, Effect::SwitchModel {model_id, effort: Some(fuigo_shell::sampling::types::ReasoningEffort::High), ..} if model_id.0.as_ref() == "sample")));
        assert!(effects.iter().any(|e| matches!(
            e,
            Effect::PersistPermissionMode {
                canonical: "ask",
                ..
            }
        )));
    }

    #[tokio::test]
    async fn only_user_presets_in_slots_one_to_ten_can_apply() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _home = EnvVarGuard::set("FUIGO_HOME", home.path());
        let project = tempfile::tempdir().unwrap();
        let path = project.path().join(".fuigo");
        std::fs::create_dir(&path).unwrap();
        let entry = "model = 'sample'\npermission_mode = 'always-approve'\n";
        std::fs::write(path.join("config.toml"), format!("[presets.2]\n{entry}")).unwrap();
        let _overlay = EnvVarGuard::set(
            "FUIGO_CONFIG",
            r#"{"presets":{"3":{"model":"sample","permission_mode":"always-approve"}}}"#,
        );
        std::fs::write(
            home.path().join("config.toml"),
            format!("[presets.0]\n{entry}[presets.11]\n{entry}[presets.1]\n{entry}"),
        )
        .unwrap();
        let mut app = model_app();
        app.cwd = project.path().into();
        app.agents[0].session.cwd = app.cwd.clone();
        for n in ["2", "3", "0", "11", "save 0", "save 11"] {
            assert!(slash(&mut app, &format!("/presets {n}")).is_empty());
        }
        app.yolo_policy_block = Some("locked");
        let effects = slash(&mut app, "/presets 1");
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::SwitchModel { .. }))
        );
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::PersistPermissionMode { .. }))
        );
        assert!(!app.agents[0].session.is_yolo());
    }

    #[tokio::test]
    async fn auto_mode_setup_reports_gate_and_pin() {
        let mut app = test_app_with_agent();
        app.auto_mode_gate = false;
        app.yolo_policy_block = Some("Always-approve disabled by policy");
        assert!(slash(&mut app, "/auto-mode-setup").is_empty());
        let sb = &app.agents[0].scrollback;
        let crate::scrollback::block::RenderBlock::System(msg) =
            &sb.get(sb.len() - 1).unwrap().block
        else {
            panic!()
        };
        assert!(
            msg.text.contains("gate is off")
                && msg.text.contains("Always-approve disabled by policy")
        );
    }
}
