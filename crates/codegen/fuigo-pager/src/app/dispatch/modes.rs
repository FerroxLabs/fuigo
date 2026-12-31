//! Plan, yolo, auto, and permission mode transitions and toasts.

use super::ctx::{NO_SESSION_NOTICE, with_active_agent};
use super::queue::{maybe_drain_queue, note_peek_page_flip};
use super::settings::ui::{refresh_open_settings_modals, save_success_toast};
use crate::app::actions::Effect;
use crate::app::agent::{QueueEntryKind, QueuedPrompt};
use crate::app::agent_view::AgentView;
use crate::app::app_view::{ActiveView, AppView};
use agent_client_protocol as acp;
use fuigo_telemetry::session_ctx::log_event;

/// Show the current plan: if a plan file exists, open it in the preview overlay popover.
/// If no plan has been written yet, show a toast.
///
/// Delegates to `AgentView::show_plan_preview()`, which reads the session's `plan.md` from its session artifacts directory.
pub(super) fn dispatch_show_plan(app: &mut AppView) -> Vec<Effect> {
    with_active_agent(app, |agent| {
        if agent.plan_approval_view.is_some() {
            agent.reopen_plan_approval();
        } else {
            agent.show_plan_preview();
        }
    });
    vec![]
}

/// Enter plan mode via `/plan`.
///
/// When not in plan mode: emits `SetSessionMode` (or `SetModeThenPrompt` if a description is provided).
/// When already in plan mode: no-op with toast.
/// Use `/view-plan` to open the current saved plan preview.
///
/// When a description is present, the mode switch and prompt send must be ordered.
/// The mode switch ACP call must complete before the prompt is dispatched.
/// `SetModeThenPrompt` bundles both into a single spawned task to guarantee this ordering.
pub(super) fn dispatch_enter_plan_mode(
    app: &mut AppView,
    description: Option<String>,
) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };

    let in_plan = agent.plan_mode_pending.unwrap_or(agent.plan_mode_active);
    if in_plan {
        app.show_toast("Already in plan mode. Use /view-plan to view the current plan.");
        return vec![];
    }

    let agent = app.agents.get_mut(&id).unwrap();
    let Some(session_id) = agent.session.session_id.clone() else {
        agent.show_toast(NO_SESSION_NOTICE);
        return vec![];
    };

    // Set optimistic pending state (same pattern as dispatch_cycle_mode).
    agent.plan_mode_pending = Some(true);
    agent.permission_before_plan = None;
    tracing::info!("Plan mode entered via /plan slash command");

    let mode_id = acp::SessionModeId::new("plan");

    if let Some(desc) = description {
        // Enqueue and drain: maybe_drain_queue does all synchronous turn setup (scrollback, start_turn, prompt_id) and returns a SendPrompt
        // We combine it with the mode switch into a single sequential effect so the mode switch completes before the prompt is sent
        // The description is a plain prompt: capture composer-recognized tokens like the normal submit path
        // Offsets are recomputed against `desc` since the leading `/plan ` was stripped
        let skill_token_ranges = agent
            .prompt
            .slash_controller
            .recognized_token_ranges(&desc, &agent.session.models);
        agent
            .session
            .enqueue_prompt_with_skill_tokens(desc.into(), skill_token_ranges);
        let drain = maybe_drain_queue(agent, &mut app.pending_image_notices);
        note_peek_page_flip(app, id, drain.page_flip_entry);
        let mut effects = Vec::with_capacity(1);
        for eff in drain.effects {
            match eff {
                Effect::SendPrompt {
                    agent_id,
                    text,
                    prompt_id,
                    skill_token_ranges,
                    ..
                } => {
                    effects.push(Effect::SetModeThenPrompt {
                        session_id: session_id.clone(),
                        mode_id: mode_id.clone(),
                        agent_id,
                        text,
                        prompt_id,
                        skill_token_ranges,
                    });
                }
                other => effects.push(other),
            }
        }
        // If drain was empty (not idle), emit only the mode switch; the prompt stays queued and will drain naturally when the agent idles
        if effects.is_empty() {
            effects.push(Effect::SetSessionMode {
                session_id,
                mode_id,
            });
        }
        effects
    } else {
        vec![Effect::SetSessionMode {
            session_id,
            mode_id,
        }]
    }
}

/// Set plan mode (on / off).
/// PAGER-owned and ACP-mediated, per-session.
///
/// Optimistic flow: captures effective state (`pending.or(active)`), sets `plan_mode_pending`, refreshes modals, and toasts.
/// It then emits `Effect::SetSessionMode`.
/// Shell confirms via `CurrentModeUpdate`.
///
/// No explicit rollback: `SetSessionMode` has no failure path.
/// If the ACP transport drops, `plan_mode_pending` stays set until the next `CurrentModeUpdate` or session restart.
///
/// Idempotent: same value toasts but skips the ACP round-trip.
pub(super) fn set_plan_mode(
    app: &mut AppView,
    kind: crate::app::actions::PlanModeKind,
) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };

    let Some(session_id) = agent.session.session_id.clone() else {
        agent.show_toast(NO_SESSION_NOTICE);
        return vec![];
    };

    // Effective state: prefer optimistic pending over confirmed active
    // Mirrors `dispatch_cycle_mode`'s `in_plan` read so rapid toggles don't double-send
    let prev = agent.plan_mode_pending.unwrap_or(agent.plan_mode_active);
    let new = kind.to_bool();

    // Idempotent: toast but skip the ACP round-trip.
    if prev == new {
        app.show_toast(&plan_mode_toast(kind));
        return vec![];
    }

    // Optimistic mutation: pager-side pending flag, then UI feedback, then effect
    // The shell's `CurrentModeUpdate` broadcast will confirm and clear `plan_mode_pending` via `detect_plan_mode_change`
    agent.plan_mode_pending = Some(new);
    let restore = if new {
        agent.permission_before_plan = None;
        None
    } else {
        agent.take_permission_restore()
    };
    refresh_open_settings_modals(app);
    app.show_toast(&plan_mode_toast(kind));

    tracing::info!(
        target: "settings",
        key = "plan_mode",
        value = new,
        "setting changed",
    );

    // OFF targets `SessionMode::Default`, not the user's prior mode.
    // If the user was in `Ask` (shell-injection only), that preference is silently dropped
    // See `PLAN_MODE_CHOICES` in `settings/defs.rs`
    let mode_id = acp::SessionModeId::new(if new {
        fuigo_tools::types::SessionMode::Plan.as_id()
    } else {
        fuigo_tools::types::SessionMode::Default.as_id()
    });

    let mut effects = vec![Effect::SetSessionMode {
        session_id,
        mode_id,
    }];
    if let Some(kind) = restore {
        effects.extend(set_permission_mode(app, kind));
    }
    effects
}

/// Format the `Plan mode` toast.
/// Non-destructive in both directions (unlike YOLO), so both ON and OFF use the uniform ✓ glyph.
/// Uses lowercase "on"/"off" via `save_success_toast`.
fn plan_mode_toast(kind: crate::app::actions::PlanModeKind) -> String {
    save_success_toast("Plan mode", kind.to_bool())
}

/// The single gate for client paths that ENABLE always-approve: `Some(reason)` iff `enabling` and the pin (`app.yolo_policy_block`) is set.
/// Every enabling path routes through here (or [`refuse_if_yolo_locked`]) so new paths stay gated by default; callers must NOT persist on a refusal.
pub(super) fn yolo_enable_blocked(app: &AppView, enabling: bool) -> Option<&'static str> {
    if enabling {
        app.yolo_policy_block
    } else {
        None
    }
}

/// `Vec<Effect>` wrapper for the persisting setters: on a refusal, toast and return `Some(vec![])` (no persist); `None` means proceed.
fn refuse_if_yolo_locked(app: &mut AppView, enabling: bool) -> Option<Vec<Effect>> {
    let warning = yolo_enable_blocked(app, enabling)?;
    app.show_toast(warning);
    Some(vec![])
}

/// Canonical "auto wins only when yolo is off" precedence.
/// The single source of truth for the yolo-over-auto rule, applied at every reconnect, session-seed, and auth-meta call site.
/// Callers pass the already-resolved auto signal (a per-session flag or a `permission_mode == Some("auto")` test).
pub(crate) fn effective_auto(yolo: bool, auto: bool) -> bool {
    !yolo && auto
}

/// When the auto gate is off, force the displayed permission mode off Auto and clear every agent's per-session auto flag.
/// The UI / Shift+Tab cycle / settings snapshot and each tab's badge then never show Auto while the feature is disabled.
/// Shared by the startup reconcile and the mid-session kill-switch.
/// Clearing every agent (not just when the global mirror still reads "auto") matters: each tab keeps its own mode.
pub(crate) fn downgrade_displayed_auto_if_gated(app: &mut AppView) {
    if app.auto_mode_gate {
        return;
    }
    for agent in app.agents.values_mut() {
        agent.session.auto_mode = false;
    }
    if let Some(dashboard) = app.dashboard.as_mut()
        && dashboard.pending_mode == crate::views::dashboard::DashboardDispatchMode::Auto
    {
        dashboard.pending_mode = crate::views::dashboard::DashboardDispatchMode::Normal;
    }
    if app.current_ui.permission_mode.as_deref() == Some("auto") {
        app.current_ui.permission_mode = Some("ask".into());
        note_window_changed(app);
    }
}

/// The window default was tightened outside a mode change (a pushed default, the Auto gate), which saves nothing:
/// a change sent before now no longer saves a looser window default.
pub(crate) fn note_window_changed(app: &mut AppView) {
    let next = NEXT_MODE_REQUEST.load(std::sync::atomic::Ordering::Relaxed);
    let window = if app.default_yolo {
        "always-approve"
    } else {
        app.current_ui
            .permission_mode
            .as_deref()
            .and_then(crate::app::actions::PermissionModeKind::from_canonical)
            .map_or("ask", |kind| kind.as_canonical())
    };
    crate::app::actions::ModeSaves::lock(&app.confirmed_modes.saves()).note_tightened(next, window);
}

/// A tab closed or bound to another session voids the changes it sent before (their confirm applies nothing of
/// the window default); their save tasks check the void right before they write.
pub(super) fn void_unbound_mode_changes(app: &mut AppView) {
    let next = NEXT_MODE_REQUEST.load(std::sync::atomic::Ordering::Relaxed);
    let agents = &app.agents;
    app.mode_change_bound.retain(|tab, bound| {
        let still = agents.get(tab).and_then(|a| a.session.session_id.as_ref()) == Some(&bound.0);
        if !still {
            bound.1.fetch_max(next, std::sync::atomic::Ordering::SeqCst);
        }
        still
    });
}

/// Whether a newly created session should start with the Auto display flag set: the gate is on, the current UI mode is Auto, and yolo is not winning.
/// Mirrors the canonical `auto && !yolo` precedence used on the wire (`ClientCapabilities` / `SessionFlags`).
/// The `auto_mode_gate` check is defense-in-depth so a stale `current_ui == "auto"` can never seed a new session into Auto when gated off.
pub(super) fn inherit_auto_mode(app: &AppView) -> bool {
    app.auto_mode_gate
        && effective_auto(
            app.default_yolo,
            app.current_ui.permission_mode.as_deref() == Some("auto"),
        )
}

/// Keep the active session's `auto_mode` display flag in lockstep with the applied canonical permission mode.
/// The canonical (`app.current_ui.permission_mode`) is the single value every mode-change path finalizes.
/// The cycle, the settings setter, and the rollback all write it.
/// Deriving the flag from it (and clearing it under yolo, which wins) keeps the prompt "auto" indicator correct.
/// It stays right no matter which path applied the mode.
pub(super) fn sync_active_auto_flag(app: &mut AppView) {
    let is_auto = app.current_ui.permission_mode.as_deref() == Some("auto");
    if let ActiveView::Agent(id) = app.active_view
        && let Some(agent) = app.agents.get_mut(&id)
    {
        // The user set this tab's mode, so the window default follows it again.
        app.mode_from_session.remove(&id);
        agent.session.auto_mode = effective_auto(agent.session.is_yolo(), is_auto);
    }
    // Keep `/auto` feature-gate visibility in lockstep across slash surfaces.
    app.sync_permission_mode_slash_gate();
}

/// State-only `permission_mode` (YOLO) mutation of the active tab and the window default (a window-level change).
/// Flips to ON are refused while the pin is set.
pub(super) fn set_yolo_mode_inner(app: &mut AppView, new: bool) {
    if yolo_enable_blocked(app, new).is_some() {
        tracing::warn!("always-approve enable blocked by managed policy");
        return;
    }
    // Global mirrors update unconditionally (even if the user navigated away from the agent mid-rollback)
    // Per-agent state is gated below
    app.default_yolo = new;
    app.permission_mode_from_soft_default = false;
    // Write-only mirror; see fn doc-comment
    app.current_ui.permission_mode = Some(if new { "always-approve" } else { "ask" }.to_string());

    let ActiveView::Agent(id) = app.active_view else {
        return;
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return;
    };

    let previous_state = agent.session.is_yolo();

    // Drain ordering invariant: flag flip BEFORE the drain (see fn doc-comment)
    // Do NOT reorder these without re-reading the contract
    agent.session.yolo_mode = new;
    finish_yolo_flip(agent, previous_state, new);
}

/// After a tab's yolo flag flipped to `new`: on, drain its queued permissions; on a real change, log it.
fn finish_yolo_flip(
    agent: &mut crate::app::agent_view::AgentView,
    previous_state: bool,
    new: bool,
) {
    if new {
        let front = agent.permission_queue.front().map(|p| p.id);
        for perm in std::mem::take(&mut agent.permission_queue) {
            if crate::app::acp_handler::screen_question(&perm.request.request) {
                agent.permission_queue.push_back(perm);
                continue;
            }
            if let Some(allow) = perm
                .options
                .iter()
                .find(|o| o.kind == acp::PermissionOptionKind::AllowOnce)
            {
                perm.request
                    .response_tx
                    .send(Ok(acp::RequestPermissionResponse::new(
                        acp::RequestPermissionOutcome::Selected(
                            acp::SelectedPermissionOutcome::new(allow.option_id.clone()),
                        ),
                    )))
                    .ok();
            } else {
                perm.request
                    .response_tx
                    .send(Ok(acp::RequestPermissionResponse::new(
                        acp::RequestPermissionOutcome::Cancelled,
                    )))
                    .ok();
            }
        }
        if front.is_none() || front != agent.permission_queue.front().map(|p| p.id) {
            super::permissions::resolve_permission_queue_transition(agent);
        }
    }

    // Telemetry and tracing fire only on a real state change
    if previous_state != new {
        fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::YoloToggled {
            enabled: new,
            previous_state,
            trigger: fuigo_telemetry::events::YoloTrigger::Pager,
        });
        tracing::info!(target: "settings", key = "permission_mode", value = new, "setting changed");
    }
}

/// The banner name of a canonical permission mode.
fn mode_banner_name(canonical: &str) -> &'static str {
    match canonical {
        "always-approve" => "Always-Approve",
        "auto" => "Auto",
        _ => "Normal",
    }
}

/// R-140 ("loosen waits, tighten instant"): when a change of tab `id` (in `tab_mode`) to `canonical` loosens the tab or
/// the window default, apply only the part it tightens, show the change as pending, and return true; the caller then
/// skips its own apply. The loosened part applies on a confirmed result ([`apply_confirmed_loosening`]).
fn pend_loosening(
    app: &mut AppView,
    id: crate::app::agent::AgentId,
    canonical: &'static str,
    tab_mode: &'static str,
    before: &crate::app::actions::PermissionModeSnapshot,
) -> bool {
    use crate::app::actions::approval_rank;
    if !crate::app::actions::loosens(canonical, tab_mode, before) {
        return false;
    }
    let rank = approval_rank(canonical);
    // A window default noted as written later (a change for the tab only) is not this change's to lower.
    if rank <= approval_rank(before.window_canonical())
        && !app.confirmed_modes.window_written_after(before.request)
    {
        app.default_yolo = canonical == "always-approve";
        app.current_ui.permission_mode = Some(canonical.to_string());
    }
    app.permission_mode_from_soft_default = false;
    let tab_tightens = rank <= approval_rank(tab_mode);
    let auto_gate = app.auto_mode_gate;
    if tab_tightens {
        app.mode_from_session.remove(&id);
    }
    if let Some(agent) = app.agents.get_mut(&id) {
        if tab_tightens {
            agent.session.yolo_mode = canonical == "always-approve";
            agent.session.auto_mode = canonical == "auto" && auto_gate;
        }
        agent
            .pending_permission_modes
            .push(crate::app::agent_view::PendingLoosening {
                mode: canonical,
                session: agent.session.session_id.clone(),
                before: *before,
                tab_mode,
            });
        agent.show_mode_pending_banner(mode_banner_name(canonical));
    }
    app.show_toast(&format!(
        "Switching to mode: {}\u{2026}",
        mode_banner_name(canonical)
    ));
    app.sync_permission_mode_slash_gate();
    refresh_open_settings_modals(app);
    true
}

/// A pending loosening asked before its tab had a session saves nothing: it is held on the tab
/// ([`pend_loosening`] recorded it) and sent once the session exists.
fn send_unless_held(effect: Effect) -> Vec<Effect> {
    match effect {
        Effect::PersistPermissionMode {
            session_id: None, ..
        } => vec![],
        effect => vec![effect],
    }
}

/// Apply the session's confirmed mode to the tab, and to the window default only on a successful save.
pub(super) fn apply_confirmed_loosening(
    app: &mut AppView,
    tab: crate::app::agent::AgentId,
    request: u64,
    canonical: &'static str,
    save_error: Option<&str>,
) -> (Option<bool>, Vec<Effect>) {
    let put_back = |app: &AppView| match save_error {
        None => restore_saved_default(app, tab, canonical),
        Some(_) => vec![],
    };
    let Some(pending) = settle_pending_loosening(app, tab, request) else {
        return (None, put_back(app));
    };
    let Some(agent) = app
        .agents
        .get(&tab)
        .filter(|a| a.session.session_id == pending.session)
    else {
        return (None, put_back(app));
    };
    let previous_state = agent.session.is_yolo();
    let in_plan = agent.plan_mode_pending.unwrap_or(agent.plan_mode_active);
    let mut now = permission_mode_snapshot(app, tab);
    let write_window = save_error.is_none() && saved_window_applies(app, &pending);
    let restore = if write_window {
        app.confirmed_modes.note_window_request(request);
        vec![]
    } else {
        put_back(app)
    };
    // A tab loosening can also have tightened the window immediately.
    if save_error.is_some()
        && now.window_canonical() == canonical
        && app
            .confirmed_modes
            .window_guard()
            .load(std::sync::atomic::Ordering::SeqCst)
            == request
        && crate::app::actions::ModeSaves::lock(&app.confirmed_modes.saves())
            .tightened_since(request)
            .is_none()
    {
        now = pending.before;
    }
    let window = if write_window {
        crate::app::actions::PermissionModeSnapshot {
            tab,
            tab_restored: false,
            default_yolo: canonical == "always-approve",
            window_mode: Some(canonical),
            request,
        }
    } else {
        crate::app::actions::PermissionModeSnapshot {
            tab_restored: false,
            ..now
        }
    };
    roll_back_permission_mode(app, canonical, window);
    app.permission_mode_from_soft_default = false;
    if let Some(agent) = app.agents.get_mut(&tab) {
        let yolo = agent.session.is_yolo();
        finish_yolo_flip(agent, previous_state, yolo);
        if agent.pending_permission_modes.is_empty() {
            agent.show_mode_switch_banner(mode_banner_name(canonical));
        }
    }
    let mut toast = match crate::app::actions::PermissionModeKind::from_canonical(canonical) {
        Some(kind) if kind.is_always_approve() && in_plan => YOLO_ON_UNDER_PLAN_TOAST.to_string(),
        Some(kind) => permission_mode_toast(kind),
        None => return (Some(write_window), restore),
    };
    if let Some(error) = save_error {
        let reason = super::status::save_error_for_toast(error);
        let plan = in_plan && canonical == "always-approve";
        let suffix = if plan {
            format!(". {toast}")
        } else {
            String::new()
        };
        toast = format!(
            "\u{26A0} Permission mode {canonical} for this session only: could not save it as the default ({reason}){suffix}"
        );
        // The person may look at another tab by now; the warning belongs to this one.
        if app.active_view != crate::app::app_view::ActiveView::Agent(tab)
            && let Some(agent) = app.agents.get_mut(&tab)
        {
            agent.show_toast(&toast);
            return (Some(write_window), restore);
        }
    }
    app.show_toast(&toast);
    (Some(write_window), restore)
}

/// Tab `tab`'s session now exists. Its newest held loosening is sent to it (and applies on that
/// result); older held ones are dropped unsent (only the newest request per tab goes out). Nothing was saved
/// for any of them.
pub(super) fn send_held_loosening(
    app: &mut AppView,
    tab: crate::app::agent::AgentId,
) -> Vec<Effect> {
    let Some(agent) = app.agents.get_mut(&tab) else {
        return vec![];
    };
    let Some(sid) = agent.session.session_id.clone() else {
        return vec![];
    };
    let Some(at) = agent
        .pending_permission_modes
        .iter()
        .rposition(|p| p.session.is_none())
    else {
        return vec![];
    };
    let mut entry = agent.pending_permission_modes.remove(at);
    agent
        .pending_permission_modes
        .retain(|p| p.session.is_some());
    entry.session = Some(sid.clone());
    // Sent with the window default of now, not of when it was held (that becomes the confirmed one);
    // the request id stays. One the window caught up with keeps its own: it still waits, and its window part is void.
    let fresh = crate::app::actions::PermissionModeSnapshot {
        default_yolo: app.default_yolo,
        window_mode: app
            .current_ui
            .permission_mode
            .as_deref()
            .and_then(crate::app::actions::PermissionModeKind::from_canonical)
            .map(|kind| kind.as_canonical()),
        ..entry.before
    };
    if crate::app::actions::loosens(entry.mode, entry.tab_mode, &fresh) {
        entry.before = fresh;
    }
    let effect = Effect::PersistPermissionMode {
        canonical: entry.mode,
        session_id: Some(sid),
        persist: crate::app::actions::PermissionModePersist::WithRollback(entry.tab_mode),
        before: entry.before,
    };
    agent.pending_permission_modes.push(entry);
    vec![effect]
}

/// The loosenings tab `tab` held before it had a session leave its list unsent (no session came, or the tab was
/// bound by a load or a fork and runs the mode that session reports). Nothing was saved, so nothing goes back.
pub(super) fn drop_held_loosenings(app: &mut AppView, tab: crate::app::agent::AgentId) {
    let Some(agent) = app.agents.get_mut(&tab) else {
        return;
    };
    let before = agent.pending_permission_modes.len();
    agent
        .pending_permission_modes
        .retain(|p| p.session.is_some());
    if agent.pending_permission_modes.len() == before {
        return;
    }
    match agent.pending_permission_modes.last() {
        Some(next) => agent.show_mode_pending_banner(mode_banner_name(next.mode)),
        None => agent.mode_switch_banner = None,
    }
}

/// A tab bound to a session outside the two created arms (a load, a fork) drops what it held unsent.
pub(super) fn drop_held_loosenings_of_bound_tabs(app: &mut AppView) {
    let bound: Vec<_> = app
        .agents
        .iter()
        .filter(|(_, a)| {
            a.session.session_id.is_some()
                && a.pending_permission_modes
                    .iter()
                    .any(|p| p.session.is_none())
        })
        .map(|(id, _)| *id)
        .collect();
    for tab in bound {
        drop_held_loosenings(app, tab);
    }
}

/// Whether the window default `pending` saved still applies: nothing tightened it since the request, and (Fable
/// R6 M3) no later change wrote it, even to the same rank.
fn saved_window_applies(app: &AppView, pending: &crate::app::agent_view::PendingLoosening) -> bool {
    use crate::app::actions::approval_rank;
    let now = permission_mode_snapshot(app, pending.before.tab);
    approval_rank(now.window_canonical()) >= approval_rank(pending.before.window_canonical())
        && !app
            .confirmed_modes
            .window_written_after(pending.before.request)
}

/// The app quits with loosening `request` of `tab` saved as `canonical`: what puts the saved default back when its
/// confirm would not apply it. The confirm itself must not run: it would approve the tab's queued permissions after quit.
pub(crate) fn put_back_unapplied_save(
    app: &mut AppView,
    tab: crate::app::agent::AgentId,
    request: u64,
    canonical: &'static str,
) -> Vec<Effect> {
    let applies = app.agents.get(&tab).is_some_and(|agent| {
        agent.pending_permission_modes.iter().any(|p| {
            p.before.request == request
                && p.session == agent.session.session_id
                && saved_window_applies(app, p)
        })
    });
    if applies {
        app.confirmed_modes.note_window_request(request);
        return vec![];
    }
    restore_saved_default(app, tab, canonical)
}

/// A confirmed loosening to `canonical` that applied nothing was still saved as the default; when that is
/// looser than the window's confirmed default, put the window's back while the file still holds it (no session is told:
/// none changed).
fn restore_saved_default(
    app: &AppView,
    tab: crate::app::agent::AgentId,
    canonical: &'static str,
) -> Vec<Effect> {
    use crate::app::actions::approval_rank;
    let before = permission_mode_snapshot(app, tab);
    let window = before.window_canonical();
    if approval_rank(canonical) <= approval_rank(window) {
        return vec![];
    }
    vec![Effect::PersistPermissionMode {
        canonical: window,
        session_id: None,
        persist: crate::app::actions::PermissionModePersist::Restore(canonical),
        before,
    }]
}

/// Take tab `tab`'s pending loosening `request` off its list (it settled); `None` when it was not there (a change
/// that applied at once superseded it). The banner then shows the next one still waiting, or clears.
pub(super) fn settle_pending_loosening(
    app: &mut AppView,
    tab: crate::app::agent::AgentId,
    request: u64,
) -> Option<crate::app::agent_view::PendingLoosening> {
    let agent = app.agents.get_mut(&tab)?;
    let at = agent
        .pending_permission_modes
        .iter()
        .position(|p| p.before.request == request)?;
    let pending = agent.pending_permission_modes.remove(at);
    match agent.pending_permission_modes.last() {
        Some(next) => agent.show_mode_pending_banner(mode_banner_name(next.mode)),
        None => agent.mode_switch_banner = None,
    }
    Some(pending)
}

/// Whether `effect` is a change that loosens its tab or the window default (so it waits for its result).
fn effect_loosens(effect: &Effect) -> bool {
    match effect {
        Effect::PersistPermissionMode {
            before,
            canonical,
            persist:
                crate::app::actions::PermissionModePersist::WithRollback(tab_mode)
                | crate::app::actions::PermissionModePersist::Cycle(tab_mode),
            ..
        } => crate::app::actions::loosens(canonical, tab_mode, before),
        _ => false,
    }
}

/// A change on a tab that applies at once supersedes the tab's pending loosenings (a restore is not a change).
pub(super) fn clear_superseded_loosening(app: &mut AppView, effects: &[Effect]) {
    for effect in effects {
        if let Effect::PersistPermissionMode {
            before, persist, ..
        } = effect
            && !matches!(
                persist,
                crate::app::actions::PermissionModePersist::Restore(_)
            )
            && let Some(agent) = app.agents.get_mut(&before.tab)
        {
            // W-TUI-80: a mode picked while in Plan wins over the one from before it.
            if agent
                .permission_before_plan
                .is_some_and(|prior| prior.before.request != before.request)
            {
                agent.permission_before_plan = None;
            }
            if !effect_loosens(effect) {
                agent.pending_permission_modes.clear();
            }
        }
    }
}

/// The permission mode agent `id` is in, as a canonical string (where a refused change goes back to).
fn agent_permission_canonical(app: &AppView, id: crate::app::agent::AgentId) -> &'static str {
    let Some(agent) = app.agents.get(&id) else {
        return "ask";
    };
    if agent.session.is_yolo() {
        "always-approve"
    } else if agent.session.is_auto() {
        "auto"
    } else if app.current_ui.permission_mode.as_deref() == Some("default") {
        "default"
    } else {
        "ask"
    }
}

/// The window default and the tab's provenance just before a mode change on tab `id`.
pub(super) fn permission_mode_snapshot(
    app: &AppView,
    id: crate::app::agent::AgentId,
) -> crate::app::actions::PermissionModeSnapshot {
    crate::app::actions::PermissionModeSnapshot {
        tab: id,
        tab_restored: app.mode_from_session.contains(&id),
        default_yolo: app.default_yolo,
        window_mode: app
            .current_ui
            .permission_mode
            .as_deref()
            .and_then(crate::app::actions::PermissionModeKind::from_canonical)
            .map(|kind| kind.as_canonical()),
        // Every snapshot is a new request; its result settles only this one.
        request: NEXT_MODE_REQUEST.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    }
}

/// The next permission mode change request id (process-wide, so ids never repeat).
static NEXT_MODE_REQUEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The one rollback of a mode change the leader refused or that could not be saved, whichever tab
/// is in view. The tab the change was made on goes back to `rollback`, its own mode (and its restore provenance), and the
/// window default for `/new` goes back to `before`; neither is derived from the other or from the tab in view.
pub(super) fn roll_back_permission_mode(
    app: &mut AppView,
    rollback: &'static str,
    before: crate::app::actions::PermissionModeSnapshot,
) -> Vec<Effect> {
    let yolo = rollback == "always-approve" && app.yolo_policy_block.is_none();
    let auto = rollback == "auto" && app.auto_mode_gate;
    if let Some(agent) = app.agents.get_mut(&before.tab) {
        agent.session.yolo_mode = yolo;
        agent.session.auto_mode = auto;
    }
    if before.tab_restored {
        app.mode_from_session.insert(before.tab);
    } else {
        app.mode_from_session.remove(&before.tab);
    }
    // The pin holds on the rollback too (it may have been set while the change was in flight).
    let pinned = app.yolo_policy_block.is_some();
    app.default_yolo = before.default_yolo && !pinned;
    app.current_ui.permission_mode = before
        .window_mode
        .map(|mode| {
            if pinned && mode == "always-approve" {
                "ask"
            } else {
                mode
            }
        })
        .map(str::to_owned);
    app.sync_permission_mode_slash_gate();
    refresh_open_settings_modals(app);
    vec![]
}

/// A change was refused or not saved. With changes counted, it settles against the last CONFIRMED state and the
/// restore waits until nothing else is in flight; otherwise (a result no dispatch counted) it uses its own snapshot.
pub(super) fn settle_failed_permission_change(
    app: &mut AppView,
    rollback: &'static str,
    before: crate::app::actions::PermissionModeSnapshot,
) -> Vec<Effect> {
    if !app.confirmed_modes.tracking() {
        return roll_back_permission_mode(app, rollback, before);
    }
    let mut effects = vec![];
    for (mode, snapshot) in app.confirmed_modes.settle(before.tab, rollback, false) {
        effects.extend(roll_back_permission_mode(app, mode, snapshot));
    }
    effects
}

/// Set YOLO (`permission_mode`).
/// SHELL-owned, emits `Effect::PersistPermissionMode` with rollback.
/// The drain runs unconditionally when YOLO turns ON (even duplicate dispatches) because a permission could arrive between dispatches.
pub(super) fn set_yolo_mode(app: &mut AppView, new: bool) -> Vec<Effect> {
    // Managed policy pins always-approve off: no state change, no persist
    if let Some(blocked) = refuse_if_yolo_locked(app, new) {
        return blocked;
    }
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    // Capture the plan state and session_id for the toast and the save
    let (session_id, effective_plan) = app
        .agents
        .get(&id)
        .map(|a| {
            (
                a.session.session_id.clone(),
                a.plan_mode_pending.unwrap_or(a.plan_mode_active),
            )
        })
        .unwrap_or((None, false));
    // The tab's own mode and the window default, each restored only from its own snapshot.
    let prev_canonical = agent_permission_canonical(app, id);
    let before = permission_mode_snapshot(app, id);
    let canonical: &'static str = if new { "always-approve" } else { "ask" };
    let effect = Effect::PersistPermissionMode {
        before,
        canonical,
        session_id,
        persist: crate::app::actions::PermissionModePersist::WithRollback(prev_canonical),
    };
    if pend_loosening(app, id, canonical, prev_canonical, &before) {
        return send_unless_held(effect);
    }

    set_yolo_mode_inner(app, new);

    // Refresh modal snapshots so the indicator reflects the new value.
    refresh_open_settings_modals(app);
    // Toggling yolo always lands on ask/always-approve (never auto); keep the per-session auto display flag in sync (clears it)
    sync_active_auto_flag(app);

    // Toast on every save
    // YOLO ON gets a weightier visual; under an active plan mode, say the plan edit gate stays binding
    // "All tool actions auto-run" would overpromise while the shell rejects non-plan-file edits
    if new && effective_plan {
        app.show_toast(YOLO_ON_UNDER_PLAN_TOAST);
    } else {
        app.show_toast(&yolo_toast(new));
    }

    // Forward write is always "ask" or "always-approve" (bool entry point)
    // Rollback uses `prev_canonical` with LIVE precedence
    vec![effect]
}

/// W-TUI-80: whether the plan nudge's jump lowered the window default from at least `prior`'s mode and nothing wrote or
/// tightened it since, so leaving the plan may put it back too. A window default from a launch flag was never saved, so
/// it is not put back: that would write it to `config.toml`.
fn jump_lowered_window(
    app: &AppView,
    prior: &crate::app::agent_view::PermissionBeforePlan,
) -> bool {
    use crate::app::actions::{ModeSaves, approval_rank};
    let request = prior.before.request;
    !app.permission_mode_from_cli
        && approval_rank(prior.before.window_canonical()) >= approval_rank(prior.mode)
        && !app.confirmed_modes.window_written_after(request)
        && ModeSaves::lock(&app.confirmed_modes.saves())
            .tightened_since(request)
            .is_none()
}

/// W-TUI-115: "Approve, clear context and implement". The open review is answered `abandoned`, so the old session
/// implements nothing, and a new tab in the same folder gets the plan as its first prompt. The new tab starts in Ask
/// whatever the window default; the mode from before the plan is held on it and applies only once confirmed.
pub(super) fn dispatch_implement_plan_in_new_tab(app: &mut AppView) -> Vec<Effect> {
    use crate::app::actions::PermissionModeKind;
    let ActiveView::Agent(old) = app.active_view else {
        return vec![];
    };
    let may_start = app.session_startup_allowed();
    let mode = agent_permission_canonical(app, old);
    let snapshot = permission_mode_snapshot(app, old);
    let Some(agent) = app.agents.get_mut(&old) else {
        return vec![];
    };
    if !may_start && agent.plan_approval_view.is_some() {
        agent.show_plan_notice("A new session can't start now. Press a to approve the plan here.");
        return vec![];
    }
    // A mode picked during the review wins over the one from before the plan, confirmed or not.
    let picked = agent.pending_permission_modes.last().map(|p| p.mode);
    let Some(prompt) = agent.plan_for_new_tab() else {
        return vec![];
    };
    if let Some(take_backs) = take_back_shell_rows(agent) {
        return take_backs;
    }
    agent.abandon_plan_for_new_tab();
    take_back_local_rows(agent);
    // With no nudge jump, the old tab's own mode. The Ask window default here reads as "the jump lowered none", so only
    // the new tab takes the mode, never the window default or `config.toml`.
    let jumped = agent.permission_before_plan.take();
    let prior = jumped.filter(|_| picked.is_none()).unwrap_or(
        crate::app::agent_view::PermissionBeforePlan {
            mode: picked.unwrap_or(mode),
            before: crate::app::actions::PermissionModeSnapshot {
                default_yolo: false,
                window_mode: Some("ask"),
                ..snapshot
            },
            due: true,
        },
    );
    // A `--permission-mode plan` still armed is not for the tab that implements.
    app.launch_plan_mode = false;
    let (id, mut effects) =
        super::session::lifecycle::dispatch_new_session_inner_with_id(app, None, false);
    for effect in &mut effects {
        if let Effect::CreateSession {
            permission_mode_override,
            ..
        } = effect
        {
            *permission_mode_override = Some(PermissionModeKind::Ask);
        }
    }
    let wanted = PermissionModeKind::from_canonical(prior.mode)
        .filter(|kind| kind.is_always_approve() || (kind.is_auto() && app.auto_mode_gate));
    if let Some(agent) = app.agents.get_mut(&id) {
        agent.session.yolo_mode = false;
        agent.session.auto_mode = false;
        agent.holds_approved_plan = true;
        agent.session.enqueue_prompt(prompt);
        agent.permission_before_plan = wanted.map(|_| prior);
    }
    if let Some(kind) = wanted {
        effects.extend(set_permission_mode(app, kind));
    }
    effects
}

/// The user's own queued prompts that the shell holds are asked back with `fuigo/queue/remove`, each once. That is
/// only a notification and the shell may run a row as soon as the review is answered, so the review stays open until the
/// shell's own queue update shows they are out. `None` when nothing of the user's is left there.
/// Another window's rows stay queued.
fn take_back_shell_rows(agent: &mut AgentView) -> Option<Vec<Effect>> {
    let running = agent.session.current_prompt_id.as_deref();
    let held: Vec<_> = agent
        .shared_queue
        .iter()
        .filter(|row| {
            running != Some(row.id.as_str())
                && agent.is_self_originated_prompt(&row.id)
                && crate::views::queue_pane::ServerRowCapabilities::from_wire_kind(&row.kind)
                    .can_delete()
                && !crate::app::agent_view::has_image(row)
        })
        .cloned()
        .collect();
    if held.is_empty() && agent.queue_take_backs.is_empty() {
        return None;
    }
    let mut effects = vec![];
    if let Some(session_id) = agent.session.session_id.clone() {
        for row in held {
            // The shell has not listed an optimistic echo yet, so it could not remove it: a later press asks for it.
            if agent.optimistic_queue_ids.contains(&row.id)
                || agent
                    .queue_take_backs
                    .iter()
                    .any(|asked| asked.id == row.id)
            {
                continue;
            }
            effects.push(Effect::QueueRemove {
                session_id: session_id.clone(),
                id: row.id.clone(),
                expected_version: row.version,
            });
            agent.queue_take_backs.push(row);
        }
    }
    agent.show_plan_notice(
        "Your queued messages are moving to the prompt box. Press t again to start the plan in a new tab.",
    );
    Some(effects)
}

/// The shell's queue update for this tab. A row that was asked back goes to the prompt box only when the shell says it was
/// taken out (`withdrawn`): one that is merely gone may have run, alone or inside another prompt. A row that came back at
/// another version was changed first and stays queued, so `t` asks for it again.
/// A row is known by its queue id alone, never by its text. An older shell does not say it (`None`): then
/// nothing is put back automatically, since a row that is gone may have run, and its text stays in the history.
pub(crate) fn settle_queue_take_backs(
    agent: &mut AgentView,
    entries: &[(String, u64)],
    running: Option<&str>,
    withdrawn: Option<&[String]>,
) {
    let mut back = vec![];
    for row in std::mem::take(&mut agent.queue_take_backs) {
        if withdrawn.is_some_and(|ids| ids.contains(&row.id)) {
            let kind = crate::views::queue_pane::kind_from_wire(&row.kind);
            let mut returned = QueuedPrompt::plain(0, row.text.clone(), kind);
            if let Some(sent) = agent.pending_prompt_payloads.remove(&row.id) {
                if row.text == sent.text.text {
                    returned.chip_elements = sent.chip_elements;
                }
                returned.text = if row.send_as_text && !sent.text.is_dictated() {
                    fuigo_shell::extensions::prompt_meta::PromptText::literal(row.text)
                } else {
                    sent.text.edited(row.text)
                };
                returned.images = sent.images;
            }
            back.push(returned);
        } else if running == Some(row.id.as_str())
            || agent.send_now_painted_blocks.contains_key(&row.id)
        {
            // It runs, and its text is in the history
        } else if let Some((_, version)) = entries.iter().find(|(id, _)| *id == row.id) {
            if *version == row.version {
                agent.queue_take_backs.push(row);
            }
        } else if agent.session.loading_replay {
            // The replay says which rows ran meanwhile
            agent.queue_take_backs.push(row);
        } else {
            agent.keep_take_back_in_history(&row.text);
        }
    }
    if !agent.session.loading_replay {
        agent.queue_take_backs_reconnected = false;
    }
    if back.len() == 1
        && back[0].kind == QueueEntryKind::Prompt
        && (back[0].text.is_literal() || !back[0].images.is_empty())
        && !agent.prompt.has_draft()
        && agent.plan_approval_view.is_none()
        && let Some(row) = back.pop()
    {
        agent.restore_queued_prompt(row);
    } else {
        put_back_in_prompt_box(agent, back);
    }
}

/// Take the user's local queued prompts out of the queue, so nothing left there can implement the plan a second
/// time. Scheduled prompts stay queued.
fn take_back_local_rows(agent: &mut AgentView) {
    let rows: Vec<_> = agent
        .session
        .pending_prompts
        .iter()
        .filter(|row| row.kind != QueueEntryKind::Cron && row.hook_block.is_none())
        .map(|row| row.id)
        .collect();
    let rows: Vec<_> = rows
        .into_iter()
        .filter_map(|id| agent.remove_local_queue_row(id))
        .collect();
    if !rows.is_empty() {
        agent
            .scrollback
            .push_block(crate::scrollback::RenderBlock::system(
                "The plan is being implemented in a new tab, so the prompts queued here are back in the prompt box.",
            ));
    }
    put_back_in_prompt_box(agent, rows);
}

/// Put queued prompts after the draft: in the prompt box, or in the draft an open plan review keeps for it.
pub(crate) fn put_back_in_prompt_box(agent: &mut AgentView, rows: Vec<QueuedPrompt>) {
    use crate::app::agent_view::PromptInputMode;
    if rows.is_empty() {
        return;
    }
    let draft = match agent.plan_approval_view.as_mut() {
        Some(review) => std::mem::take(&mut review.stashed_prompt),
        None => agent.prompt.stash(),
    };
    let bash = agent.prompt_input_mode == PromptInputMode::Bash;
    let rows = rows.into_iter().map(|row| {
        let bash = row.kind == QueueEntryKind::BashCommand;
        (bash, (row.text.text, row.images, row.chip_elements))
    });
    // One box has one input mode, so shell commands are marked as in the prompt history.
    let typed = std::iter::once((bash, draft.into_submission()))
        .chain(rows)
        .map(|(bash, (mut text, images, mut chips))| {
            if bash && !text.is_empty() {
                text.insert_str(0, "! ");
                for chip in &mut chips {
                    chip.range = chip.range.start + 2..chip.range.end + 2;
                }
            }
            (text, images, chips)
        });
    let Some(prompt) = join_submissions(typed) else {
        return;
    };
    agent.prompt_input_mode = PromptInputMode::Normal;
    match agent.plan_approval_view.as_mut() {
        Some(review) => review.stashed_prompt = prompt,
        None => agent.prompt.restore(prompt),
    }
}

/// Join what the user typed in several places into one prompt, in order, each on a new line. `None` when all are empty.
/// Every part numbers its images from 1, so a later part's numbers are moved past the ones before it.
fn join_submissions(
    parts: impl IntoIterator<
        Item = (
            String,
            Vec<crate::prompt_images::PastedImage>,
            Vec<crate::app::agent::ChipElement>,
        ),
    >,
) -> Option<crate::views::prompt_widget::StashedPrompt> {
    let mut text = String::new();
    let mut images: Vec<crate::prompt_images::PastedImage> = Vec::new();
    let mut chips: Vec<crate::app::agent::ChipElement> = Vec::new();
    let mut last_image = 0;
    for (mut part, mut part_images, mut part_chips) in parts {
        if part.trim().is_empty() && part_images.is_empty() {
            continue;
        }
        if last_image > 0 {
            move_image_numbers(&mut part, &mut part_images, &mut part_chips, last_image);
        }
        last_image = image_numbers(&part)
            .into_iter()
            .map(|(_, number)| number)
            .chain(part_images.iter().map(|image| image.display_number))
            .fold(last_image, usize::max);
        if !text.is_empty() {
            text.push('\n');
        }
        let offset = text.len();
        text.push_str(&part);
        images.extend(part_images);
        chips.extend(
            part_chips
                .into_iter()
                .map(|chip| crate::app::agent::ChipElement {
                    range: chip.range.start + offset..chip.range.end + offset,
                    ..chip
                }),
        );
    }
    if text.trim().is_empty() && images.is_empty() {
        return None;
    }
    Some(crate::views::prompt_widget::StashedPrompt::from_submission(
        text, images, chips,
    ))
}

/// Where the number of each `[Image #N]` in `text` is, and the number.
fn image_numbers(text: &str) -> Vec<(std::ops::Range<usize>, usize)> {
    text.match_indices("[Image #")
        .filter_map(|(at, open)| {
            let start = at + open.len();
            let end = start + text[start..].find(']')?;
            Some((start..end, text[start..end].parse().ok()?))
        })
        .collect()
}

/// Add `by` to every image number of one submission, in its text and its records. Text inside a paste block is the
/// user's content and stays.
fn move_image_numbers(
    text: &mut String,
    images: &mut [crate::prompt_images::PastedImage],
    chips: &mut [crate::app::agent::ChipElement],
    by: usize,
) {
    for (at, number) in image_numbers(text).into_iter().rev() {
        if chips.iter().any(|chip| {
            chip.kind != crate::views::prompt_widget::KIND_IMAGE
                && chip.range.start < at.end
                && at.start < chip.range.end
        }) {
            continue;
        }
        let moved = number.saturating_add(by).to_string();
        let shift = |pos: usize| {
            if pos >= at.end {
                pos - at.len() + moved.len()
            } else {
                pos
            }
        };
        for chip in chips.iter_mut() {
            chip.range = shift(chip.range.start)..shift(chip.range.end);
        }
        text.replace_range(at.clone(), &moved);
    }
    for image in images {
        image.display_number = image.display_number.saturating_add(by);
    }
}

/// Set permission mode by typed kind.
/// Entry point from the settings modal.
/// Mirrors `set_yolo_mode` but preserves the canonical string.
/// The inner collapses "default" onto "ask"; this setter restores the distinction by overriding `app.current_ui.permission_mode` afterwards.
/// Rollback uses LIVE-precedence canonical.
pub(super) fn set_permission_mode(
    app: &mut AppView,
    kind: crate::app::actions::PermissionModeKind,
) -> Vec<Effect> {
    // W-TUI-80: used once, whatever comes of it; only a left plan makes this call its restore.
    let restore = match app.active_view {
        ActiveView::Agent(id) => app
            .agents
            .get_mut(&id)
            .and_then(|agent| agent.permission_before_plan.take())
            .filter(|prior| prior.due),
        _ => None,
    };
    // Feature gate: a commit to Auto is inert when the auto permission-mode feature is disabled
    // Reading `app.auto_mode_gate` here (the same source the Shift+Tab cycle uses) keeps the settings modal and the cycle in lockstep
    // Both degrade Auto to Ask when the gate is off
    let kind =
        if matches!(kind, crate::app::actions::PermissionModeKind::Auto) && !app.auto_mode_gate {
            crate::app::actions::PermissionModeKind::Ask
        } else {
            kind
        };
    // Managed policy pins always-approve off: keep the modal on live state
    if let Some(blocked) = refuse_if_yolo_locked(app, kind.is_always_approve()) {
        refresh_open_settings_modals(app);
        return blocked;
    }
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    // Capture the plan state and session_id for the toast and the save
    let (session_id, effective_plan) = app
        .agents
        .get(&id)
        .map(|a| {
            (
                a.session.session_id.clone(),
                a.plan_mode_pending.unwrap_or(a.plan_mode_active),
            )
        })
        .unwrap_or((None, false));
    // The tab's own mode and the window default, each restored only from its own snapshot.
    let prev_canonical = agent_permission_canonical(app, id);
    let before = permission_mode_snapshot(app, id);
    if restore.is_some_and(|prior| !jump_lowered_window(app, &prior)) {
        // Only the tab goes back: a window default noted as written after this change is neither applied nor saved by its
        // confirm.
        let later = permission_mode_snapshot(app, id).request;
        app.confirmed_modes.note_window_request(later);
    }
    let effect = Effect::PersistPermissionMode {
        before,
        canonical: kind.as_canonical(),
        session_id,
        persist: crate::app::actions::PermissionModePersist::WithRollback(prev_canonical),
    };
    if pend_loosening(app, id, kind.as_canonical(), prev_canonical, &before) {
        return send_unless_held(effect);
    }

    // We overwrite the canonical below for the Default case
    // Inner clears the soft-default latch
    set_yolo_mode_inner(app, kind.is_always_approve());

    // Restore the "default" distinction that collapses when the inner reduces the mode to a bool
    // No-op for `AlwaysApprove` and `Ask`
    app.current_ui.permission_mode = Some(kind.as_canonical().to_string());

    // Refresh modal so its snapshot reflects the overridden canonical.
    refresh_open_settings_modals(app);
    // Keep the per-session auto display flag in sync with the applied canonical
    // `kind` was already degraded to Ask when the gate is off, so a remaining Auto here means the gate passed
    sync_active_auto_flag(app);

    // Toast on every save (plan-aware for AlwaysApprove, mirroring `set_yolo_mode`; the plan edit gate stays binding under yolo)
    if kind.is_always_approve() && effective_plan {
        app.show_toast(YOLO_ON_UNDER_PLAN_TOAST);
    } else {
        app.show_toast(&permission_mode_toast(kind));
    }

    vec![effect]
}

/// Build the toast for a `permission_mode` commit.
/// `AlwaysApprove` reuses `yolo_toast(true)` (destructive).
/// `Ask` and `Default` get dedicated "Permission mode: ..." toasts matching the picker brand.
pub(super) fn permission_mode_toast(kind: crate::app::actions::PermissionModeKind) -> String {
    use crate::app::actions::PermissionModeKind;
    match kind {
        PermissionModeKind::AlwaysApprove => yolo_toast(true),
        PermissionModeKind::Auto => "\u{2713} Permission mode: Auto (classifier)".to_string(),
        PermissionModeKind::Ask => "\u{2713} Permission mode: Ask".to_string(),
        PermissionModeKind::Default => "\u{2713} Permission mode: Default".to_string(),
    }
}

/// YOLO-ON toast when plan mode is active.
/// Always-approve turns on the permission fast path, but the shell's plan-mode gate still rejects non-plan-file edits.
/// The standard "all tool actions auto-run" copy would overpromise.
pub(super) const YOLO_ON_UNDER_PLAN_TOAST: &str =
    "\u{26A0} Always-approve ON: plan mode still blocks file edits until you exit plan mode";

/// Build the YOLO toast: ⚠ on ON (destructive), ✓ on OFF (safe default).
fn yolo_toast(new: bool) -> String {
    if new {
        // Warning glyph and consequence; only post-commit feedback
        "\u{26A0} Always-approve ON: all tool actions auto-run".to_string()
    } else {
        // OFF restores safe default: uniform ✓ glyph
        save_success_toast("Always-approve", false)
    }
}

/// Toggle YOLO mode (Ctrl+O keybinding path).
/// Delegates to the registry-driven `set_yolo_mode` so permission-queue draining, telemetry, and persistence all flow through a single code path.
pub(super) fn dispatch_toggle_yolo(app: &mut AppView) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get(&id) else {
        return vec![];
    };
    let new = !agent.session.yolo_mode;
    set_yolo_mode(app, new)
}

/// Shift+Tab mode cycle from the agent chat view: the shared cycle body plus plan-nudge acceptance telemetry (the nudge advertises this chord).
/// The dashboard peek calls [`dispatch_cycle_mode_and_sync`] instead.
/// A peeked agent (whose prompt the user is not looking at) never attributes an accept and never collapses Auto/Always-Approve for the nudge jump.
pub(super) fn dispatch_cycle_mode(app: &mut AppView) -> Vec<Effect> {
    // Capture the pre-cycle nudge visibility and plan state so only a transition into Plan while the nudge is on screen attributes as an acceptance
    // A disabled/absent nudge never emits
    let (nudge_showing, in_plan_before) = active_agent_plan_nudge_state(app);
    // Tip copy promises Plan in one Shift+Tab; collapse Auto/Always-Approve to ask first so the ring's Normal-to-Plan arm is the sole Plan entry
    // A refused press goes back to the mode before the whole press, collapse included.
    let before_press = match app.active_view {
        ActiveView::Agent(id) => Some((
            agent_permission_canonical(app, id),
            permission_mode_snapshot(app, id),
        )),
        _ => None,
    };
    let mut effects = collapse_to_ask_for_nudge_jump(app).unwrap_or_default();
    let collapsed = effects.iter().find_map(|effect| match effect {
        Effect::PersistPermissionMode {
            persist: crate::app::actions::PermissionModePersist::Cycle(mode),
            before,
            ..
        } => Some(crate::app::agent_view::PermissionBeforePlan {
            mode,
            before: *before,
            due: false,
        }),
        _ => None,
    });
    effects.extend(dispatch_cycle_mode_and_sync(app));
    // After the ring step, whose plain Normal to Plan drops an older one.
    if let Some(collapsed) = collapsed
        && let Some(agent) = app.agents.get_mut(&collapsed.before.tab)
    {
        agent.permission_before_plan = Some(collapsed);
    }
    if let Some((before_press, snapshot)) = before_press {
        for effect in &mut effects {
            if let Effect::PersistPermissionMode {
                persist: crate::app::actions::PermissionModePersist::Cycle(rollback),
                before,
                ..
            } = effect
            {
                *rollback = before_press;
                // The request stays the one the press made (its pending loosening carries that id).
                *before = crate::app::actions::PermissionModeSnapshot {
                    request: before.request,
                    ..snapshot
                };
            }
        }
    }
    // Re-read only `in_plan`, via the same mut agent handle used to retire the nudge: entering Plan with the nudge up is an acceptance
    if nudge_showing
        && !in_plan_before
        && let ActiveView::Agent(id) = app.active_view
        && let Some(agent) = app.agents.get_mut(&id)
        && agent.plan_mode_pending.unwrap_or(agent.plan_mode_active)
    {
        log_event(fuigo_telemetry::events::ContextualTip {
            tip: fuigo_telemetry::events::ContextualTipKind::PlanMode,
            action: fuigo_telemetry::events::ContextualTipAction::Accepted,
        });
        // Retire the now-stale nudge so one impression maps to at most one acceptance
        // A full mode loop back to Plan within the ~3s TTL would otherwise re-emit; the undo and image tips clear on accept the same way
        agent
            .ephemeral_tip
            .clear(crate::tips::plan_nudge::PLAN_NUDGE_KEY);
    }
    effects
}

/// When the plan nudge is showing and the active agent is in Auto or Always-Approve, collapse permission to ask (no banner / no Plan effects).
/// The subsequent ring step is then Normal to Plan.
/// Returns `None` when the ring should run alone (Normal, absent nudge, already-in-plan, or no session).
/// Agent-view only; peek never calls this.
fn collapse_to_ask_for_nudge_jump(app: &mut AppView) -> Option<Vec<Effect>> {
    let ActiveView::Agent(id) = app.active_view else {
        return None;
    };
    let agent = app.agents.get(&id)?;
    if agent.ephemeral_tip.current_key() != Some(crate::tips::plan_nudge::PLAN_NUDGE_KEY) {
        return None;
    }
    let in_plan = agent.plan_mode_pending.unwrap_or(agent.plan_mode_active);
    if in_plan {
        return None;
    }
    let in_yolo = agent.session.is_yolo();
    let in_auto = agent.session.is_auto();
    // Normal to Plan is already a single ring step; only collapse Auto / yolo
    if !in_yolo && !in_auto {
        return None;
    }
    let session_id = agent.session.session_id.clone()?;
    let prev_canonical = if in_yolo { "always-approve" } else { "auto" };
    let before = permission_mode_snapshot(app, id);

    if in_yolo {
        set_yolo_mode_inner(app, false);
    }
    app.current_ui.permission_mode = Some("ask".into());
    sync_active_auto_flag(app);
    tracing::info!("Mode cycle: collapse to ask for plan nudge jump");
    Some(vec![Effect::PersistPermissionMode {
        before,
        canonical: "ask",
        session_id: Some(session_id),
        persist: crate::app::actions::PermissionModePersist::Cycle(prev_canonical),
    }])
}

/// The Shift+Tab cycle body shared by the agent view and the dashboard peek.
/// Applies the mode, then keeps the per-session `auto_mode` display flag in sync with the freshly written canonical mode.
/// That covers every arm (including the pre-session and policy-pin early returns) without per-arm edits.
/// Deliberately telemetry-free: the dashboard peek reuses it so it can't attribute a plan-nudge acceptance for an agent the user isn't viewing.
pub(super) fn dispatch_cycle_mode_and_sync(app: &mut AppView) -> Vec<Effect> {
    app.permission_mode_from_soft_default = false;
    let effects = dispatch_cycle_mode_inner(app);
    // Only a press that changed the permission mode wrote the window mode the tab now takes; Normal to Plan
    // wrote none, and the window default may differ from this tab's own mode.
    // A press that waits for its result applied no mode to the tab, so there is nothing to sync.
    if effects
        .iter()
        .any(|e| matches!(e, Effect::PersistPermissionMode { .. }))
        && !effects.iter().any(effect_loosens)
    {
        sync_active_auto_flag(app);
    } else {
        app.sync_permission_mode_slash_gate();
    }
    effects
}

/// The active agent's `(plan nudge visible, optimistically in plan mode)`, or `(false, false)` with no active agent.
/// Lets [`dispatch_cycle_mode`] attribute a shift+tab that turns plan mode on while the nudge shows as an acceptance.
pub(super) fn active_agent_plan_nudge_state(app: &AppView) -> (bool, bool) {
    let ActiveView::Agent(id) = app.active_view else {
        return (false, false);
    };
    match app.agents.get(&id) {
        Some(agent) => (
            agent.ephemeral_tip.current_key() == Some(crate::tips::plan_nudge::PLAN_NUDGE_KEY),
            agent.plan_mode_pending.unwrap_or(agent.plan_mode_active),
        ),
        None => (false, false),
    }
}

/// Cycle session mode: Normal, then Plan, then Always-Approve, then back to Normal.
///
/// Uses `plan_mode_pending` (optimistic) when available, falling back to `plan_mode_active` (confirmed by ACP).
/// This prevents double-sends when the user presses Shift+Tab faster than the ACP round-trip.
fn dispatch_cycle_mode_inner(app: &mut AppView) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    // Where a change the leader refuses for this session goes back to.
    let prev_canonical = agent_permission_canonical(app, id);
    let before = permission_mode_snapshot(app, id);
    // Capture the pin before borrowing `agent`: the arms that enter Always-Approve enable yolo
    // A `yolo_enable_blocked(app, _)` call would conflict with the live `&mut agent`
    // This is the same predicate (enabling = true here)
    let yolo_locked = app.yolo_policy_block;
    // Feature gate (default ON): when the auto permission mode is disabled, the Shift+Tab cycle skips Auto entirely
    // The cycle is then the legacy Normal, Plan, Always-Approve ring, so Auto is never reachable from it
    // Resolved once at startup into `app.auto_mode_gate`
    let auto_gate = app.auto_mode_gate;
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };
    // Per-session (symmetric with the `in_yolo` reads below), not the global UI mirror, so the cycle and the prompt "auto" indicator agree per agent
    let in_auto = agent.session.is_auto();
    let Some(session_id) = agent.session.session_id.clone() else {
        // No session yet (Shift+Tab forwarded from the welcome screen or a fresh tab)
        // Cycle the mode locally and stash the ACP push in `deferred_session_mode`
        // The `SessionCreated` handlers consume it, the same mechanism as the dashboard's staged plan mode
        // Cycle: Normal, Plan, Auto, Always-Approve, back to Normal (Auto skipped when always-approve is the only remaining arm under a yolo pin)
        // Each arm yields the canonical permission mode to persist (`None` when it is untouched, i.e. Normal to Plan); see the push below.
        let in_plan = agent.plan_mode_pending.unwrap_or(agent.plan_mode_active);
        let in_yolo = agent.session.is_yolo();
        let persist_canonical: Option<&'static str> = match (in_plan, in_auto, in_yolo) {
            // Normal to Plan
            (false, false, false) => {
                agent.plan_mode_pending = Some(true);
                agent.deferred_session_mode = Some(fuigo_tools::types::SessionMode::Plan);
                agent.show_mode_switch_banner("Plan");
                tracing::info!("Mode cycle (pre-session): Normal → Plan");
                None
            }
            // Plan to Auto (or Plan to Always-Approve when the auto feature is gated off, matching the legacy Normal, Plan, Always-Approve cycle)
            (true, false, false) => {
                agent.plan_mode_pending = Some(false);
                agent.deferred_session_mode = None;
                if auto_gate {
                    // Clear any launch-seeded yolo so the created session isn't started in yolo while the UI shows Auto
                    // SessionFlags reads default_yolo at CreateSession
                    agent.session.yolo_mode = false;
                    app.default_yolo = false;
                    app.current_ui.permission_mode = Some("auto".into());
                    agent.show_mode_switch_banner("Auto");
                    tracing::info!("Mode cycle (pre-session): Plan → Auto");
                    Some("auto")
                } else if let Some(warning) = yolo_locked {
                    app.current_ui.permission_mode = Some("ask".into());
                    agent.session.yolo_mode = false;
                    app.default_yolo = false;
                    agent.show_toast(warning);
                    agent.show_mode_switch_banner("Normal");
                    tracing::info!("Mode cycle (pre-session): Plan → Normal (auto gated, policy)");
                    Some("ask")
                } else {
                    agent.session.yolo_mode = true;
                    app.default_yolo = true;
                    app.current_ui.permission_mode = Some("always-approve".into());
                    agent.show_mode_switch_banner("Always-Approve");
                    tracing::info!("Mode cycle (pre-session): Plan → Always-Approve (auto gated)");
                    Some("always-approve")
                }
            }
            // Auto to Always-Approve (or Normal if pinned)
            (false, true, false) => {
                if let Some(warning) = yolo_locked {
                    app.current_ui.permission_mode = Some("ask".into());
                    agent.session.yolo_mode = false;
                    app.default_yolo = false;
                    agent.show_toast(warning);
                    agent.show_mode_switch_banner("Normal");
                    tracing::info!("Mode cycle (pre-session): Auto → Normal (policy)");
                    Some("ask")
                } else {
                    agent.session.yolo_mode = true;
                    app.default_yolo = true;
                    app.current_ui.permission_mode = Some("always-approve".into());
                    agent.show_mode_switch_banner("Always-Approve");
                    tracing::info!("Mode cycle (pre-session): Auto → Always-Approve");
                    Some("always-approve")
                }
            }
            // Always-Approve to Normal
            (false, _, true) => {
                agent.session.yolo_mode = false;
                app.default_yolo = false;
                app.current_ui.permission_mode = Some("ask".into());
                agent.show_mode_switch_banner("Normal");
                tracing::info!("Mode cycle (pre-session): Always-Approve → Normal");
                Some("ask")
            }
            // Plan + Auto to Auto (exit plan, keep the classifier), matching the with-session `(true, true, false, …)` arm
            // Every other mixed plan state (notably Plan with yolo) resets to Normal, matching the with-session catch-all
            // Both paths MUST agree on the same input
            // Clear stale yolo so enforcement matches the displayed mode.
            (true, _, _) => {
                agent.plan_mode_pending = Some(false);
                agent.deferred_session_mode = None;
                agent.session.yolo_mode = false;
                app.default_yolo = false;
                if auto_gate && in_auto && !in_yolo {
                    app.current_ui.permission_mode = Some("auto".into());
                    agent.show_mode_switch_banner("Auto");
                    tracing::info!("Mode cycle (pre-session): Plan+Auto → Auto");
                    Some("auto")
                } else {
                    app.current_ui.permission_mode = Some("ask".into());
                    agent.show_mode_switch_banner("Normal");
                    tracing::info!("Mode cycle (pre-session): Plan(*) → Normal");
                    Some("ask")
                }
            }
        };
        refresh_open_settings_modals(app);
        let mut effects = Vec::new();
        // Persist the displayed mode for the next launch; the pending CreateSession snapshots this mutation before execution.
        if let Some(canonical) = persist_canonical {
            // No leader can refuse a press before the session exists, so it is the confirmed window default.
            app.confirmed_modes
                .note_window(app.default_yolo, Some(canonical));
            effects.push(Effect::PersistPermissionMode {
                before,
                canonical,
                session_id: None,
                persist: crate::app::actions::PermissionModePersist::BestEffort,
            });
        }
        return effects;
    };

    // Effective plan state: prefer optimistic pending over confirmed active.
    let in_plan = agent.plan_mode_pending.unwrap_or(agent.plan_mode_active);
    let in_yolo = agent.session.is_yolo();

    // W-TUI-80: out of a plan the nudge's jump started, back to the mode before it instead of the ring's next one.
    if in_plan && let Some(kind) = agent.take_permission_restore() {
        agent.plan_mode_pending = Some(false);
        agent.show_mode_switch_banner("Normal");
        tracing::info!("Mode cycle: Plan → the mode before plan");
        let mut effects = vec![Effect::SetSessionMode {
            session_id,
            mode_id: acp::SessionModeId::new(fuigo_tools::types::SessionMode::Default.as_id()),
        }];
        effects.extend(set_permission_mode(app, kind));
        return effects;
    }

    match (in_plan, in_auto, in_yolo) {
        // Normal to Plan
        (false, false, false) => {
            agent.plan_mode_pending = Some(true);
            agent.permission_before_plan = None;
            agent.show_mode_switch_banner("Plan");
            refresh_open_settings_modals(app);
            tracing::info!("Mode cycle: Normal → Plan");
            vec![Effect::SetSessionMode {
                session_id,
                mode_id: acp::SessionModeId::new(fuigo_tools::types::SessionMode::Plan.as_id()),
            }]
        }
        // Plan to Auto (classifier mode; exit plan, not always-approve)
        // When the auto feature is gated off, Plan goes to Always-Approve (skip Auto), matching the legacy cycle and respecting the yolo policy pin
        (true, false, false) => {
            agent.plan_mode_pending = Some(false);
            if !auto_gate {
                if let Some(warning) = yolo_locked {
                    set_yolo_mode_inner(app, false);
                    app.current_ui.permission_mode = Some("ask".into());
                    refresh_open_settings_modals(app);
                    if let Some(a) = app.agents.get_mut(&id) {
                        a.show_toast(warning);
                        a.show_mode_switch_banner("Normal");
                    }
                    tracing::info!(
                        "Mode cycle: Plan → Normal (auto gated, always-approve blocked by policy)"
                    );
                    // Exit Plan on the agent too; a policy pin must not strand the session in Plan.
                    return vec![
                        Effect::SetSessionMode {
                            session_id: session_id.clone(),
                            mode_id: acp::SessionModeId::new(
                                fuigo_tools::types::SessionMode::Default.as_id(),
                            ),
                        },
                        Effect::PersistPermissionMode {
                            before,
                            canonical: "ask",
                            session_id: Some(session_id),
                            persist: crate::app::actions::PermissionModePersist::Cycle(
                                prev_canonical,
                            ),
                        },
                    ];
                }
                if !pend_loosening(app, id, "always-approve", prev_canonical, &before) {
                    set_yolo_mode_inner(app, true);
                    app.current_ui.permission_mode = Some("always-approve".into());
                    refresh_open_settings_modals(app);
                    if let Some(a) = app.agents.get_mut(&id) {
                        a.show_mode_switch_banner("Always-Approve");
                    }
                }
                tracing::info!("Mode cycle: Plan → Always-Approve (auto gated)");
                return vec![
                    Effect::SetSessionMode {
                        session_id: session_id.clone(),
                        mode_id: acp::SessionModeId::new(
                            fuigo_tools::types::SessionMode::Default.as_id(),
                        ),
                    },
                    Effect::PersistPermissionMode {
                        before,
                        canonical: "always-approve",
                        session_id: Some(session_id),
                        persist: crate::app::actions::PermissionModePersist::Cycle(prev_canonical),
                    },
                ];
            }
            if !pend_loosening(app, id, "auto", prev_canonical, &before) {
                set_yolo_mode_inner(app, false);
                app.current_ui.permission_mode = Some("auto".into());
                refresh_open_settings_modals(app);
                if let Some(a) = app.agents.get_mut(&id) {
                    a.show_mode_switch_banner("Auto");
                }
            }
            tracing::info!("Mode cycle: Plan → Auto");
            vec![
                Effect::SetSessionMode {
                    session_id: session_id.clone(),
                    mode_id: acp::SessionModeId::new(
                        fuigo_tools::types::SessionMode::Default.as_id(),
                    ),
                },
                Effect::PersistPermissionMode {
                    before,
                    canonical: "auto",
                    session_id: Some(session_id),
                    persist: crate::app::actions::PermissionModePersist::Cycle(prev_canonical),
                },
            ]
        }
        // Auto to Always-Approve (or Normal when policy pins yolo off)
        (false, true, false) => {
            if let Some(warning) = yolo_locked {
                set_yolo_mode_inner(app, false);
                app.current_ui.permission_mode = Some("ask".into());
                refresh_open_settings_modals(app);
                if let Some(a) = app.agents.get_mut(&id) {
                    a.show_toast(warning);
                    a.show_mode_switch_banner("Normal");
                }
                tracing::info!("Mode cycle: Auto → Normal (always-approve blocked by policy)");
                return vec![Effect::PersistPermissionMode {
                    before,
                    canonical: "ask",
                    session_id: Some(session_id),
                    persist: crate::app::actions::PermissionModePersist::Cycle(prev_canonical),
                }];
            }
            if !pend_loosening(app, id, "always-approve", prev_canonical, &before) {
                set_yolo_mode_inner(app, true);
                app.current_ui.permission_mode = Some("always-approve".into());
                refresh_open_settings_modals(app);
                if let Some(a) = app.agents.get_mut(&id) {
                    a.show_mode_switch_banner("Always-Approve");
                }
            }
            tracing::info!("Mode cycle: Auto → Always-Approve");
            vec![Effect::PersistPermissionMode {
                before,
                canonical: "always-approve",
                session_id: Some(session_id),
                persist: crate::app::actions::PermissionModePersist::Cycle(prev_canonical),
            }]
        }
        // Always-Approve to Normal
        (false, _, true) => {
            set_yolo_mode_inner(app, false);
            app.current_ui.permission_mode = Some("ask".into());
            refresh_open_settings_modals(app);
            if let Some(a) = app.agents.get_mut(&id) {
                a.show_mode_switch_banner("Normal");
            }
            tracing::info!("Mode cycle: Always-Approve → Normal");
            vec![Effect::PersistPermissionMode {
                before,
                canonical: "ask",
                session_id: Some(session_id),
                persist: crate::app::actions::PermissionModePersist::Cycle(prev_canonical),
            }]
        }

        // Plan + Auto to Auto: exit plan but keep the classifier
        // Without this explicit arm the state falls to `_` and would reset to Normal/ask
        (true, true, false) => {
            agent.plan_mode_pending = Some(false);
            if !pend_loosening(app, id, "auto", prev_canonical, &before) {
                app.current_ui.permission_mode = Some("auto".into());
                refresh_open_settings_modals(app);
                if let Some(a) = app.agents.get_mut(&id) {
                    a.show_mode_switch_banner("Auto");
                }
            }
            tracing::info!("Mode cycle: Plan+Auto → Auto (exit plan, keep classifier)");
            vec![
                Effect::SetSessionMode {
                    session_id: session_id.clone(),
                    mode_id: acp::SessionModeId::new(
                        fuigo_tools::types::SessionMode::Default.as_id(),
                    ),
                },
                Effect::PersistPermissionMode {
                    before,
                    canonical: "auto",
                    session_id: Some(session_id),
                    persist: crate::app::actions::PermissionModePersist::Cycle(prev_canonical),
                },
            ]
        }

        // Any other combination resets to Normal
        // `set_yolo_mode_inner` runs only when actually in YOLO (avoids spurious telemetry)
        _ => {
            agent.plan_mode_pending = Some(false);
            // NLL releases the `agent` borrow after the assignment above; `set_yolo_mode_inner(app, …)` can reborrow below
            if in_yolo {
                set_yolo_mode_inner(app, false);
            }
            app.current_ui.permission_mode = Some("ask".into());
            refresh_open_settings_modals(app);
            if let Some(a) = app.agents.get_mut(&id) {
                a.show_mode_switch_banner("Normal");
            }
            tracing::info!("Mode cycle: mixed state → Normal");
            let mut effects = vec![];
            if in_plan {
                effects.push(Effect::SetSessionMode {
                    session_id: session_id.clone(),
                    mode_id: acp::SessionModeId::new(
                        fuigo_tools::types::SessionMode::Default.as_id(),
                    ),
                });
            }
            if in_yolo || in_auto {
                effects.push(Effect::PersistPermissionMode {
                    before,
                    canonical: "ask",
                    session_id: Some(session_id),
                    persist: crate::app::actions::PermissionModePersist::Cycle(prev_canonical),
                });
            }
            effects
        }
    }
}
