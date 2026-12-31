//! Tests for plan, yolo, auto, and permission mode transitions.

use super::*;

/// `ShowPlanNudge` is a no-op when its per-tip gate is off: no tip shown, no count burned, even on a drawable agent.
#[test]
fn show_plan_nudge_no_op_when_flag_off() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (80, 30);
    app.contextual_hints.plan_mode = false;

    let effects = dispatch(Action::ShowPlanNudge, &mut app);
    assert!(effects.is_empty());
    assert!(app.tip_seen_counts.is_empty(), "no count burned");
    assert!(!app.agents[&id].ephemeral_tip.is_active());
}

/// `ShowPlanNudge` with the tip on and a drawable agent shows the tip and increments the per-session seen count once (in memory, no effects).
#[test]
fn show_plan_nudge_shows_and_counts_when_flag_on() {
    use crate::tips::plan_nudge::PLAN_NUDGE_SEEN_KEY;
    let mut app = test_app_with_agent();
    app.contextual_hints.plan_mode = true;
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (80, 30);

    let effects = dispatch(Action::ShowPlanNudge, &mut app);
    assert!(app.agents[&id].ephemeral_tip.is_active());
    assert_eq!(app.tip_seen_counts.get(PLAN_NUDGE_SEEN_KEY), Some(&1));
    assert!(
        effects.is_empty(),
        "seen count is in-memory; nothing persisted"
    );
}

/// `ShowWordSelectTip` is a no-op when its per-tip gate is off.
#[test]
fn show_word_select_tip_no_op_when_flag_off() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (80, 30);
    app.contextual_hints.word_select = false;

    let effects = dispatch(Action::ShowWordSelectTip, &mut app);
    assert!(effects.is_empty());
    assert!(app.tip_seen_counts.is_empty(), "no count burned");
    assert!(!app.agents[&id].ephemeral_tip.is_active());
}

/// `ShowWordSelectTip` shows and counts when the gate is on and selection is not already `word_select`.
#[test]
fn show_word_select_tip_shows_and_counts_when_flag_on() {
    use crate::appearance::TextSelection;
    use crate::tips::word_select::WORD_SELECT_TIP_SEEN_KEY;
    crate::appearance::cache::set_keep_text_selection(TextSelection::Flash);
    let mut app = test_app_with_agent();
    app.contextual_hints.word_select = true;
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (80, 30);

    let effects = dispatch(Action::ShowWordSelectTip, &mut app);
    assert!(app.agents[&id].ephemeral_tip.is_active());
    assert_eq!(app.tip_seen_counts.get(WORD_SELECT_TIP_SEEN_KEY), Some(&1));
    assert!(
        effects.is_empty(),
        "seen count is in-memory; nothing persisted"
    );
}

/// Already on `word_select`, the tip is redundant: skip without burning the count.
#[test]
fn show_word_select_tip_no_op_when_already_word_select() {
    use crate::appearance::TextSelection;
    crate::appearance::cache::set_keep_text_selection(TextSelection::WordSelect);
    let mut app = test_app_with_agent();
    app.contextual_hints.word_select = true;
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (80, 30);

    let effects = dispatch(Action::ShowWordSelectTip, &mut app);
    assert!(effects.is_empty());
    assert!(app.tip_seen_counts.is_empty());
    assert!(!app.agents[&id].ephemeral_tip.is_active());
    // Restore default so sibling tests don't inherit word_select.
    crate::appearance::cache::set_keep_text_selection(TextSelection::Flash);
}

/// Accepting the tip (its chord, with the tip on screen) flips the setting to `word_select`, persists it, and retires the tip.
#[test]
fn accept_word_select_tip_flips_setting_and_retires_tip() {
    use crate::appearance::TextSelection;
    use crate::settings::SettingValue;
    crate::appearance::cache::set_keep_text_selection(TextSelection::Flash);
    let mut app = test_app_with_agent();
    app.contextual_hints.word_select = true;
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (80, 30);
    let _ = dispatch(Action::ShowWordSelectTip, &mut app);
    assert!(app.agents[&id].ephemeral_tip.is_active());

    let effects = dispatch(Action::AcceptWordSelectTip, &mut app);
    assert!(
        crate::appearance::cache::load_keep_text_selection().selects_word(),
        "accept must flip the live setting to word_select"
    );
    assert!(
        !app.agents[&id].ephemeral_tip.is_active(),
        "accept must retire the tip"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::PersistSetting {
                key: "keep_text_selection",
                value: SettingValue::Enum("word_select"),
                ..
            }
        )),
        "accept must persist the setting, got: {effects:?}"
    );
    // Restore default so sibling tests don't inherit word_select.
    crate::appearance::cache::set_keep_text_selection(TextSelection::Flash);
}

/// The accept action is scoped to the tip: without the tip on screen it must not touch the setting.
/// Ctrl+Y outside the TTL keeps its normal meaning; a stray action must not become a global toggle.
#[test]
fn accept_word_select_tip_no_op_when_tip_not_showing() {
    use crate::appearance::TextSelection;
    crate::appearance::cache::set_keep_text_selection(TextSelection::Flash);
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (80, 30);
    assert!(!app.agents[&id].ephemeral_tip.is_active());

    let effects = dispatch(Action::AcceptWordSelectTip, &mut app);
    assert!(effects.is_empty());
    assert!(
        !crate::appearance::cache::load_keep_text_selection().selects_word(),
        "setting must be untouched without the tip"
    );
}

// ── /plan slash command tests ─────────────────────────────────────

#[test]
fn slash_plan_no_args_not_in_plan_enters_plan_mode() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    assert!(!app.agents[&id].plan_mode_active);
    assert!(app.agents[&id].plan_mode_pending.is_none());

    let effects = dispatch(Action::SendPrompt("/plan".into()), &mut app);

    // Emits SetSessionMode to enter plan mode
    assert_eq!(effects.len(), 1);
    assert!(
        matches!(&effects[0], Effect::SetSessionMode { mode_id, .. } if &*mode_id.0 == "plan"),
        "expected SetSessionMode(plan), got: {effects:?}"
    );
    // The optimistic pending state is set
    assert_eq!(app.agents[&id].plan_mode_pending, Some(true));
}

#[test]
fn slash_plan_no_args_already_in_plan_shows_plan() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().plan_mode_active = true;

    let effects = dispatch(Action::SendPrompt("/plan".into()), &mut app);

    // No SetSessionMode; just show the plan (no async effect)
    assert!(effects.is_empty(), "expected no effects, got: {effects:?}");
}

#[test]
fn slash_plan_with_args_not_in_plan_enters_and_sends_prompt() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    let effects = dispatch(
        Action::SendPrompt("/plan add auth to the app".into()),
        &mut app,
    );

    // Emits a single SetModeThenPrompt: the mode switch and prompt are bundled into one sequential task to avoid a race
    assert_eq!(effects.len(), 1, "expected 1 effect, got: {effects:?}");
    assert!(
        matches!(
            &effects[0],
            Effect::SetModeThenPrompt { mode_id, text, .. }
                if &*mode_id.0 == "plan" && text.text == "add auth to the app"
        ),
        "expected SetModeThenPrompt(plan, \"add auth to the app\"), got: {effects:?}"
    );
    assert_eq!(app.agents[&id].plan_mode_pending, Some(true));
}

/// The `SendPrompt → SetModeThenPrompt` rewrap must forward the skill token ranges (offsets into the stripped desc).
/// The drained echo must style them.
/// A silent `Vec::new()` regression in the rewrap (or its handler) would compile clean and only show up as plain styling on the `/plan <desc>` path.
#[test]
fn slash_plan_desc_forwards_skill_token_ranges() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    super::prompt::register_pr_workflow_skill(&mut app, id);

    let effects = dispatch(
        Action::SendPrompt("/plan great /pr-workflow go".into()),
        &mut app,
    );

    assert_eq!(effects.len(), 1, "expected 1 effect, got: {effects:?}");
    match &effects[0] {
        Effect::SetModeThenPrompt {
            mode_id,
            text,
            skill_token_ranges,
            ..
        } => {
            assert_eq!(&*mode_id.0, "plan");
            assert_eq!(text.text, "great /pr-workflow go");
            assert_eq!(
                skill_token_ranges,
                &vec![6..18],
                "offsets recomputed against the stripped desc"
            );
        }
        other => panic!("expected SetModeThenPrompt, got {other:?}"),
    }
    // The drained echo block carries the same ranges against the stripped desc
    match &app.agents[&id].scrollback.get(0).unwrap().block {
        RenderBlock::UserPrompt(b) => {
            assert_eq!(b.skill_token_ranges, vec![6..18]);
        }
        other => panic!("expected UserPrompt, got {other:?}"),
    }
}

#[test]
fn slash_plan_with_args_already_in_plan_is_noop() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().plan_mode_active = true;

    let effects = dispatch(
        Action::SendPrompt("/plan add auth to the app".into()),
        &mut app,
    );

    assert!(effects.is_empty(), "expected no effects, got: {effects:?}");
    assert!(read_toast(&app).contains("/view-plan"));
}

/// Multi-agent fan-out (sibling for `plan_mode`).
/// `Action::SetPlanMode(On)` populates the active agent's `plan_mode_pending` and never touches other agents in the registry.
/// The contract differs from `multiline_mode`: `plan_mode_pending` is an `Option<bool>` (optimistic stash), so the non-active agent must stay `None`.
#[test]
fn set_plan_mode_mutates_only_active_agent_not_others() {
    let mut app = test_app_with_agent();
    insert_placeholder_agent(&mut app, AgentId(1));
    assert!(app.agents[&AgentId(0)].plan_mode_pending.is_none());
    assert!(app.agents[&AgentId(1)].plan_mode_pending.is_none());

    let _ = dispatch(
        Action::SetPlanMode(crate::app::actions::PlanModeKind::On),
        &mut app,
    );

    assert_eq!(
        app.agents[&AgentId(0)].plan_mode_pending,
        Some(true),
        "active agent must have optimistic plan_mode_pending = Some(true)",
    );
    assert!(
        app.agents[&AgentId(1)].plan_mode_pending.is_none(),
        "non-active agent must NOT receive the plan_mode pending state",
    );
    assert!(
        !app.agents[&AgentId(1)].plan_mode_active,
        "non-active agent's confirmed plan_mode_active must stay false",
    );
}

// -------------------------------------------------------------
// `set_yolo_mode` dispatcher unit tests (security-relevant)
//
// SHELL-owned, but with rollback
// A disk-write failure or a refusal routes through `roll_back_permission_mode`, which restores the tab and the window default from the change's snapshot
// The outer setter never re-emits `Effect::PersistPermissionMode` on rollback, so a persistent disk failure does not loop
//
// Security invariants the test suite pins:
//   - On YOLO ON: the per-agent permission_queue is drained with `AllowOnce` responses (auto-approve, NOT cancelled)
//   - The drain ALSO runs on a duplicate YOLO=ON dispatch (any permission queued between dispatches must be drained on the second)
//     Only telemetry and the "setting changed" tracing log are gated on transitions
//   - When a request offers no `AllowOnce` option, the drain falls back to `Cancelled`, NOT `AllowAlways`
//     That preserves the safety contract: YOLO never picks a more-permissive option than `AllowOnce`
//   - `app.current_ui.permission_mode` stays in lock-step with `agent.session.yolo_mode` so the modal snapshot is fresh
//   - `Effect::PersistPermissionMode { persist: PermissionModePersist::WithRollback(prev) }` is emitted exactly once per typed-setter dispatch
//     (see `app::actions::PermissionModePersist`)
//   - `TaskResult::PermissionModeSaveFailed` reverts the in-memory state via `roll_back_permission_mode` (no re-emit)
//     It refreshes any open settings modal (`rollback_permission_mode_refreshes_open_modal_snapshots`)
//   - Toast format:
//     - ON:  "⚠ Always-approve ON: all tool actions auto-run" (destructive-action variant)
//       Enabling YOLO is the single most security-relevant user action in the pager, so it gets a differentiated visual and body
//     - OFF: "✓ Always-approve: off" (standard success format, restoring the safe default)
//   - Failure toast: "✗ Could not save permission_mode: {error}"
//     `rollback_permission_mode_reverts_state_no_effect` pins the exact format via `assert_eq!`
// -------------------------------------------------------------

/// Slash gate sync: both toggles stay offered while modes change; only the auto feature gate suppresses `/auto`.
#[test]
fn permission_mode_slash_gate_offers_toggles_subject_to_auto_feature() {
    use crate::app::actions::PermissionModeKind;
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.auto_mode_gate = true;
    app.sync_permission_mode_slash_gate();

    let offered = |app: &AppView, name: &str| {
        app.agents[&id]
            .prompt
            .slash_controller
            .registry()
            .get(name)
            .is_some()
    };

    assert!(offered(&app, "always-approve"));
    assert!(offered(&app, "auto"));

    // Mode changes must not hide either toggle.
    let _ = dispatch(Action::SetYoloMode(true), &mut app);
    assert!(offered(&app, "always-approve"));
    assert!(offered(&app, "auto"));

    let _ = dispatch(
        Action::SetPermissionMode(PermissionModeKind::Auto),
        &mut app,
    );
    assert!(offered(&app, "always-approve"));
    assert!(offered(&app, "auto"));

    // Gate off: only `/auto` disappears
    app.auto_mode_gate = false;
    app.sync_permission_mode_slash_gate();
    assert!(offered(&app, "always-approve"));
    assert!(!offered(&app, "auto"));
}

/// End-to-end via slash submission: `/always-approve` and `/auto` toggle off when re-run and cross-switch when the other is active.
#[test]
fn slash_always_approve_and_auto_toggle_and_cross_switch() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.auto_mode_gate = true;
    app.sync_permission_mode_slash_gate();

    // Off to always-approve
    let _ = dispatch_confirmed(Action::SendPrompt("/always-approve".into()), &mut app);
    assert!(app.agents[&id].session.is_yolo());
    assert!(!app.agents[&id].session.is_auto());

    // Always-approve to auto (cross-switch)
    let _ = dispatch_confirmed(Action::SendPrompt("/auto".into()), &mut app);
    assert!(!app.agents[&id].session.is_yolo());
    assert!(app.agents[&id].session.is_auto());

    // Auto to ask (toggle off)
    let _ = dispatch_confirmed(Action::SendPrompt("/auto".into()), &mut app);
    assert!(!app.agents[&id].session.is_yolo());
    assert!(!app.agents[&id].session.is_auto());

    // Off to auto
    let _ = dispatch_confirmed(Action::SendPrompt("/auto".into()), &mut app);
    assert!(app.agents[&id].session.is_auto());

    // Auto to always-approve (cross-switch)
    let _ = dispatch_confirmed(Action::SendPrompt("/always-approve".into()), &mut app);
    assert!(app.agents[&id].session.is_yolo());
    assert!(!app.agents[&id].session.is_auto());

    // Always-approve to ask (toggle off)
    let _ = dispatch_confirmed(Action::SendPrompt("/always-approve".into()), &mut app);
    assert!(!app.agents[&id].session.is_yolo());
    assert!(!app.agents[&id].session.is_auto());
}

#[test]
fn set_yolo_mode_off_to_on_emits_persist_with_rollback() {
    let mut app = test_app_with_agent();
    // Default is yolo=false.
    assert!(!app.agents[&AgentId(0)].session.is_yolo());

    let effects = dispatch_confirmed(Action::SetYoloMode(true), &mut app);

    // In-memory state mutated.
    assert!(
        app.agents[&AgentId(0)].session.is_yolo(),
        "session.yolo_mode must flip to true"
    );
    assert!(app.default_yolo, "app.default_yolo must mirror the toggle");
    assert_eq!(
        app.current_ui.permission_mode.as_deref(),
        Some("always-approve"),
        "current_ui.permission_mode must mirror the canonical string",
    );

    // Exactly one Effect with the right rollback payload.
    assert_eq!(effects.len(), 1, "expected exactly one Effect");
    match &effects[0] {
        Effect::PersistPermissionMode {
            canonical,
            persist,
            session_id,
            ..
        } => {
            assert_eq!(*canonical, "always-approve");
            assert_eq!(
                *persist,
                crate::app::actions::PermissionModePersist::WithRollback("ask"),
                "rollback must revert to the prior canonical (was 'ask')"
            );
            // Assert session_id explicitly, not hidden behind `..`
            // A regression that dropped it silently broke the ACP notification gate at effects.rs
            assert!(
                session_id.is_some(),
                "session_id must be threaded through for ACP notification gating"
            );
        }
        other => panic!("expected PersistPermissionMode, got {other:?}"),
    }
}

/// Enabling always-approve while plan mode is active must warn that the plan-mode edit gate stays binding.
/// The standard "all tool actions auto-run" toast would overpromise: the shell rejects non-plan-file edits in plan mode regardless of yolo.
#[test]
fn set_yolo_mode_on_under_plan_uses_plan_aware_toast() {
    let mut app = test_app_with_agent();
    app.agents.get_mut(&AgentId(0)).unwrap().plan_mode_active = true;

    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);

    let toast = app.agents[&AgentId(0)]
        .toast
        .as_ref()
        .map(|(s, _)| s.clone())
        .expect("toast must be set");
    assert_eq!(toast, YOLO_ON_UNDER_PLAN_TOAST);

    // Pending (optimistic) plan state counts too, same as the flag renderer
    let mut app = test_app_with_agent();
    app.agents.get_mut(&AgentId(0)).unwrap().plan_mode_pending = Some(true);
    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);
    let toast = app.agents[&AgentId(0)]
        .toast
        .as_ref()
        .map(|(s, _)| s.clone())
        .expect("toast must be set");
    assert_eq!(toast, YOLO_ON_UNDER_PLAN_TOAST);

    // Without plan mode the standard destructive toast is unchanged.
    let mut app = test_app_with_agent();
    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);
    let toast = app.agents[&AgentId(0)]
        .toast
        .as_ref()
        .map(|(s, _)| s.clone())
        .expect("toast must be set");
    assert_eq!(
        toast,
        "\u{26A0} Always-approve ON: all tool actions auto-run"
    );
}

/// The settings-modal path (`SetPermissionMode(AlwaysApprove)`) gets the same plan-aware toast as the Ctrl+O path.
#[test]
fn set_permission_mode_always_approve_under_plan_uses_plan_aware_toast() {
    use crate::app::actions::PermissionModeKind;
    let mut app = test_app_with_agent();
    app.agents.get_mut(&AgentId(0)).unwrap().plan_mode_active = true;

    let _ = dispatch_confirmed(
        Action::SetPermissionMode(PermissionModeKind::AlwaysApprove),
        &mut app,
    );

    let toast = app.agents[&AgentId(0)]
        .toast
        .as_ref()
        .map(|(s, _)| s.clone())
        .expect("toast must be set");
    assert_eq!(toast, YOLO_ON_UNDER_PLAN_TOAST);
}

#[test]
fn set_yolo_mode_on_to_off_emits_persist_with_rollback() {
    use crate::settings::SettingValue;
    let mut app = test_app_with_agent();
    // Pre-set yolo=true via the typed setter so the rollback value is captured correctly
    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);
    assert!(app.agents[&AgentId(0)].session.is_yolo());

    let effects = dispatch_confirmed(Action::SetYoloMode(false), &mut app);

    assert!(!app.agents[&AgentId(0)].session.is_yolo());
    assert!(!app.default_yolo);
    assert_eq!(app.current_ui.permission_mode.as_deref(), Some("ask"));

    match &effects[0] {
        Effect::PersistPermissionMode {
            canonical,
            persist,
            session_id,
            ..
        } => {
            assert_eq!(*canonical, "ask");
            assert_eq!(
                *persist,
                crate::app::actions::PermissionModePersist::WithRollback("always-approve"),
                "rollback must revert to the prior canonical (was 'always-approve')"
            );
            assert!(session_id.is_some(), "session_id must be threaded");
        }
        other => panic!("expected PersistPermissionMode, got {other:?}"),
    }

    // Defense-in-depth: pin that the `SettingValue` re-export still imports at the test boundary
    // Pruning the public re-export would silently break the settings_e2e crate
    let _ = SettingValue::Enum("ask");
}

#[test]
fn yolo_on_drain_clears_double_click_tracker() {
    let mut app = test_app_with_agent();
    let _rx = enqueue_permission_with_enable_always_approve(&mut app);

    app.agents
        .get_mut(&AgentId(0))
        .unwrap()
        .last_permission_click = Some((Instant::now(), 1));

    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);

    let agent = &app.agents[&AgentId(0)];
    assert!(agent.permission_queue.is_empty());
    assert!(
        agent.last_permission_click.is_none(),
        "YOLO-on drain must invalidate the armed click"
    );
}

/// When the user picks the "enable-always-approve" option:
///
/// 1. The shell receives a `Selected{option_id: ENABLE_ALWAYS_APPROVE_OPTION_ID}` response.
///    The shell's `map_selected_outcome` resolves this to `PromptOutcome::AllowOnce`.
///    The tool call that asked is allowed exactly once (no per-tool whitelisting).
/// 2. The dispatcher returns a `PersistPermissionMode` effect with canonical `"always-approve"`.
///    That is what flips `[ui] permission_mode` on disk AND fires the `fuigo/yolo_mode_changed` ACP notification back to the shell.
/// 3. The agent's per-session `yolo_mode` flag is flipped to true.
///    Subsequent permission requests are then auto-approved by `handle_permission_request`.
///
/// A regression in any of these three legs would break the "one click to enable always-approve mode" contract.
#[test]
fn enable_always_approve_sends_response_and_flips_yolo_and_persists() {
    use std::sync::Arc;

    let mut app = test_app_with_agent();
    let mut response_rx = enqueue_permission_with_enable_always_approve(&mut app);

    // Sanity: YOLO is OFF before selecting the option.
    assert!(
        !app.agents[&AgentId(0)].session.is_yolo(),
        "precondition: YOLO must be off",
    );

    let effects = dispatch_confirmed(
        Action::PermissionSelect(acp::PermissionOptionId::new(Arc::from(
            fuigo_workspace::permission::ENABLE_ALWAYS_APPROVE_OPTION_ID,
        ))),
        &mut app,
    );

    // (1) The shell sees the option_id we picked. The kind is `AllowOnce` on the wire.
    //     The shell's `map_selected_outcome` resolves the id under the `AllowOnce` branch and returns `PromptOutcome::AllowOnce`
    //     Verify the id round-trips
    match response_rx.try_recv() {
        Ok(Ok(acp::RequestPermissionResponse {
            outcome:
                acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome {
                    option_id,
                    ..
                }),
            ..
        })) => {
            assert_eq!(
                option_id.0.as_ref(),
                fuigo_workspace::permission::ENABLE_ALWAYS_APPROVE_OPTION_ID,
                "the response must echo the picked option_id",
            );
        }
        other => {
            panic!("enable-always-approve must produce a Selected response, got {other:?}",)
        }
    }

    // (2) The dispatcher returns a PersistPermissionMode effect with
    //     canonical "always-approve". This is the bridge that writes
    //     ~/.fuigo/config.toml AND fires fuigo/yolo_mode_changed.
    let persist = effects
        .iter()
        .find_map(|e| match e {
            Effect::PersistPermissionMode { canonical, .. } => Some(*canonical),
            _ => None,
        })
        .expect(
            "enable-always-approve must emit PersistPermissionMode so the toggle persists \
                 across sessions and the shell's permission manager learns about it",
        );
    assert_eq!(
        persist, "always-approve",
        "PersistPermissionMode canonical must be `always-approve` (not `ask`/`default`)",
    );

    // (3) Per-session YOLO flag is flipped; future prompts will be auto-approved in `handle_permission_request`
    assert!(
        app.agents[&AgentId(0)].session.is_yolo(),
        "session.yolo_mode must be flipped on after selecting enable-always-approve",
    );
    // Global default mirror also flipped.
    assert!(
        app.default_yolo,
        "app.default_yolo must be flipped on (used as initial value for new agents)",
    );
}

/// If the user picks "enable-always-approve" while YOLO is ALREADY on, the dispatcher must NOT re-emit `PersistPermissionMode`.
/// That would queue a redundant disk write and ACP notification.
/// In practice YOLO-on suppresses the permission panel (`handle_permission_request` auto-approves), so this state is only reachable in tests.
/// The idempotency guard still matters for future code paths that might pre-seed YOLO state.
#[test]
fn enable_always_approve_is_idempotent_when_yolo_already_on() {
    use std::sync::Arc;

    let mut app = test_app_with_agent();

    // Pre-flip YOLO on. We bypass the panel suppression by injecting the permission AFTER the flip, exercising the idempotency guard directly.
    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);
    assert!(app.agents[&AgentId(0)].session.is_yolo());

    let mut response_rx = enqueue_permission_with_enable_always_approve(&mut app);

    let effects = dispatch_confirmed(
        Action::PermissionSelect(acp::PermissionOptionId::new(Arc::from(
            fuigo_workspace::permission::ENABLE_ALWAYS_APPROVE_OPTION_ID,
        ))),
        &mut app,
    );

    // Response still flows (the current request is allowed once).
    match response_rx.try_recv() {
        Ok(Ok(acp::RequestPermissionResponse {
            outcome: acp::RequestPermissionOutcome::Selected(_),
            ..
        })) => {}
        other => panic!("expected Selected response, got {other:?}"),
    }

    // No redundant PersistPermissionMode. (The initial SetYoloMode dispatch above already produced one for the YOLO-flip.)
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::PersistPermissionMode { .. })),
        "redundant PersistPermissionMode when YOLO already on — the dispatcher \
             must short-circuit to avoid double-writing config.toml and double-firing \
             fuigo/yolo_mode_changed",
    );
}

/// **Security-critical fallback:**
/// when a queued permission has NO `AllowOnce` option (only `AllowAlways` / `RejectAlways`), the drain MUST send `Cancelled`.
/// Falling through to `AllowAlways` silently would whitelist the operation indefinitely.
///
/// This pins the safety contract: YOLO never auto-picks a more-permissive option than `AllowOnce`.
/// A regression that added an `else if find(AllowAlways)` fallback would let a single YOLO toggle whitelist operations forever.
#[test]
fn set_yolo_mode_on_with_no_allow_once_option_sends_cancelled() {
    use crate::views::permission_view::{PermissionFocus, PermissionViewState};
    use std::sync::Arc;

    let mut app = test_app_with_agent();
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();

    // Inject a permission with only AllowAlways and RejectAlways (NO AllowOnce)
    // The drain must NOT pick AllowAlways even though it's the only "Allow" option; that would breach the safety contract
    let (response_tx, mut response_rx) = tokio::sync::oneshot::channel();
    let request = acp::RequestPermissionRequest::new(
        acp::SessionId::new(Arc::from("test-sess")),
        acp::ToolCallUpdate::new(
            acp::ToolCallId::new(Arc::from("tc-noallow-1")),
            acp::ToolCallUpdateFields::default(),
        ),
        vec![
            acp::PermissionOption::new(
                acp::PermissionOptionId::new(Arc::from("opt-allow-always")),
                "Allow always",
                acp::PermissionOptionKind::AllowAlways,
            ),
            acp::PermissionOption::new(
                acp::PermissionOptionId::new(Arc::from("opt-reject-always")),
                "Reject always",
                acp::PermissionOptionKind::RejectAlways,
            ),
        ],
    );
    let options = request.options.clone();
    agent.permission_queue.push_back(PermissionViewState {
        request: fuigo_acp_lib::AcpArgs {
            request,
            response_tx,
        },
        id: 1,
        focus: PermissionFocus::Options,
        options,
        active_idx: 0,
        bash_highlights: None,
        bash_selection_count: 0,
        bash_deny_selection_count: 0,
        bash_command_raw: None,
        mcp_scope: None,
        title: "noallow-test".to_string(),
        description: vec![],
        args_expanded: false,
        desc_scroll: 0,
        subagent_label: None,
        auto_review: None,
        painted_rows: vec![],
        pattern: String::new(),
        options_scroll_offset: 0,
    });

    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);

    assert!(app.agents[&AgentId(0)].permission_queue.is_empty());
    // Cancelled (NOT Selected{AllowAlways}).
    match response_rx.try_recv() {
        Ok(Ok(acp::RequestPermissionResponse {
            outcome: acp::RequestPermissionOutcome::Cancelled,
            ..
        })) => {
            // Correct: preserved the safety contract
        }
        Ok(Ok(acp::RequestPermissionResponse {
            outcome:
                acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome {
                    option_id,
                    ..
                }),
            ..
        })) => panic!(
            "drain picked `{option_id:?}` instead of Cancelled — SAFETY CONTRACT \
                 VIOLATION: YOLO must never pick a more-permissive option than AllowOnce. \
                 Either AllowAlways (whitelist forever) or RejectAlways (deny forever) \
                 would be wrong; the drain must Cancel and let the caller's higher level \
                 decide.",
        ),
        other => panic!("expected Cancelled response, got {other:?}"),
    }
}

#[test]
fn enabling_always_approve_leaves_screen_questions_for_the_user() {
    let mut app = test_app_with_agent();
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    let mut ordinary = push_synthetic_permission(agent, 1, vec![("allow-once", "Yes")]);
    let mut cards = Vec::new();
    for id in [2, 3] {
        cards.push(push_synthetic_permission(
            agent,
            id,
            vec![("allow-once", "Yes")],
        ));
        let card = agent.permission_queue.back_mut().unwrap();
        card.request.request.meta = serde_json::json!({"fuigo/screen":true})
            .as_object()
            .cloned();
    }
    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);
    assert!(ordinary.try_recv().is_ok());
    let queue = &app.agents[&AgentId(0)].permission_queue;
    assert_eq!(queue.iter().map(|p| p.id).collect::<Vec<_>>(), [2, 3]);
    for mut rx in cards {
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
    }
}

/// **Security-critical multi-item drain:** the drain loop must fully empty the queue, not stop at the first item.
/// A regression that swapped `drain(..)` for `pop_front()` would silently leak queued permissions on YOLO toggle.
/// With 3 items in the queue, this catches an off-by-N drain bug.
#[test]
fn set_yolo_mode_on_drains_multi_item_queue() {
    use crate::views::permission_view::{PermissionFocus, PermissionViewState};
    use std::sync::Arc;

    let mut app = test_app_with_agent();
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();

    // Inject 3 permissions, each with AllowOnce.
    let mut response_rxs = Vec::new();
    for i in 0..3u32 {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        response_rxs.push(response_rx);
        let request = acp::RequestPermissionRequest::new(
            acp::SessionId::new(Arc::from("test-sess")),
            acp::ToolCallUpdate::new(
                acp::ToolCallId::new(Arc::from(format!("tc-multi-{i}"))),
                acp::ToolCallUpdateFields::default(),
            ),
            vec![acp::PermissionOption::new(
                acp::PermissionOptionId::new(Arc::from(format!("opt-allow-once-{i}"))),
                "Allow once",
                acp::PermissionOptionKind::AllowOnce,
            )],
        );
        let options = request.options.clone();
        agent.permission_queue.push_back(PermissionViewState {
            request: fuigo_acp_lib::AcpArgs {
                request,
                response_tx,
            },
            id: i as usize + 1,
            focus: PermissionFocus::Options,
            options,
            active_idx: 0,
            bash_highlights: None,
            bash_selection_count: 0,
            bash_deny_selection_count: 0,
            bash_command_raw: None,
            mcp_scope: None,
            title: format!("multi-{i}"),
            description: vec![],
            args_expanded: false,
            desc_scroll: 0,
            subagent_label: None,
            auto_review: None,
            painted_rows: vec![],
            pattern: String::new(),
            options_scroll_offset: 0,
        });
    }
    assert_eq!(agent.permission_queue.len(), 3);

    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);

    assert!(
        app.agents[&AgentId(0)].permission_queue.is_empty(),
        "multi-item drain must fully empty the queue",
    );
    // All 3 channels received the AllowOnce response.
    for (i, mut rx) in response_rxs.into_iter().enumerate() {
        match rx.try_recv() {
            Ok(Ok(acp::RequestPermissionResponse {
                outcome: acp::RequestPermissionOutcome::Selected(_),
                ..
            })) => {} // OK
            other => panic!(
                "item {i} did not receive AllowOnce Selected response: {other:?} — \
                     drain skipped items beyond the first?",
            ),
        }
    }
}

/// **Security-critical:** re-dispatching `SetYoloMode(true)` when already on MUST still drain permissions that arrived between the two dispatches.
/// A future "optimization" that skipped the drain on no-op redispatch would lose security-critical state.
#[test]
fn set_yolo_mode_on_duplicate_dispatch_still_drains_queue() {
    use crate::views::permission_view::{PermissionFocus, PermissionViewState};
    use std::sync::Arc;

    let mut app = test_app_with_agent();
    // First dispatch: turn YOLO ON. Queue is empty so no drain.
    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);
    assert!(app.agents[&AgentId(0)].session.is_yolo());

    // Now inject a permission AFTER the first dispatch.
    let (response_tx, mut response_rx) = tokio::sync::oneshot::channel();
    let request = acp::RequestPermissionRequest::new(
        acp::SessionId::new(Arc::from("test-sess")),
        acp::ToolCallUpdate::new(
            acp::ToolCallId::new(Arc::from("tc-dup-1")),
            acp::ToolCallUpdateFields::default(),
        ),
        vec![acp::PermissionOption::new(
            acp::PermissionOptionId::new(Arc::from("opt-allow-once")),
            "Allow once",
            acp::PermissionOptionKind::AllowOnce,
        )],
    );
    let options = request.options.clone();
    app.agents
        .get_mut(&AgentId(0))
        .unwrap()
        .permission_queue
        .push_back(PermissionViewState {
            request: fuigo_acp_lib::AcpArgs {
                request,
                response_tx,
            },
            id: 1,
            focus: PermissionFocus::Options,
            options,
            active_idx: 0,
            bash_highlights: None,
            bash_selection_count: 0,
            bash_deny_selection_count: 0,
            bash_command_raw: None,
            mcp_scope: None,
            title: "dup-test".to_string(),
            description: vec![],
            args_expanded: false,
            desc_scroll: 0,
            subagent_label: None,
            auto_review: None,
            painted_rows: vec![],
            pattern: String::new(),
            options_scroll_offset: 0,
        });

    // Second dispatch (same value): MUST still drain. A "skip-drain-on-no-op" regression would leak this permission.
    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);

    assert!(
        app.agents[&AgentId(0)].permission_queue.is_empty(),
        "duplicate YOLO=true dispatch MUST drain any permission that arrived \
             between dispatches — Security Issue 27 regression",
    );
    match response_rx.try_recv() {
        Ok(Ok(acp::RequestPermissionResponse {
            outcome: acp::RequestPermissionOutcome::Selected(_),
            ..
        })) => {} // OK
        other => panic!(
            "duplicate dispatch must auto-approve the newly queued permission, got {other:?}",
        ),
    }
}

/// Idempotent re-dispatch: re-dispatching the same value still emits a `PersistPermissionMode` and re-fires the toast.
/// PAGER setters short-circuit instead.
/// The SHARED setter contract is "always toast, always persist on save".
/// A duplicate dispatch is therefore a no-op on state but still confirms via toast and disk write.
///
/// **Contract:** `persist` is `WithRollback(new)` even on a no-op dispatch (prev == new).
/// The disk write that follows is idempotent on disk, so the only observable side effects of a duplicate are the toast and the (no-op) drain.
///
/// Pin EVERY state field after the redispatch, AND prove the toast was actually re-fired.
/// Clearing it between dispatches proves the second toast isn't the first one lingering.
#[test]
fn set_yolo_mode_redispatch_same_value_still_emits_effect_and_toast() {
    let mut app = test_app_with_agent();
    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);
    assert!(app.agents[&AgentId(0)].toast.is_some());
    // Clear the toast: prove the second dispatch RE-FIRES the toast (not just "the first toast is still visible")
    app.agents.get_mut(&AgentId(0)).unwrap().toast = None;

    let effects = dispatch_confirmed(Action::SetYoloMode(true), &mut app);

    assert_eq!(
        effects.len(),
        1,
        "duplicate dispatch must still emit PersistPermissionMode"
    );
    match &effects[0] {
        Effect::PersistPermissionMode {
            canonical,
            persist,
            session_id,
            ..
        } => {
            assert_eq!(
                *canonical, "always-approve",
                "Effect.canonical must be 'always-approve' on duplicate YOLO=true",
            );
            assert_eq!(
                *persist,
                crate::app::actions::PermissionModePersist::WithRollback("always-approve"),
                "redispatch from yolo='always-approve' → rollback to 'always-approve' (no-op)"
            );
            assert!(
                session_id.is_some(),
                "session_id must be threaded through on duplicate dispatch"
            );
        }
        other => panic!("expected PersistPermissionMode, got {other:?}"),
    }
    // Pin all state fields explicitly.
    assert!(
        app.agents[&AgentId(0)].session.is_yolo(),
        "session.yolo_mode must remain true",
    );
    assert!(app.default_yolo, "app.default_yolo must remain true");
    assert_eq!(
        app.current_ui.permission_mode.as_deref(),
        Some("always-approve"),
        "current_ui.permission_mode must remain at always-approve",
    );
    // Toast was cleared between dispatches, so `Some(_)` here proves the second dispatch re-fired the toast (not "carried over from the first")
    assert!(
        app.agents[&AgentId(0)].toast.is_some(),
        "second dispatch must re-fire the toast (proved by clearing between dispatches)",
    );
}

/// Toast string format: exact-equality pin.
///
/// **Destructive-action toast.**
/// The ON case uses `⚠ Always-approve ON: all tool actions auto-run` (a warning glyph and a body spelling out the consequence).
/// Enabling YOLO is the single most security-relevant user action in the pager.
/// The OFF case uses the standard `✓` success glyph and "Label: value" format (restoring the safe default).
#[test]
fn set_yolo_mode_toast_format() {
    let mut app = test_app_with_agent();
    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);
    let toast = app.agents[&AgentId(0)]
        .toast
        .as_ref()
        .map(|(s, _)| s.clone())
        .expect("toast must be set");
    assert_eq!(
        toast,
        "\u{26A0} Always-approve ON: all tool actions auto-run"
    );

    let _ = dispatch_confirmed(Action::SetYoloMode(false), &mut app);
    let toast = app.agents[&AgentId(0)]
        .toast
        .as_ref()
        .map(|(s, _)| s.clone())
        .expect("toast must be set");
    assert_eq!(toast, "\u{2713} Always-approve: off");
}

#[test]
fn set_yolo_mode_on_blocked_by_policy_pin() {
    let mut app = test_app_with_agent();
    app.yolo_policy_block = Some(POLICY_WARNING);

    let effects = dispatch(Action::SetYoloMode(true), &mut app);

    assert!(
        effects.is_empty(),
        "blocked enable must not emit any Effect (no persist), got {effects:?}",
    );
    assert!(
        !app.agents[&AgentId(0)].session.is_yolo(),
        "session.yolo_mode must stay off under the pin"
    );
    assert!(!app.default_yolo, "app.default_yolo must stay off");
    assert_eq!(
        app.current_ui.permission_mode, None,
        "canonical mirror must stay untouched"
    );
    assert_eq!(agent_toast(&app).as_deref(), Some(POLICY_WARNING));
}

#[test]
fn set_yolo_mode_off_allowed_under_policy_pin() {
    let mut app = test_app_with_agent();
    // ON while unpinned (e.g. state restored from before the pin landed).
    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);
    assert!(app.agents[&AgentId(0)].session.is_yolo());
    app.yolo_policy_block = Some(POLICY_WARNING);

    let effects = dispatch_confirmed(Action::SetYoloMode(false), &mut app);

    assert!(
        !app.agents[&AgentId(0)].session.is_yolo(),
        "the pin must not block flipping always-approve OFF"
    );
    assert_eq!(effects.len(), 1, "OFF persists normally");
    assert!(matches!(
        &effects[0],
        Effect::PersistPermissionMode {
            canonical: "ask",
            ..
        }
    ));
}

/// Shift+Tab cycle: Plan to Auto (always-approve is a later step).
/// Plan exit is pushed; PersistPermissionMode(auto) notifies the agent.
#[test]
fn cycle_mode_plan_to_auto_includes_persist_auto() {
    let mut app = test_app_with_agent();
    app.agents.get_mut(&AgentId(0)).unwrap().plan_mode_pending = Some(true);

    let effects = dispatch_confirmed(Action::CycleMode, &mut app);

    assert!(
        !app.agents[&AgentId(0)].session.is_yolo(),
        "auto mode must not enable yolo"
    );
    assert_eq!(app.agents[&AgentId(0)].plan_mode_pending, Some(false));
    assert_eq!(app.current_ui.permission_mode.as_deref(), Some("auto"));
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::PersistPermissionMode {
                canonical: "auto",
                ..
            }
        )),
        "expected PersistPermissionMode(auto), got {effects:?}"
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::SetSessionMode { .. })),
        "expected plan exit SetSessionMode, got {effects:?}"
    );
}

/// Feature gate OFF: the Shift+Tab cycle skips Auto entirely; Plan jumps straight to Always-Approve (legacy cycle), and "auto" is never persisted.
/// Drives the real `dispatch_cycle_mode` with `auto_mode_gate = false`.
#[test]
fn cycle_mode_plan_to_always_approve_when_auto_gated_off() {
    let mut app = test_app_with_agent();
    app.auto_mode_gate = false;
    app.agents.get_mut(&AgentId(0)).unwrap().plan_mode_pending = Some(true);

    let effects = dispatch_confirmed(Action::CycleMode, &mut app);

    assert_eq!(
        app.current_ui.permission_mode.as_deref(),
        Some("always-approve"),
        "gate OFF: Plan must skip Auto and land on Always-Approve"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::PersistPermissionMode {
                canonical: "always-approve",
                ..
            }
        )),
        "gate OFF: expected PersistPermissionMode(always-approve), got {effects:?}"
    );
    assert!(
        !effects.iter().any(|e| matches!(
            e,
            Effect::PersistPermissionMode {
                canonical: "auto",
                ..
            }
        )),
        "gate OFF: must never persist 'auto'"
    );
}

/// Auto to Always-Approve under the policy pin lands on Normal (ask), not yolo.
#[test]
fn cycle_mode_auto_to_always_approve_blocked_by_policy_pin() {
    let mut app = test_app_with_agent();
    app.yolo_policy_block = Some(POLICY_WARNING);
    // "In Auto" means the per-session flag the cycle reads (`is_auto()`), not just the global `current_ui` mirror; gate is on via `test_app`
    app.current_ui.permission_mode = Some("auto".into());
    app.agents.get_mut(&AgentId(0)).unwrap().session.auto_mode = true;

    let effects = dispatch(Action::CycleMode, &mut app);

    assert!(
        !app.agents[&AgentId(0)].session.is_yolo(),
        "the pin must keep yolo off through the cycle"
    );
    assert_eq!(app.current_ui.permission_mode.as_deref(), Some("ask"));
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::PersistPermissionMode {
                canonical: "ask",
                ..
            }
        )),
        "expected PersistPermissionMode(ask) under pin, got {effects:?}"
    );
    assert_eq!(agent_toast(&app).as_deref(), Some(POLICY_WARNING));
}

/// Legacy name kept for callers; Plan no longer jumps straight to Always-Approve.
#[test]
fn cycle_mode_plan_to_always_approve_blocked_by_policy_pin() {
    // With Auto inserted, Plan goes to Auto first; the pin is irrelevant on this step
    let mut app = test_app_with_agent();
    app.yolo_policy_block = Some(POLICY_WARNING);
    app.agents.get_mut(&AgentId(0)).unwrap().plan_mode_pending = Some(true);

    let effects = dispatch_confirmed(Action::CycleMode, &mut app);

    assert!(!app.agents[&AgentId(0)].session.is_yolo());
    assert_eq!(app.current_ui.permission_mode.as_deref(), Some("auto"));
    assert!(effects.iter().any(|e| matches!(
        e,
        Effect::PersistPermissionMode {
            canonical: "auto",
            ..
        }
    )));
}

/// Plan active while already in Auto: Shift+Tab follows Plan to Auto, exiting Plan but KEEPING the classifier.
/// The cycle must NOT fall to the `_` reset that clears auto back to ask (the Plan-plus-Auto regression).
#[test]
fn cycle_mode_plan_plus_auto_keeps_auto_not_reset() {
    let mut app = test_app_with_agent();
    app.current_ui.permission_mode = Some("auto".into());
    app.agents.get_mut(&AgentId(0)).unwrap().plan_mode_pending = Some(true);

    let effects = dispatch(Action::CycleMode, &mut app);

    assert!(
        !app.agents[&AgentId(0)].session.is_yolo(),
        "Plan+Auto cycle must not enable yolo"
    );
    assert_eq!(app.agents[&AgentId(0)].plan_mode_pending, Some(false));
    assert_eq!(
        app.current_ui.permission_mode.as_deref(),
        Some("auto"),
        "Plan+Auto must keep Auto, not reset to ask"
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::SetSessionMode { .. })),
        "expected plan exit SetSessionMode, got {effects:?}"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::PersistPermissionMode {
                canonical: "auto",
                ..
            }
        )),
        "expected PersistPermissionMode(auto), got {effects:?}"
    );
    assert!(
        !effects.iter().any(|e| matches!(
            e,
            Effect::PersistPermissionMode {
                canonical: "ask",
                ..
            }
        )),
        "Plan+Auto must not persist 'ask' (would mean a reset), got {effects:?}"
    );
}

/// Security regression (0.2.89).
/// Launch with `permission_mode = "always-approve"`, Shift+Tab on the welcome screen (no session yet) to Normal, then start the session.
/// The cycle must persist "ask" to disk or the stale config re-enables yolo on the next launch while the footer shows Normal.
#[test]
fn cycle_mode_pre_session_always_approve_to_normal_persists_ask() {
    let mut app = test_app_with_agent();
    // Launch-seeded always-approve: the global default (read by SessionFlags at CreateSession) and the per-agent flag the cycle arm matches on
    app.default_yolo = true;
    {
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.session.session_id = None;
        agent.session.yolo_mode = true;
    }

    let effects = dispatch(Action::CycleMode, &mut app);

    let agent = &app.agents[&AgentId(0)];
    assert!(
        !agent.session.is_yolo(),
        "Always-Approve → Normal must clear the staged yolo"
    );
    assert!(
        !app.default_yolo,
        "global default must clear so CreateSession seeds yoloMode=false"
    );
    assert_eq!(app.current_ui.permission_mode.as_deref(), Some("ask"));
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::PersistPermissionMode {
                canonical: "ask",
                session_id: None,
                persist: crate::app::actions::PermissionModePersist::BestEffort,
                ..
            }
        )),
        "pre-session Always-Approve → Normal must persist 'ask' \
         (stale config.toml relaunches yolo), got {effects:?}"
    );
}

/// Negative control for the pre-session persist: Normal to Plan changes the SESSION mode, not the permission mode.
/// There is nothing to write to `ui.permission_mode` (matches the with-session Normal-to-Plan arm).
#[test]
fn cycle_mode_pre_session_normal_to_plan_does_not_persist_permission_mode() {
    let mut app = test_app_with_agent();
    app.agents.get_mut(&AgentId(0)).unwrap().session.session_id = None;

    let effects = dispatch(Action::CycleMode, &mut app);

    assert_eq!(app.agents[&AgentId(0)].plan_mode_pending, Some(true));
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::PersistPermissionMode { .. })),
        "Normal → Plan must not touch the persisted permission mode, got {effects:?}"
    );
}

/// No active agent: a no-op (no panic, no effect, no mutation).
///
/// **Telemetry-no-op contract.**
/// The `set_yolo_mode_inner` early-return at the `app.active_view` guard MUST precede the `fuigo_telemetry::log_event` call.
/// Otherwise a no-agent dispatch would leak a `YoloToggled` telemetry event for an action that never happened.
/// We can't easily intercept the telemetry library from a unit test, but we DO pin that no side effects escape via the SHARED-state checks below.
/// Effect emission, default_yolo, and current_ui mutation sit behind the same guard as the telemetry call.
/// A refactor that hoists telemetry above the guard would therefore change these testable side effects, so this test catches the regression class.
#[test]
fn set_yolo_mode_no_op_when_no_active_agent() {
    let mut app = test_app(); // no agent; active_view is Welcome
    let default_yolo_before = app.default_yolo;
    let perm_mode_before = app.current_ui.permission_mode.clone();

    let effects = dispatch(Action::SetYoloMode(true), &mut app);
    assert!(
        effects.is_empty(),
        "no active agent → no Effect, got {effects:?}",
    );
    // Defense-in-depth: SHARED state must NOT mutate.
    assert_eq!(app.default_yolo, default_yolo_before);
    assert_eq!(app.current_ui.permission_mode, perm_mode_before);
}

/// Refresh contract: dispatching `SetYoloMode(true)` while the settings modal is open must refresh the modal's snapshots.
/// Both `pager_snapshot.yolo_mode` and `ui_snapshot.permission_mode` update; without this the indicator stays stale.
#[test]
fn set_yolo_mode_refreshes_open_modal_snapshots() {
    use crate::views::modal::ActiveModal;
    let mut app = test_app_with_agent();
    let _ = dispatch_confirmed(Action::OpenSettings, &mut app);

    let agent = app.agents.get(&AgentId(0)).unwrap();
    let Some(ActiveModal::Settings { state }) = &agent.active_modal else {
        panic!("expected Settings modal after OpenSettings dispatch")
    };
    assert!(
        !state.pager_snapshot.yolo_mode,
        "snapshot at open should be false (agent default)",
    );

    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);

    let agent = app.agents.get(&AgentId(0)).unwrap();
    let Some(ActiveModal::Settings { state }) = &agent.active_modal else {
        panic!("Settings modal must remain open across the dispatch")
    };
    assert!(
        state.pager_snapshot.yolo_mode,
        "pager_snapshot.yolo_mode must be refreshed to true",
    );
    assert_eq!(
        state.ui_snapshot.permission_mode.as_deref(),
        Some("always-approve"),
        "ui_snapshot.permission_mode must also refresh",
    );

    // Verify the modal would now toggle in the OTHER direction.
    let cur_value = crate::settings::current_value_for(
        "permission_mode",
        &state.ui_snapshot,
        &state.pager_snapshot,
    )
    .expect("permission_mode must resolve");
    assert_eq!(
        cur_value,
        crate::settings::SettingValue::Enum("always-approve"),
        "current_value_for must read the refreshed snapshot",
    );
}

// -------------------------------------------------------------
// Dispatch-layer integration tests for `Action::SetPermissionMode(kind)`
//
// The kind enum, the picker outcome layer (which Action gets dispatched), and the effect-routing layer (route fn) are covered elsewhere
// These tests cover the middle layer: `dispatch(Action::SetPermissionMode(kind))` calls `set_permission_mode`, which mutates state and emits effects
// The rollback for the "default" canonical is covered in `permissions.rs`
//
// The headline contract pinned here:
//   - `app.current_ui.permission_mode == kind.as_canonical()` after dispatch
//     That includes the post-inner override for `Default`, which the inner's bool projection would otherwise collapse onto "ask"
//   - `Effect::PersistPermissionMode { canonical, persist: WithRollback(prev_canonical), .. }` captures the PRIOR canonical.
//     `agent_permission_canonical` (the tab's own mode) does the capture
//     Headline case: `Default` to `AlwaysApprove` must produce `WithRollback("default")` so a disk failure rolls back to "default", not "ask"
//   - `permission_mode_toast(kind)` is the dispatched toast for each kind
//     `Default` toasts "✓ Permission mode: Default", `Ask` toasts "✓ Permission mode: Ask", and `AlwaysApprove` reuses the ⚠ `yolo_toast(true)`
//   - a failed save restores `current_ui.permission_mode = Some("default")` from the snapshot without re-emitting any Effect
// -------------------------------------------------------------

#[test]
fn set_permission_mode_default_overrides_canonical_to_default() {
    use crate::app::actions::PermissionModeKind;
    let mut app = test_app_with_agent();
    // Starts at default (yolo=false, permission_mode=None).
    assert!(!app.agents[&AgentId(0)].session.is_yolo());

    let effects = dispatch(
        Action::SetPermissionMode(PermissionModeKind::Default),
        &mut app,
    );

    // Yolo stays false (Default projects onto bool=false).
    assert!(!app.agents[&AgentId(0)].session.is_yolo());
    // Headline contract: the canonical override survives `set_yolo_mode_inner`'s bool-projection write to "ask"
    assert_eq!(
        app.current_ui.permission_mode.as_deref(),
        Some("default"),
        "PR 11 R1: set_permission_mode(Default) must override current_ui to 'default' \
             — the inner's bool projection would otherwise leave it at 'ask'",
    );

    // Effect carries the canonical "default" and a rollback to the pre-dispatch canonical "ask"
    // The prior `permission_mode` was None, falling through to "ask"
    assert_eq!(effects.len(), 1);
    match &effects[0] {
        Effect::PersistPermissionMode {
            canonical,
            persist,
            session_id,
            ..
        } => {
            assert_eq!(*canonical, "default");
            assert_eq!(
                *persist,
                crate::app::actions::PermissionModePersist::WithRollback("ask"),
                "rollback target captured from prior canonical (was None → 'ask')",
            );
            assert!(session_id.is_some());
        }
        other => panic!("expected PersistPermissionMode, got {other:?}"),
    }

    // Toast is the dedicated Default string, NOT `yolo_toast(false)`
    // `"✓ Always-approve: off"` would be the wrong wording for a Permission-mode picker commit
    let toast = app.agents[&AgentId(0)]
        .toast
        .as_ref()
        .map(|(s, _)| s.clone())
        .expect("toast must be set");
    assert_eq!(
        toast, "\u{2713} Permission mode: Default",
        "PR 11 R1 G-3 #12: Default toast is value-neutral; no parenthetical that lies \
             about runtime equivalence",
    );
}

#[test]
fn set_permission_mode_always_approve_from_default_captures_prev_canonical() {
    use crate::app::actions::PermissionModeKind;
    let mut app = test_app_with_agent();
    // Establish prior state: user is in "default" (yolo=false, current_ui.permission_mode = Some("default"))
    // This is the exact starting state the rollback path was designed to preserve
    let _ = dispatch_confirmed(
        Action::SetPermissionMode(PermissionModeKind::Default),
        &mut app,
    );
    assert_eq!(
        app.current_ui.permission_mode.as_deref(),
        Some("default"),
        "test setup: prior canonical must be 'default'",
    );

    // Now flip to AlwaysApprove.
    let effects = dispatch_confirmed(
        Action::SetPermissionMode(PermissionModeKind::AlwaysApprove),
        &mut app,
    );

    assert!(app.agents[&AgentId(0)].session.is_yolo());
    assert_eq!(
        app.current_ui.permission_mode.as_deref(),
        Some("always-approve"),
    );

    // **Headline rollback-preservation contract.**
    // Disk failure here must roll back to "default", NOT "ask" (which a bool projection of the prior yolo=false would produce)
    assert_eq!(effects.len(), 1);
    match &effects[0] {
        Effect::PersistPermissionMode {
            canonical, persist, ..
        } => {
            assert_eq!(*canonical, "always-approve");
            assert_eq!(
                *persist,
                crate::app::actions::PermissionModePersist::WithRollback("default"),
                "PR 11 R1 headline: prior canonical 'default' must be preserved in the \
                     rollback payload, NOT collapsed onto 'ask' by a bool projection",
            );
        }
        other => panic!("expected PersistPermissionMode, got {other:?}"),
    }

    // Toast is the destructive ⚠ variant
    // AlwaysApprove still reuses yolo_toast(true) because the user IS enabling YOLO, and the weight of the destructive warning is correct
    let toast = app.agents[&AgentId(0)]
        .toast
        .as_ref()
        .map(|(s, _)| s.clone())
        .expect("toast must be set");
    assert_eq!(
        toast, "\u{26A0} Always-approve ON: all tool actions auto-run",
        "AlwaysApprove arm preserves the destructive yolo_toast(true) — the warning \
             weight is correct for the YOLO transition",
    );
}

/// Mirror of the above for `SetYoloMode(true)` (Ctrl+O path).
/// The LIVE-precedence capture must also fix the bool entry point's rollback target when the on-disk mirror diverges from the LIVE state.
#[test]
fn set_yolo_mode_with_live_yolo_and_default_ui_mirror_rolls_back_to_default() {
    let mut app = test_app_with_agent();
    // Manually set up the divergence: agent yolo=true (LIVE), current_ui.permission_mode = Some("default")
    // The mirror says the user picked "Default" before something flipped yolo
    app.agents.get_mut(&AgentId(0)).unwrap().session.yolo_mode = true;
    app.default_yolo = true;
    app.current_ui.permission_mode = Some("default".into());

    // Ctrl+O (SetYoloMode(false)): exit YOLO
    // Without the LIVE branch fix, the rollback canonical would derive from the bool `prev` as "always-approve", losing the "default" preference
    // With the LIVE branch, `prev_yolo=true` returns "always-approve", which IS what the rollback should restore
    // The user was effectively in YOLO at dispatch time, regardless of what the mirror said
    //
    // The key invariant: the rollback target matches what the modal would have shown via `current_value_for` at dispatch time
    // Since LIVE yolo wins in `current_value_for`, it must also win here
    let effects = dispatch(Action::SetYoloMode(false), &mut app);
    match &effects[0] {
        Effect::PersistPermissionMode { persist, .. } => {
            assert_eq!(
                *persist,
                crate::app::actions::PermissionModePersist::WithRollback("always-approve"),
                "LIVE yolo=true must dominate the mirror's 'default' for the rollback \
                     canonical — matches current_value_for's precedence rule",
            );
        }
        other => panic!("expected PersistPermissionMode, got {other:?}"),
    }
}

/// Direct unit test for `permission_mode_toast` itself: pins the brand-consistent strings for each arm.
/// Defense-in-depth on top of the dispatch-layer toast assertions above; catches a refactor that changes the strings without going through dispatch.
#[test]
fn permission_mode_toast_returns_brand_consistent_strings() {
    use crate::app::actions::PermissionModeKind;
    assert_eq!(
        permission_mode_toast(PermissionModeKind::Default),
        "\u{2713} Permission mode: Default",
    );
    assert_eq!(
        permission_mode_toast(PermissionModeKind::Ask),
        "\u{2713} Permission mode: Ask",
    );
    // AlwaysApprove still goes through `yolo_toast(true)`, the destructive variant
    assert_eq!(
        permission_mode_toast(PermissionModeKind::AlwaysApprove),
        "\u{26A0} Always-approve ON: all tool actions auto-run",
    );
}

/// Normal to Plan: cycle_mode requests plan_mode_pending but does NOT touch YOLO state.
/// Pins that this step never mutates yolo.
#[test]
fn dispatch_cycle_mode_normal_to_plan_does_not_touch_yolo() {
    let mut app = test_app_with_agent();
    assert!(!app.agents[&AgentId(0)].session.is_yolo());

    let effects = dispatch(Action::CycleMode, &mut app);

    // Plan mode requested.
    assert_eq!(
        app.agents[&AgentId(0)].plan_mode_pending,
        Some(true),
        "Normal → Plan must set plan_mode_pending"
    );
    // YOLO state unchanged.
    assert!(
        !app.agents[&AgentId(0)].session.is_yolo(),
        "Normal → Plan must NOT flip YOLO state",
    );
    assert!(!app.default_yolo, "app.default_yolo must remain false");
    // Single effect: SetSessionMode (no PersistPermissionMode).
    assert_eq!(effects.len(), 1, "Normal → Plan must emit one effect");
    assert!(
        matches!(effects[0], Effect::SetSessionMode { .. }),
        "Normal → Plan effect must be SetSessionMode, got {:?}",
        effects[0],
    );
}

/// `active_agent_plan_nudge_state` reports the plan-nudge visibility and the optimistic plan state.
/// Those are the two inputs to the shift+tab acceptance guard.
#[test]
fn active_agent_plan_nudge_state_tracks_nudge_and_plan() {
    let mut app = test_app_with_agent();
    // No tip, not in plan.
    assert_eq!(active_agent_plan_nudge_state(&app), (false, false));
    // Plan nudge on the active agent, still not in plan.
    let _ = app.agents.get_mut(&AgentId(0)).unwrap().ephemeral_tip.show(
        crate::tips::plan_nudge::plan_nudge_tip(),
        &mut std::collections::HashMap::new(),
    );
    assert_eq!(active_agent_plan_nudge_state(&app), (true, false));
    // Entering plan mode flips the second element (the accept condition: nudge showing && !before && after)
    app.agents.get_mut(&AgentId(0)).unwrap().plan_mode_pending = Some(true);
    assert_eq!(active_agent_plan_nudge_state(&app), (true, true));
}

/// Shift+Tab into plan mode while the nudge shows enters plan mode AND retires the nudge (the accept's clear-on-accept).
/// The co-located clear is the only side effect this test can observe; the `log_event` itself has no in-process capture sink.
#[test]
fn cycle_into_plan_with_nudge_showing_accepts_and_retires_nudge() {
    let mut app = test_app_with_agent();
    let _ = app.agents.get_mut(&AgentId(0)).unwrap().ephemeral_tip.show(
        crate::tips::plan_nudge::plan_nudge_tip(),
        &mut std::collections::HashMap::new(),
    );

    let _ = dispatch(Action::CycleMode, &mut app);

    assert_eq!(
        app.agents[&AgentId(0)].plan_mode_pending,
        Some(true),
        "shift+tab still enters plan mode when the nudge is showing"
    );
    assert_eq!(
        app.agents[&AgentId(0)].ephemeral_tip.current_key(),
        None,
        "accepting the nudge via shift+tab must retire it (one impression → one accept)"
    );
}

/// A Normal-to-Plan cycle with a NON-nudge tip on screen still enters plan mode and leaves that tip intact.
/// The accept's clear is keyed to PLAN_NUDGE_KEY, not "any tip".
/// With no telemetry sink this pins plan-entry and keyed-clear correctness, not the emit-gating itself.
#[test]
fn cycle_into_plan_without_nudge_leaves_other_tip_intact() {
    let mut app = test_app_with_agent();
    let _ = app.agents.get_mut(&AgentId(0)).unwrap().ephemeral_tip.show(
        crate::tips::clipboard_focus::clipboard_image_tip(),
        &mut std::collections::HashMap::new(),
    );

    let _ = dispatch(Action::CycleMode, &mut app);

    assert_eq!(
        app.agents[&AgentId(0)].plan_mode_pending,
        Some(true),
        "shift+tab still enters plan mode"
    );
    assert_eq!(
        app.agents[&AgentId(0)].ephemeral_tip.current_key(),
        Some(crate::tips::clipboard_focus::CLIPBOARD_IMAGE_TIP_KEY),
        "a shift+tab with no plan nudge up must not retire another tip",
    );
}

/// Auto to Always-Approve: cycle_mode delegates the YOLO ON transition through `set_yolo_mode_inner`.
/// State mutations happen (yolo_mode flips, current_ui.permission_mode updates, default_yolo flips).
/// Effects include PersistPermissionMode.
#[test]
fn dispatch_cycle_mode_plan_to_always_approve_delegates_through_inner() {
    let mut app = test_app_with_agent();
    // Start in Auto (Plan to Auto is a prior step; see cycle_mode_plan_to_auto)
    // The cycle reads the per-session `is_auto()` flag, not the global mirror.
    app.current_ui.permission_mode = Some("auto".into());
    app.agents.get_mut(&AgentId(0)).unwrap().session.auto_mode = true;

    let effects = dispatch_confirmed(Action::CycleMode, &mut app);

    // YOLO ON via delegation through set_yolo_mode_inner.
    assert!(
        app.agents[&AgentId(0)].session.is_yolo(),
        "Auto → Always-Approve must flip yolo_mode through the inner",
    );
    assert!(app.default_yolo, "default_yolo must flip in lock-step");
    assert_eq!(
        app.current_ui.permission_mode.as_deref(),
        Some("always-approve"),
        "current_ui.permission_mode must be updated by the inner",
    );

    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::PersistPermissionMode {
                persist: crate::app::actions::PermissionModePersist::Cycle(_),
                canonical: "always-approve",
                ..
            }
        )),
        "expected PersistPermissionMode(always-approve, Cycle), got {effects:?}"
    );
}

/// **Security-critical:** Auto to Always-Approve via cycle_mode must drain queued permissions with AllowOnce, the same drain the typed setter does.
/// This is the strongest regression guard against a future refactor that breaks the `set_yolo_mode_inner` delegation.
#[test]
fn dispatch_cycle_mode_plan_to_always_approve_drains_queue_via_inner() {
    use crate::views::permission_view::{PermissionFocus, PermissionViewState};
    use std::sync::Arc;

    let mut app = test_app_with_agent();
    // Start in Auto so one CycleMode enables always-approve and drains. The cycle reads the per-session `is_auto()` flag, not the global mirror.
    app.current_ui.permission_mode = Some("auto".into());
    app.agents.get_mut(&AgentId(0)).unwrap().session.auto_mode = true;

    // Inject a queued permission with AllowOnce.
    let (response_tx, mut response_rx) = tokio::sync::oneshot::channel();
    let request = acp::RequestPermissionRequest::new(
        acp::SessionId::new(Arc::from("test-sess")),
        acp::ToolCallUpdate::new(
            acp::ToolCallId::new(Arc::from("tc-cycle-1")),
            acp::ToolCallUpdateFields::default(),
        ),
        vec![acp::PermissionOption::new(
            acp::PermissionOptionId::new(Arc::from("opt-allow-once")),
            "Allow once",
            acp::PermissionOptionKind::AllowOnce,
        )],
    );
    let options = request.options.clone();
    app.agents
        .get_mut(&AgentId(0))
        .unwrap()
        .permission_queue
        .push_back(PermissionViewState {
            request: fuigo_acp_lib::AcpArgs {
                request,
                response_tx,
            },
            id: 1,
            focus: PermissionFocus::Options,
            options,
            active_idx: 0,
            bash_highlights: None,
            bash_selection_count: 0,
            bash_deny_selection_count: 0,
            bash_command_raw: None,
            mcp_scope: None,
            title: "cycle-test".to_string(),
            description: vec![],
            args_expanded: false,
            desc_scroll: 0,
            subagent_label: None,
            auto_review: None,
            painted_rows: vec![],
            pattern: String::new(),
            options_scroll_offset: 0,
        });

    let _ = dispatch_confirmed(Action::CycleMode, &mut app);

    assert!(
        app.agents[&AgentId(0)].permission_queue.is_empty(),
        "cycle_mode Auto → Always-Approve must drain the queue via set_yolo_mode_inner",
    );
    // AllowOnce was sent (NOT Cancelled).
    match response_rx.try_recv() {
        Ok(Ok(acp::RequestPermissionResponse {
            outcome:
                acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome {
                    option_id,
                    ..
                }),
            ..
        })) => {
            assert_eq!(
                option_id,
                acp::PermissionOptionId::new(Arc::from("opt-allow-once")),
                "cycle_mode drain must select AllowOnce (NOT Cancelled) — \
                     security regression: queued permissions silently rejected when \
                     user cycles through Always-Approve",
            );
        }
        other => {
            panic!("expected AllowOnce Selected response from cycle_mode drain, got {other:?}",)
        }
    }
}

/// Always-Approve with the plan nudge showing: Shift+Tab jumps to Plan (not Normal), clears yolo, retires the nudge, and persists ask.
#[test]
fn cycle_always_approve_with_nudge_jumps_to_plan() {
    let mut app = test_app_with_agent();
    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);
    assert!(app.agents[&AgentId(0)].session.is_yolo());
    let _ = app.agents.get_mut(&AgentId(0)).unwrap().ephemeral_tip.show(
        crate::tips::plan_nudge::plan_nudge_tip(),
        &mut std::collections::HashMap::new(),
    );

    let effects = dispatch_confirmed(Action::CycleMode, &mut app);

    assert_eq!(
        app.agents[&AgentId(0)].plan_mode_pending,
        Some(true),
        "nudge + Always-Approve must jump to Plan"
    );
    assert!(
        !app.agents[&AgentId(0)].session.is_yolo(),
        "jump to Plan must clear yolo"
    );
    assert_eq!(
        app.current_ui.permission_mode.as_deref(),
        Some("ask"),
        "canonical permission mode must leave always-approve"
    );
    assert_eq!(
        app.agents[&AgentId(0)].ephemeral_tip.current_key(),
        None,
        "accepting the nudge must retire it"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::SetSessionMode { mode_id, .. } if &*mode_id.0 == "plan"
        )),
        "expected SetSessionMode(plan), got {effects:?}"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::PersistPermissionMode {
                canonical: "ask",
                ..
            }
        )),
        "expected PersistPermissionMode(ask), got {effects:?}"
    );
}

/// Auto with the plan nudge showing: Shift+Tab jumps to Plan (not Always-Approve), clears auto, retires the nudge, and persists ask.
#[test]
fn cycle_auto_with_nudge_jumps_to_plan() {
    let mut app = test_app_with_agent();
    app.current_ui.permission_mode = Some("auto".into());
    app.agents.get_mut(&AgentId(0)).unwrap().session.auto_mode = true;
    let _ = app.agents.get_mut(&AgentId(0)).unwrap().ephemeral_tip.show(
        crate::tips::plan_nudge::plan_nudge_tip(),
        &mut std::collections::HashMap::new(),
    );

    let effects = dispatch(Action::CycleMode, &mut app);

    assert_eq!(
        app.agents[&AgentId(0)].plan_mode_pending,
        Some(true),
        "nudge + Auto must jump to Plan"
    );
    assert!(
        !app.agents[&AgentId(0)].session.is_auto(),
        "jump to Plan must clear auto"
    );
    assert!(
        !app.agents[&AgentId(0)].session.is_yolo(),
        "jump to Plan must not enable yolo"
    );
    assert_eq!(
        app.current_ui.permission_mode.as_deref(),
        Some("ask"),
        "canonical permission mode must leave auto"
    );
    assert_eq!(
        app.agents[&AgentId(0)].ephemeral_tip.current_key(),
        None,
        "accepting the nudge must retire it"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::SetSessionMode { mode_id, .. } if &*mode_id.0 == "plan"
        )),
        "expected SetSessionMode(plan), got {effects:?}"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::PersistPermissionMode {
                canonical: "ask",
                ..
            }
        )),
        "expected PersistPermissionMode(ask), got {effects:?}"
    );
}

/// The shared/peek cycle body with Always-Approve and the nudge must NOT jump to Plan.
/// It takes the ring (to Normal), leaves the nudge intact, and emits no SetSessionMode.
/// Pins that collapse-and-accept live only in `dispatch_cycle_mode`.
#[test]
fn dispatch_cycle_mode_and_sync_always_approve_with_nudge_takes_ring_to_normal() {
    let mut app = test_app_with_agent();
    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);
    assert!(app.agents[&AgentId(0)].session.is_yolo());
    let _ = app.agents.get_mut(&AgentId(0)).unwrap().ephemeral_tip.show(
        crate::tips::plan_nudge::plan_nudge_tip(),
        &mut std::collections::HashMap::new(),
    );

    let effects = dispatch_cycle_mode_and_sync(&mut app);

    assert_ne!(
        app.agents[&AgentId(0)].plan_mode_pending,
        Some(true),
        "shared body must not enter Plan when nudge is showing"
    );
    assert!(
        !app.agents[&AgentId(0)].session.is_yolo(),
        "Always-Approve → Normal must still clear yolo"
    );
    assert_eq!(
        app.current_ui.permission_mode.as_deref(),
        Some("ask"),
        "ring lands on Normal/ask"
    );
    assert_eq!(
        app.agents[&AgentId(0)].ephemeral_tip.current_key(),
        Some(crate::tips::plan_nudge::PLAN_NUDGE_KEY),
        "shared/peek body must not retire the nudge"
    );
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::SetSessionMode { .. })),
        "Always-Approve → Normal must not SetSessionMode, got {effects:?}"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::PersistPermissionMode {
                canonical: "ask",
                ..
            }
        )),
        "expected PersistPermissionMode(ask), got {effects:?}"
    );
}

/// Always-Approve to Normal: cycle_mode delegates the YOLO OFF transition through `set_yolo_mode_inner`.
/// No queue drain (the inner's `if new` guard skips the drain on the OFF transition).
#[test]
fn dispatch_cycle_mode_always_approve_to_normal_delegates_off() {
    let mut app = test_app_with_agent();
    // Enter Always-Approve state via the typed setter (sets up the lock-step properly)
    let _ = dispatch_confirmed(Action::SetYoloMode(true), &mut app);
    assert!(app.agents[&AgentId(0)].session.is_yolo());

    // Clear the toast so we're not confused about which dispatch set it
    app.agents.get_mut(&AgentId(0)).unwrap().toast = None;

    let effects = dispatch_confirmed(Action::CycleMode, &mut app);

    // YOLO OFF via delegation.
    assert!(
        !app.agents[&AgentId(0)].session.is_yolo(),
        "Always-Approve → Normal must flip yolo_mode off through the inner",
    );
    assert!(!app.default_yolo, "default_yolo must flip in lock-step");
    assert_eq!(
        app.current_ui.permission_mode.as_deref(),
        Some("ask"),
        "current_ui.permission_mode must update to 'ask'",
    );

    // Single effect: PersistPermissionMode{Cycle}: best-effort save, rolled back to Always-Approve if the leader refuses it.
    assert_eq!(effects.len(), 1);
    match &effects[0] {
        Effect::PersistPermissionMode {
            persist, canonical, ..
        } => {
            assert_eq!(
                *persist,
                crate::app::actions::PermissionModePersist::Cycle("always-approve"),
            );
            assert_eq!(*canonical, "ask");
        }
        other => panic!("expected PersistPermissionMode, got {other:?}"),
    }
}

/// `Action::SetTheme("auto")` enables `AUTO_MODE`, persists `"auto"` (the canonical), and applies the resolved theme.
/// This covers the "auto enablement" branch specifically.
#[test]
fn set_theme_auto_enables_auto_mode_and_persists_auto() {
    use crate::settings::SettingValue;
    with_theme_test_env(|| {
        // Mock the system appearance so resolve_auto deterministically picks a known concrete theme
        crate::theme::system_appearance::set_mock(Some(
            crate::theme::system_appearance::SystemAppearance::Dark,
        ));

        let mut app = test_app_with_agent();
        assert!(!crate::theme::cache::is_auto_mode());
        let effects = dispatch(Action::SetTheme("auto".into()), &mut app);
        assert_eq!(effects.len(), 1);
        match &effects[0] {
            Effect::PersistSetting { key, value, .. } => {
                assert_eq!(*key, "theme");
                assert_eq!(
                    *value,
                    SettingValue::Enum("auto"),
                    "auto commit persists `auto` (NOT the resolved concrete theme)",
                );
            }
            other => panic!("expected PersistSetting, got {other:?}"),
        }
        assert_eq!(app.current_ui.theme.as_deref(), Some("auto"));
        assert!(
            crate::theme::cache::is_auto_mode(),
            "auto commit must enable AUTO_MODE",
        );
    });
}

// ────────────────────────────────────────────────────────────────────
// set_plan_mode dispatch-level coverage.
//
// Mirrors the `coding_data_sharing` and `yolo` test patterns
// These exercise the dispatch path directly (not the modal Enter path or the slash-command parser path)
// They therefore cover the same code every entry point ultimately funnels through
// ────────────────────────────────────────────────────────────────────

/// Idempotent ON: dispatcher sees `prev == new`, toasts but emits NO Effect (saves a wasted ACP round-trip).
/// State stays unchanged. Mirrors `set_coding_data_sharing_idempotent_opt_in`.
#[test]
fn set_plan_mode_idempotent_on() {
    let mut app = test_app_with_agent();
    // Seed: already in plan mode (effective state).
    app.agents.get_mut(&AgentId(0)).unwrap().plan_mode_pending = Some(true);

    let effects = dispatch(
        Action::SetPlanMode(crate::app::actions::PlanModeKind::On),
        &mut app,
    );
    assert!(
        effects.is_empty(),
        "idempotent ON re-dispatch must NOT emit Effect (wasted ACP round-trip)"
    );
    // State unchanged: neither pending nor active flips
    let agent = app.agents.get(&AgentId(0)).unwrap();
    assert_eq!(
        agent.plan_mode_pending,
        Some(true),
        "idempotent path must NOT mutate plan_mode_pending"
    );
    assert!(
        !agent.plan_mode_active,
        "idempotent path must NOT touch plan_mode_active"
    );

    let toast = read_toast(&app);
    assert!(
        toast.contains("Plan mode"),
        "idempotent ON must still toast (slash command users typing `/plan` while \
             already in plan mode need confirmation): {toast}",
    );
    assert!(
        toast.contains("on"),
        "idempotent ON toast must surface the value: {toast}",
    );
    assert!(
        toast.contains('\u{2713}'),
        "plan_mode toast uses ✓ (non-destructive in both directions): {toast}",
    );
}

/// Idempotent OFF: dispatcher sees `prev == new`, toasts but emits NO Effect.
/// Mirrors `set_coding_data_sharing_idempotent_opt_out`.
#[test]
fn set_plan_mode_idempotent_off() {
    let mut app = test_app_with_agent();
    // Seed: NOT in plan mode
    // The default state from test_app_with_agent already satisfies this (plan_mode_active = false, plan_mode_pending = None)
    // Assert it anyway for clarity
    {
        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert!(!agent.plan_mode_active);
        assert!(agent.plan_mode_pending.is_none());
    }

    let effects = dispatch(
        Action::SetPlanMode(crate::app::actions::PlanModeKind::Off),
        &mut app,
    );
    assert!(
        effects.is_empty(),
        "idempotent OFF re-dispatch must NOT emit Effect"
    );
    // State unchanged.
    let agent = app.agents.get(&AgentId(0)).unwrap();
    assert!(agent.plan_mode_pending.is_none());
    assert!(!agent.plan_mode_active);

    let toast = read_toast(&app);
    assert!(toast.contains("Plan mode"));
    assert!(toast.contains("off"));
    assert!(toast.contains('\u{2713}'));
}

/// Toast format contract: both directions produce `"✓ Plan mode: <on|off>"`. Mirrors `set_compact_mode_toast_format`.
/// A regression to capital "On"/"Off" or a missing ✓ glyph would fail this test.
#[test]
fn plan_mode_toast_format() {
    let mut app = test_app_with_agent();
    let _ = dispatch(
        Action::SetPlanMode(crate::app::actions::PlanModeKind::On),
        &mut app,
    );
    let toast = read_toast(&app);
    assert!(toast.contains("Plan mode"));
    assert!(
        toast.contains(": on"),
        "ON toast must use lowercase 'on' (consistency with multiline/compact toasts): {toast}",
    );
    assert!(
        !toast.contains(": On"),
        "ON toast must NOT use capital 'On' (PR 10 R1 G-3 #1 fix): {toast}",
    );
    assert!(toast.contains('\u{2713}'));

    // Bring the agent into plan mode for the OFF toast assertion.
    // The previous SetPlanMode(On) set pending = Some(true)
    // We need the OFF dispatch to go through the real mutation path, so we let the optimistic state stand
    let _ = dispatch(
        Action::SetPlanMode(crate::app::actions::PlanModeKind::Off),
        &mut app,
    );
    let toast = read_toast(&app);
    assert!(toast.contains("Plan mode"));
    assert!(
        toast.contains(": off"),
        "OFF toast must use lowercase 'off': {toast}",
    );
    assert!(
        !toast.contains(": Off"),
        "OFF toast must NOT use capital 'Off': {toast}",
    );
}

/// Pending-wins precedence test.
/// The dispatcher reads the EFFECTIVE state as `pending.unwrap_or(active)`.
/// Verify that an idempotent guard keyed off `pending` correctly short-circuits even when `active` disagrees.
/// This locks the "prefer optimistic pending" contract against a future refactor that accidentally swaps the precedence.
#[test]
fn set_plan_mode_idempotency_uses_pending_over_active() {
    let mut app = test_app_with_agent();
    // Seed a divergent state: active=false (the shell hasn't confirmed yet), pending=Some(true) (the user just toggled)
    {
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.plan_mode_active = false;
        agent.plan_mode_pending = Some(true);
    }

    // EFFECTIVE state is true (pending wins)
    // Dispatching ON again must hit the idempotent fast path even though `active` is still false
    let effects = dispatch(
        Action::SetPlanMode(crate::app::actions::PlanModeKind::On),
        &mut app,
    );
    assert!(
        effects.is_empty(),
        "idempotent guard must read pending (Some(true)) over active (false) — \
             EFFECTIVE state is the contract"
    );

    // Conversely, dispatching OFF in this state is NOT idempotent: EFFECTIVE state is true, target is false, so a real transition fires
    let effects = dispatch(
        Action::SetPlanMode(crate::app::actions::PlanModeKind::Off),
        &mut app,
    );
    assert_eq!(
        effects.len(),
        1,
        "OFF from EFFECTIVE-ON must emit Effect::SetSessionMode (not idempotent)"
    );
    assert!(
        matches!(&effects[0], Effect::SetSessionMode { mode_id, .. } if &*mode_id.0 == "default"),
        "OFF transition must emit SetSessionMode(default): {effects:?}"
    );
    let agent = app.agents.get(&AgentId(0)).unwrap();
    assert_eq!(
        agent.plan_mode_pending,
        Some(false),
        "OFF transition must set optimistic pending to Some(false)"
    );
}

/// A fake agent that answers only `fuigo/session/owner_check`, with `answer`; counts `fuigo/yolo_mode_changed`.
fn spawn_owner_check_agent(
    answer: fn() -> Result<(), acp::Error>,
) -> (
    fuigo_acp_lib::AcpAgentTx,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let notified = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = notified.clone();
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                fuigo_acp_lib::AcpAgentMessage::ExtMethod(args)
                    if args.request.method.as_ref() == "fuigo/session/owner_check" =>
                {
                    let reply = answer().map(|()| {
                        let raw =
                            serde_json::value::RawValue::from_string("{}".into()).expect("raw {}");
                        acp::ExtResponse::new(std::sync::Arc::from(raw))
                    });
                    let _ = args.response_tx.send(reply);
                }
                fuigo_acp_lib::AcpAgentMessage::ExtNotification(args) => {
                    if args.request.method.as_ref() == "fuigo/yolo_mode_changed" {
                        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    let _ = args.response_tx.send(Ok(()));
                }
                _ => {}
            }
        }
    });
    (tx, notified)
}

/// The active agent in Auto, with a session; FUIGO_HOME in a temp dir (the caller reruns in its own process).
fn auto_mode_app_in_temp_home() -> (AppView, tempfile::TempDir) {
    let home = tempfile::tempdir().expect("tempdir");
    crate::test_util::require_own_process_for("FUIGO_HOME");
    unsafe {
        std::env::set_var("FUIGO_HOME", home.path());
    }
    let mut app = test_app_with_agent();
    app.auto_mode_gate = true;
    app.yolo_policy_block = None;
    app.current_ui.permission_mode = Some("auto".into());
    app.default_yolo = false;
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.session.yolo_mode = false;
    agent.session.auto_mode = true;
    (app, home)
}

/// Shift+Tab (Auto to Always-Approve) and run its save against `tx`, as the effect runner does; returns the result.
async fn shift_tab_and_save(app: &mut AppView, tx: fuigo_acp_lib::AcpAgentTx) -> TaskResult {
    let effects = dispatch(Action::CycleMode, app);
    let (canonical, session_id, persist, before) = effects
        .iter()
        .find_map(|e| match e {
            Effect::PersistPermissionMode {
                canonical,
                session_id,
                persist,
                before,
            } => Some((*canonical, session_id.clone(), *persist, *before)),
            _ => None,
        })
        .expect("Shift+Tab saves the mode");
    assert_eq!(canonical, "always-approve");
    assert!(
        !app.agents[&AgentId(0)].session.is_yolo(),
        "R-140: Always-Approve waits for the result"
    );
    crate::app::effects::persist_permission_mode_tracked(canonical, session_id, persist, before, tx)
        .await
}

/// 1.0.30 (Windows check, shared leader): a Shift+Tab the leader refuses (this window does not own the session) rolls the
/// window back: the indicator shows the previous mode again and a later `/new` tab starts in it, not in the refused one.
#[tokio::test]
async fn refused_shift_tab_rolls_the_window_back_and_new_tabs_start_in_the_previous_mode() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let (mut app, _home) = auto_mode_app_in_temp_home();
    let (tx, notified) = spawn_owner_check_agent(|| {
        Err(fuigo_shell::acp_error::invalid_request(
            "this session is driven by another client; only the driving client can change it",
        ))
    });
    let result = shift_tab_and_save(&mut app, tx).await;
    dispatch(Action::TaskComplete(result), &mut app);
    let agent = &app.agents[&AgentId(0)];
    assert!(
        !agent.session.is_yolo(),
        "the refused Always-Approve is rolled back"
    );
    assert!(agent.session.is_auto(), "the indicator is back on Auto");
    assert_eq!(app.current_ui.permission_mode.as_deref(), Some("auto"));
    assert!(
        !app.default_yolo,
        "new tabs do not start in the refused Always-Approve"
    );
    assert_eq!(notified.load(std::sync::atomic::Ordering::SeqCst), 0);
    dispatch(Action::NewSession, &mut app);
    let ActiveView::Agent(new_tab) = app.active_view else {
        panic!("a new tab")
    };
    assert_ne!(new_tab, AgentId(0));
    assert!(
        !app.agents[&new_tab].session.is_yolo(),
        "/new starts in the previous mode"
    );
    assert_eq!(
        app.current_ui.permission_mode.as_deref(),
        Some("auto"),
        "/new starts in the previous mode"
    );
}

/// The owner's Shift+Tab is unchanged: kept, saved and announced.
#[tokio::test]
async fn owner_shift_tab_is_kept_and_saved() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let (mut app, home) = auto_mode_app_in_temp_home();
    let (tx, notified) = spawn_owner_check_agent(|| Ok(()));
    let result = shift_tab_and_save(&mut app, tx).await;
    dispatch(Action::TaskComplete(result), &mut app);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(app.agents[&AgentId(0)].session.is_yolo());
    assert!(app.default_yolo);
    assert_eq!(notified.load(std::sync::atomic::Ordering::SeqCst), 1);
    let saved = std::fs::read_to_string(home.path().join("config.toml")).unwrap_or_default();
    assert!(saved.contains("always-approve"), "{saved}");
}

/// A shared leader older than `fuigo/session/owner_check` (kept running after an upgrade) cannot say who owns the session:
/// the mode is neither saved nor sent, so it goes back, and one toast (once per window) says why and what to do.
#[tokio::test]
async fn an_out_of_date_leader_does_not_save_the_mode_and_says_so_once() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let (mut app, home) = auto_mode_app_in_temp_home();
    let old_leader = || {
        Err(fuigo_shell::acp_error::unknown_ext_method(
            "fuigo/session/owner_check",
        ))
    };
    let (tx, notified) = spawn_owner_check_agent(old_leader);
    let result = shift_tab_and_save(&mut app, tx).await;
    app.agents.get_mut(&AgentId(0)).unwrap().toast = None;
    dispatch(Action::TaskComplete(result), &mut app);
    let saved = std::fs::read_to_string(home.path().join("config.toml")).unwrap_or_default();
    assert!(!saved.contains("always-approve"), "not saved: {saved}");
    assert_eq!(notified.load(std::sync::atomic::Ordering::SeqCst), 0);
    let toast = read_toast(&app);
    assert!(
        toast.contains("out of date") && toast.contains("fuigo leader kill"),
        "{toast}"
    );
    // Second time: no toast.
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.session.yolo_mode = false;
    agent.session.auto_mode = true;
    app.current_ui.permission_mode = Some("auto".into());
    let (tx, _) = spawn_owner_check_agent(old_leader);
    let result = shift_tab_and_save(&mut app, tx).await;
    app.agents.get_mut(&AgentId(0)).unwrap().toast = None;
    dispatch(Action::TaskComplete(result), &mut app);
    assert!(
        app.agents[&AgentId(0)].toast.is_none(),
        "the out-of-date notice is shown once"
    );
}

/// A refused `session/set_mode` (Shift+Tab into Plan from a window that does not own the session) puts the plan indicator
/// back on the confirmed state instead of leaving it on the optimistic Plan.
#[test]
fn refused_set_mode_drops_the_optimistic_plan_state() {
    let mut app = test_app_with_agent();
    let effects = dispatch(Action::CycleMode, &mut app);
    let session_id = effects
        .iter()
        .find_map(|e| match e {
            Effect::SetSessionMode { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("Normal to Plan sends session/set_mode");
    assert_eq!(app.agents[&AgentId(0)].plan_mode_pending, Some(true));
    dispatch(
        Action::TaskComplete(TaskResult::SessionModeChangeFailed {
            session_id,
            error:
                "this session is driven by another client; only the driving client can change it"
                    .into(),
        }),
        &mut app,
    );
    let agent = &app.agents[&AgentId(0)];
    assert_eq!(agent.plan_mode_pending, None);
    assert!(
        !agent.plan_mode_active,
        "back on the confirmed (not plan) state"
    );
}

/// The tab a resume of `sid` opens, with the shell reporting it applied `mode`.
fn resume_reporting(
    app: &mut AppView,
    sid: &str,
    mode: crate::app::actions::PermissionModeKind,
) -> AgentId {
    dispatch(Action::LoadSession(sid.into(), None, false), app);
    let ActiveView::Agent(tab) = app.active_view else {
        panic!("the resume opens a tab")
    };
    dispatch(
        Action::TaskComplete(TaskResult::SessionLoaded {
            attempt: 0,
            agent_id: tab,
            session_id: acp::SessionId::new(sid),
            models: None,
            code_restored: false,
            restore_summary: None,
            restore_degree: None,
            running_prompt_id: None,
            scheduler_background_loops: None,
            restored_permission_mode: Some(mode),
            plan_review_restoring: false,
        }),
        app,
    );
    tab
}

/// FUIGO_HOME in a temp dir, or (`writable` false) a plain file, so saving `ui.permission_mode` fails.
fn mode_save_home(writable: bool) -> tempfile::TempDir {
    crate::test_util::require_own_process_for("FUIGO_HOME");
    let dir = tempfile::tempdir().expect("tempdir");
    let home = if writable {
        dir.path().to_path_buf()
    } else {
        let file = dir.path().join("home-is-a-file");
        std::fs::write(&file, b"").expect("file");
        file
    };
    unsafe {
        std::env::set_var("FUIGO_HOME", &home);
    }
    dir
}

fn refusing_owner() -> fuigo_acp_lib::AcpAgentTx {
    spawn_owner_check_agent(|| {
        Err(fuigo_shell::acp_error::invalid_request(
            "this session is driven by another client; only the driving client can change it",
        ))
    })
    .0
}

/// R-112 (1), Astra: a session resumed in always-approve under an Ask default; the user asks for Ask on that tab and the
/// change is refused (`owner_check` fails) or its save fails. The tab goes back to its own always-approve, and the window
/// default stays Ask, so `/new` is Ask.
#[tokio::test]
async fn refused_or_unsaved_change_on_a_restored_tab_keeps_the_window_default() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    for refused in [true, false] {
        let _home = mode_save_home(refused);
        let mut app = test_app();
        app.default_yolo = false;
        app.current_ui.permission_mode = Some("ask".into());
        let tab = resume_reporting(&mut app, "sess-restored-aa", K::AlwaysApprove);
        assert!(
            app.agents[&tab].session.is_yolo(),
            "resumed in always-approve"
        );
        let effects = dispatch(Action::SetPermissionMode(K::Ask), &mut app);
        assert!(!app.agents[&tab].session.is_yolo(), "Ask at once");
        let tx = if refused {
            refusing_owner()
        } else {
            spawn_owner_check_agent(|| Ok(())).0
        };
        let result = tracked_save(&effects, tx).await;
        dispatch(Action::TaskComplete(result), &mut app);
        // A refusal goes back to the tab's own always-approve; a failed save of a tightening keeps it.
        assert_eq!(
            app.agents[&tab].session.is_yolo(),
            refused,
            "refused={refused}: the tab's mode"
        );
        let next = crate::app::event_loop::session_flags_for_effects(&mut app, &[]);
        assert!(
            !next.yolo_mode && !next.auto_mode,
            "refused={refused}: /new is Ask, the window default"
        );
    }
}

/// A change on B settles on B even when a restored Auto tab is in view.
#[tokio::test]
async fn refused_or_unsaved_change_after_a_tab_switch_keeps_the_window_default() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    for refused in [true, false] {
        let _home = mode_save_home(refused);
        let mut app = test_app();
        app.auto_mode_gate = true;
        app.default_yolo = false;
        app.current_ui.permission_mode = Some("ask".into());
        let tab_b = resume_reporting(&mut app, "sess-b", K::Ask);
        let tab_a = resume_reporting(&mut app, "sess-restored-auto", K::Auto);
        assert!(
            app.agents[&tab_a].session.is_auto(),
            "tab A resumed in Auto"
        );
        switch_to_agent(&mut app, tab_b, SwitchCause::Picker);
        let effects = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
        assert!(
            !app.agents[&tab_b].session.is_yolo(),
            "R-140: always-approve waits for the result"
        );
        switch_to_agent(&mut app, tab_a, SwitchCause::Picker);
        let tx = if refused {
            refusing_owner()
        } else {
            spawn_owner_check_agent(|| Ok(())).0
        };
        let result = tracked_save(&effects, tx).await;
        dispatch(Action::TaskComplete(result), &mut app);
        let (b, a) = (&app.agents[&tab_b].session, &app.agents[&tab_a].session);
        assert_eq!((b.is_yolo(), b.is_auto()), (!refused, false));
        assert!(!app.confirmed_modes.tracking());
        assert!(
            a.is_auto() && !a.is_yolo(),
            "refused={refused}: tab A keeps its own Auto"
        );
        let next = crate::app::event_loop::session_flags_for_effects(&mut app, &[]);
        assert!(
            !next.yolo_mode && !next.auto_mode,
            "refused={refused}: /new is Ask, the window default"
        );
    }
}

/// The result the save task returns for a mode change the dispatch asked for, acknowledged or refused.
fn mode_change_result(effects: &[Effect], acknowledged: bool) -> TaskResult {
    use crate::app::actions::PermissionModePersist as P;
    let (canonical, persist, before) = effects
        .iter()
        .find_map(|e| match e {
            Effect::PersistPermissionMode {
                canonical,
                persist,
                before,
                ..
            } => Some((*canonical, *persist, *before)),
            _ => None,
        })
        .expect("the mode change is saved");
    let (P::WithRollback(rollback) | P::Cycle(rollback)) = persist else {
        panic!("a rollback-capable change")
    };
    let result = if acknowledged {
        crate::app::actions::PermissionModeResult::Saved { value: canonical }
    } else {
        crate::app::actions::PermissionModeResult::Refused {
            session_id: acp::SessionId::new("s"),
            rollback,
            before,
            error: "refused".into(),
        }
    };
    TaskResult::PermissionModeResolved {
        tab: before.tab,
        canonical,
        request: before.request,
        loosening: crate::app::actions::loosens(canonical, rollback, &before),
        tab_waits: crate::app::actions::approval_rank(canonical)
            > crate::app::actions::approval_rank(rollback),
        result,
    }
}

/// Two changes in flight on one tab (Ask to Always-Approve, then to Auto); each result arrives in turn, and the
/// tab and the window end at `expected`, the last CONFIRMED mode, never at the optimistic state the other change left.
fn overlapping_mode_changes(a_ok: bool, b_ok: bool, b_first: bool, expected: &str) {
    use crate::app::actions::PermissionModeKind as K;
    let mut app = test_app_with_agent();
    app.auto_mode_gate = true;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let id = AgentId(0);
    let a = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    let b = dispatch(Action::SetPermissionMode(K::Auto), &mut app);
    let (a, b) = (mode_change_result(&a, a_ok), mode_change_result(&b, b_ok));
    let first_ok = if b_first { b_ok } else { a_ok };
    for (n, result) in (if b_first { [b, a] } else { [a, b] })
        .into_iter()
        .enumerate()
    {
        dispatch(Action::TaskComplete(result), &mut app);
        if n == 0 && !first_ok {
            // A refusal rolls back at once, without waiting for the other answer.
            assert_eq!(
                app.current_ui.permission_mode.as_deref(),
                Some("ask"),
                "a_ok={a_ok} b_ok={b_ok} b_first={b_first}: after the refusal"
            );
        }
    }
    let case = format!("a_ok={a_ok} b_ok={b_ok} b_first={b_first}");
    let agent = &app.agents[&id];
    assert_eq!(
        agent.session.is_yolo(),
        expected == "always-approve",
        "{case}: tab yolo"
    );
    assert_eq!(
        agent.session.is_auto(),
        expected == "auto",
        "{case}: tab auto"
    );
    assert_eq!(
        app.current_ui.permission_mode.as_deref(),
        Some(expected),
        "{case}: window mode"
    );
    assert_eq!(
        app.default_yolo,
        expected == "always-approve",
        "{case}: window default"
    );
}

/// Both in-flight changes refused, in either order: the tab is back in the last confirmed mode, Ask.
#[test]
fn two_refused_overlapping_mode_changes_end_at_the_last_confirmed_mode() {
    overlapping_mode_changes(false, false, false, "ask");
    overlapping_mode_changes(false, false, true, "ask");
}

/// One refused, one confirmed, in both orders of the two changes and both orders of their results: the end state
/// is the confirmed mode.
#[test]
fn one_refused_and_one_confirmed_overlapping_mode_change_end_at_the_confirmed_mode() {
    overlapping_mode_changes(false, true, false, "auto");
    overlapping_mode_changes(false, true, true, "auto");
    overlapping_mode_changes(true, false, false, "always-approve");
    overlapping_mode_changes(true, false, true, "always-approve");
}

/// Run the save `effects` asked for against `tx` through the tracked save task, as the effect runner does.
async fn tracked_save(effects: &[Effect], tx: fuigo_acp_lib::AcpAgentTx) -> TaskResult {
    let (canonical, session_id, persist, before) = effects
        .iter()
        .find_map(|e| match e {
            Effect::PersistPermissionMode {
                canonical,
                session_id,
                persist,
                before,
            } => Some((*canonical, session_id.clone(), *persist, *before)),
            _ => None,
        })
        .expect("the mode change is saved");
    crate::app::effects::persist_permission_mode_tracked(canonical, session_id, persist, before, tx)
        .await
}

/// The check succeeds, then the write is refused or applied with a lost reply.
fn changing_owner(
    reconnect_key: Option<&'static str>,
) -> (
    fuigo_acp_lib::AcpAgentTx,
    impl Future<Output = serde_json::Value>,
) {
    use fuigo_acp_lib::AcpAgentMessage;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let leader = async move {
        let mut applied = serde_json::Value::Null;
        let mut rollback_lost = false;
        while let Some(msg) = rx.recv().await {
            match msg {
                AcpAgentMessage::ExtMethod(args) => {
                    let reply = if args.request.method.as_ref() == "fuigo/session/owner_check" {
                        let data = serde_json::value::to_raw_value(&serde_json::json!({
                            "permissionModeAck": true
                        }))
                        .unwrap();
                        Ok(acp::ExtResponse::new(data.into()))
                    } else if reconnect_key.is_none() {
                        Err(fuigo_shell::acp_error::invalid_request(
                            "this session is driven by another client",
                        ))
                    } else {
                        let params: serde_json::Value =
                            serde_json::from_str(args.request.params.get()).unwrap();
                        let loss = if applied.is_null() {
                            applied = params["permission_mode"].clone();
                            crate::acp::leader_bridge::LOST_REQUEST_ERROR_MESSAGE
                        } else {
                            assert_eq!(params["permission_mode"], "ask");
                            rollback_lost = true;
                            crate::acp::leader_bridge::STALE_REQUEST_ERROR_MESSAGE
                        };
                        Err(acp::Error::internal_error().data(loss))
                    };
                    let _ = args.response_tx.send(reply);
                }
                AcpAgentMessage::LoadSession(args) => {
                    assert!(rollback_lost);
                    assert_eq!(applied, "always-approve", "the first request took effect");
                    let meta = args.request.meta.unwrap();
                    if meta.get(reconnect_key.unwrap()) == Some(&serde_json::Value::Bool(true))
                        && meta["yoloMode"] == false
                        && meta["autoMode"] == false
                    {
                        applied = serde_json::json!("ask");
                    }
                    let _ = args.response_tx.send(Ok(acp::LoadSessionResponse::new()));
                }
                AcpAgentMessage::ExtNotification(args) => {
                    let _ = args.response_tx.send(Ok(()));
                }
                _ => {}
            }
        }
        applied
    };
    (tx, leader)
}

#[tokio::test]
async fn a_handoff_after_the_owner_check_does_not_confirm_or_save_ask() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    let path = home.path().join("config.toml");
    let seed = "[ui]\npermission_mode = \"always-approve\"\n";
    std::fs::write(&path, seed).unwrap();
    let mut app = test_app();
    app.default_yolo = true;
    app.yolo_policy_block = None;
    app.current_ui.permission_mode = Some("always-approve".into());
    let tab = resume_reporting(&mut app, "shared", K::AlwaysApprove);
    let effects = dispatch(Action::SetPermissionMode(K::Ask), &mut app);
    let (tx, leader) = changing_owner(None);
    let (result, _) = tokio::join!(tracked_save(&effects, tx), leader);
    dispatch(Action::TaskComplete(result), &mut app);
    assert!(
        app.agents[&tab].session.is_yolo(),
        "keep the last confirmed mode"
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), seed);
}

#[tokio::test]
async fn a_lost_mode_reply_restores_ask_in_the_session_and_tab() {
    lost_mode_reply(fuigo_shell::leader::protocol::RECONNECT_PERMISSION_MODE_KEY).await;
}

#[tokio::test]
async fn a_lost_mode_reply_restores_ask_on_an_older_leader() {
    lost_mode_reply("fuigo/permissionModeFromCli").await;
}

async fn lost_mode_reply(reconnect_key: &'static str) {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(true);
    let mut app = test_app();
    app.yolo_policy_block = None;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab = resume_reporting(&mut app, "shared", K::Ask);
    let effects = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    let (tx, leader) = changing_owner(Some(reconnect_key));
    let reconnect = async {
        let result = tracked_save(&effects, tx.clone()).await;
        dispatch(Action::TaskComplete(result), &mut app);
        let plan =
            crate::app::event_loop::plan_reconnect_load(&app.agents[&tab], &app.cwd).unwrap();
        app.reconnect_pending = true;
        let agent = app.agents.get_mut(&tab).unwrap();
        agent.session.enqueue_prompt("continue".into());
        agent.begin_session_reload(1);
        assert!(dispatch(Action::DrainQueue, &mut app).is_empty());
        let load = acp::LoadSessionRequest::new(plan.session_id, plan.cwd)
            .meta(plan.meta.as_object().cloned());
        let response = fuigo_acp_lib::acp_send(load, &tx).await.unwrap();
        drop(tx);
        crate::app::event_loop::finish_test_reconnect(
            &mut app,
            tab,
            crate::app::effects::reported_permission_mode(response.meta.as_ref()),
        )
    };
    let (drained, mode) = tokio::join!(reconnect, leader);
    assert_eq!(mode, "ask");
    assert_eq!(tab_mode(&app), "ask");
    assert!(
        drained
            .iter()
            .any(|e| matches!(e, Effect::SendPrompt { text, .. } if text.text == "continue"))
    );
}

#[test]
fn a_late_mode_save_cannot_approve_a_replayed_tool() {
    use crate::app::actions::PermissionModeKind as K;
    let mut app = app_in_mode(K::Ask);
    let effects = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    let tab = AgentId(0);
    app.agents.get_mut(&tab).unwrap().begin_session_reload(1);
    let mut answer = queue_one_permission(&mut app, tab);
    dispatch(
        Action::TaskComplete(mode_change_result(&effects, true)),
        &mut app,
    );
    assert_eq!(tab_mode(&app), "ask");
    assert!(matches!(
        answer.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
}

fn owner_allows() -> fuigo_acp_lib::AcpAgentTx {
    spawn_owner_check_agent(|| Ok(())).0
}

fn old_leader() -> (
    fuigo_acp_lib::AcpAgentTx,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    spawn_owner_check_agent(|| {
        Err(fuigo_shell::acp_error::unknown_ext_method(
            "fuigo/session/owner_check",
        ))
    })
}

/// `/new`'s (yolo, auto) seed.
fn new_tab_flags(app: &mut AppView) -> (bool, bool) {
    let next = crate::app::event_loop::session_flags_for_effects(app, &[]);
    (next.yolo_mode, next.auto_mode)
}

/// Confirmed Auto on (not restored) tab A and confirmed Ask on tab B; a change on B is
/// in flight while the user switches to A, then refused (or its save fails). `/new` is Ask, the confirmed window default:
/// the rollback never re-derives it from the tab in view, and neither does a later tab switch.
#[tokio::test]
async fn refused_change_after_switching_to_a_confirmed_auto_tab_keeps_the_window_default() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    for refused in [true, false] {
        let _home = mode_save_home(true);
        let mut app = test_app();
        app.auto_mode_gate = true;
        app.default_yolo = false;
        app.current_ui.permission_mode = Some("ask".into());
        let tab_a = resume_reporting(&mut app, "sess-a", K::Ask);
        let effects = dispatch(Action::SetPermissionMode(K::Auto), &mut app);
        let result = tracked_save(&effects, owner_allows()).await;
        dispatch(Action::TaskComplete(result), &mut app);
        let tab_b = resume_reporting(&mut app, "sess-b", K::Ask);
        let effects = dispatch(Action::SetPermissionMode(K::Ask), &mut app);
        let result = tracked_save(&effects, owner_allows()).await;
        dispatch(Action::TaskComplete(result), &mut app);
        assert!(
            !app.mode_from_session.contains(&tab_a) && !app.mode_from_session.contains(&tab_b),
            "both tabs run modes the user set"
        );
        let effects = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
        switch_to_agent(&mut app, tab_a, SwitchCause::Picker);
        let _unwritable = (!refused).then(|| mode_save_home(false));
        let tx = if refused {
            refusing_owner()
        } else {
            owner_allows()
        };
        let result = tracked_save(&effects, tx).await;
        dispatch(Action::TaskComplete(result), &mut app);
        let case = format!("refused={refused}");
        assert!(
            app.agents[&tab_a].session.is_auto(),
            "{case}: tab A keeps its Auto"
        );
        let b = &app.agents[&tab_b].session;
        assert_eq!((b.is_yolo(), b.is_auto()), (!refused, false), "{case}");
        assert_eq!(
            new_tab_flags(&mut app),
            (false, false),
            "{case}: /new is Ask"
        );
        switch_to_agent(&mut app, tab_b, SwitchCause::Picker);
        switch_to_agent(&mut app, tab_a, SwitchCause::Picker);
        assert_eq!(
            new_tab_flags(&mut app),
            (false, false),
            "{case}: a tab switch does not move the window default"
        );
    }
}

/// With the window default in Auto and a tab of its own in Ask, Shift+Tab Normal to Plan writes no window mode,
/// so the tab is not given the window's Auto.
#[test]
fn normal_to_plan_does_not_copy_the_window_default_onto_the_tab() {
    let mut app = test_app_with_agent();
    app.auto_mode_gate = true;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("auto".into());
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.session.yolo_mode = false;
    agent.session.auto_mode = false;
    dispatch(Action::CycleMode, &mut app);
    let agent = &app.agents[&AgentId(0)];
    assert_eq!(agent.plan_mode_pending, Some(true), "Normal to Plan");
    assert!(!agent.session.is_auto(), "the tab stays in its own Ask");
}

/// How the first of two in-flight changes ends.
#[derive(Clone, Copy, Debug)]
enum FirstChangeEnds {
    Refused,
    SaveFailed,
    ShiftTabSaveFailed,
    OldLeader,
}

/// From a confirmed Auto, Always-Approve then Ask are in flight. The first ends in
/// `ends` and the second is refused, in either order of the results. Neither was confirmed, so the tab, the window default
/// and `/new` end at Auto.
async fn failed_change_and_refusal(ends: FirstChangeEnds, refusal_first: bool) {
    use crate::app::actions::PermissionModeKind as K;
    let home = mode_save_home(true);
    std::fs::write(home.path().join("config.toml"), "[invalid").expect("invalid config");
    let mut app = test_app_with_agent();
    app.auto_mode_gate = true;
    app.yolo_policy_block = None;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("auto".into());
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.session.yolo_mode = false;
    agent.session.auto_mode = true;
    let first = match ends {
        FirstChangeEnds::ShiftTabSaveFailed => dispatch(Action::CycleMode, &mut app),
        _ => dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app),
    };
    assert!(
        !app.agents[&AgentId(0)].session.is_yolo(),
        "{ends:?}: R-140: Always-Approve waits for the result"
    );
    let second = dispatch(Action::SetPermissionMode(K::Ask), &mut app);
    let (tx, notified) = match ends {
        FirstChangeEnds::Refused => spawn_owner_check_agent(|| {
            Err(fuigo_shell::acp_error::invalid_request(
                "driven by another client",
            ))
        }),
        FirstChangeEnds::SaveFailed | FirstChangeEnds::ShiftTabSaveFailed => {
            spawn_owner_check_agent(|| Ok(()))
        }
        FirstChangeEnds::OldLeader => old_leader(),
    };
    let first = tracked_save(&first, tx).await;
    let second = tracked_save(&second, refusing_owner()).await;
    let results = if refusal_first {
        [second, first]
    } else {
        [first, second]
    };
    for result in results {
        dispatch(Action::TaskComplete(result), &mut app);
    }
    let case = format!("{ends:?} refusal_first={refusal_first}");
    let agent = &app.agents[&AgentId(0)];
    assert!(
        agent.session.is_auto() && !agent.session.is_yolo(),
        "{case}: the tab is back in the confirmed Auto"
    );
    assert!(
        !app.default_yolo,
        "{case}: the window default is not Always-Approve"
    );
    assert_eq!(
        app.current_ui.permission_mode.as_deref(),
        Some("auto"),
        "{case}"
    );
    assert_eq!(
        new_tab_flags(&mut app),
        (false, true),
        "{case}: /new is Auto"
    );
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    // An invalid config is a refused edit, so the session goes back to Auto.
    let told = match ends {
        FirstChangeEnds::SaveFailed | FirstChangeEnds::ShiftTabSaveFailed => 2,
        _ => 0,
    };
    assert_eq!(
        notified.load(std::sync::atomic::Ordering::SeqCst),
        told,
        "{case}: the session is not left told about a change that rolled back"
    );
}

#[tokio::test]
async fn every_failed_permission_change_settles_as_failed_in_both_orders() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    for ends in [
        FirstChangeEnds::Refused,
        FirstChangeEnds::SaveFailed,
        FirstChangeEnds::ShiftTabSaveFailed,
        FirstChangeEnds::OldLeader,
    ] {
        for refusal_first in [false, true] {
            failed_change_and_refusal(ends, refusal_first).await;
        }
    }
}

/// A mode the shell reports for a tab (a load or a reconnect) while a change on it is in flight is that tab's
/// confirmed mode; the refusal settles back to it, not to the mode before the change.
#[tokio::test]
async fn refusal_after_a_shell_report_goes_back_to_the_reported_mode() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(true);
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab = resume_reporting(&mut app, "sess-reported", K::Ask);
    let effects = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    crate::app::dispatch::apply_reported_permission_mode(&mut app, tab, Some(K::Auto));
    let result = tracked_save(&effects, refusing_owner()).await;
    dispatch(Action::TaskComplete(result), &mut app);
    let session = &app.agents[&tab].session;
    assert!(
        session.is_auto() && !session.is_yolo(),
        "the tab runs the mode the shell reported"
    );
}

/// Three changes on two tabs in flight. On tab A, Ask to Auto (saved); on tab B, Ask to
/// Always-Approve (refused, and its result arrives first); on tab A again, Auto to Always-Approve (an out-of-date leader).
/// Tab A ends in its confirmed Auto, tab B in Ask, and `/new` in Auto, the confirmed window default.
#[tokio::test]
async fn three_changes_on_two_tabs_end_at_the_confirmed_modes() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(true);
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab_a = resume_reporting(&mut app, "sess-three-a", K::Ask);
    let tab_b = resume_reporting(&mut app, "sess-three-b", K::Ask);
    switch_to_agent(&mut app, tab_a, SwitchCause::Picker);
    let a_auto = dispatch(Action::SetPermissionMode(K::Auto), &mut app);
    switch_to_agent(&mut app, tab_b, SwitchCause::Picker);
    let b_always = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    switch_to_agent(&mut app, tab_a, SwitchCause::Picker);
    let a_always = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    let b_always = tracked_save(&b_always, refusing_owner()).await;
    let a_auto = tracked_save(&a_auto, owner_allows()).await;
    let a_always = tracked_save(&a_always, old_leader().0).await;
    for result in [b_always, a_auto, a_always] {
        dispatch(Action::TaskComplete(result), &mut app);
    }
    let (a, b) = (&app.agents[&tab_a].session, &app.agents[&tab_b].session);
    assert!(
        a.is_auto() && !a.is_yolo(),
        "tab A is in its confirmed Auto"
    );
    assert!(!b.is_auto() && !b.is_yolo(), "tab B is back in Ask");
    assert_eq!(
        new_tab_flags(&mut app),
        (false, true),
        "/new is Auto, the confirmed window default"
    );
}

/// A reload of an existing tab (a restore, a resume into it) carries that tab's own mode, not the window
/// default, so an Ask tab under an Auto default is not raised to Auto by its own reload.
#[test]
fn a_load_of_an_existing_tab_carries_the_tabs_own_mode() {
    let mut app = test_app_with_agent();
    app.auto_mode_gate = true;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("auto".into());
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.session.yolo_mode = false;
    agent.session.auto_mode = false;
    let load = Effect::RestoreAndLoadSession {
        agent_id: AgentId(0),
        session_id: "sess-reload".into(),
        session_cwd: "/tmp".into(),
    };
    let flags =
        crate::app::event_loop::session_flags_for_effects(&mut app, std::slice::from_ref(&load));
    assert_eq!(
        (flags.yolo_mode, flags.auto_mode),
        (false, false),
        "the tab's own Ask"
    );
    assert_eq!(
        new_tab_flags(&mut app),
        (false, true),
        "/new still takes the window default"
    );
}

/// An agent that allows the owner check but fails every `fuigo/yolo_mode_changed` send (the session is not told).
fn notify_failing_owner() -> fuigo_acp_lib::AcpAgentTx {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                fuigo_acp_lib::AcpAgentMessage::ExtMethod(args) => {
                    let raw =
                        serde_json::value::RawValue::from_string("{}".into()).expect("raw {}");
                    let _ = args
                        .response_tx
                        .send(Ok(acp::ExtResponse::new(std::sync::Arc::from(raw))));
                }
                fuigo_acp_lib::AcpAgentMessage::ExtNotification(args) => {
                    let _ = args.response_tx.send(Err(acp::Error::internal_error()));
                }
                _ => {}
            }
        }
    });
    tx
}

/// A change to more approval waits for its result. `/new` before the refusal takes the confirmed
/// mode, and so does the tab; the refusal then changes nothing.
#[tokio::test]
async fn new_tab_during_a_pending_loosening_takes_the_confirmed_mode() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(true);
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab = resume_reporting(&mut app, "sess-h1", K::Ask);
    let effects = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    assert_eq!(
        new_tab_flags(&mut app),
        (false, false),
        "/new before the result is the confirmed Ask"
    );
    assert!(!app.agents[&tab].session.is_yolo(), "the tab waits too");
    let result = tracked_save(&effects, refusing_owner()).await;
    dispatch(Action::TaskComplete(result), &mut app);
    assert!(!app.agents[&tab].session.is_yolo(), "refused: still Ask");
    assert_eq!(
        new_tab_flags(&mut app),
        (false, false),
        "refused: /new is Ask"
    );
}

/// The default was saved but the session was not told. The loosening is not confirmed, so it never
/// applies, and a later refusal cannot restore it either.
#[tokio::test]
async fn a_loosening_saved_but_not_told_to_the_session_does_not_apply() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(true);
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab = resume_reporting(&mut app, "sess-h2", K::Ask);
    let effects = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    let result = tracked_save(&effects, notify_failing_owner()).await;
    let saved = std::fs::read_to_string(_home.path().join("config.toml")).unwrap_or_default();
    assert!(
        !saved.contains("always-approve"),
        "the unconfirmed default is not left saved: {saved}"
    );
    assert!(
        !saved.contains("permission_mode"),
        "R-146 (4): a key that was absent is removed, not written as default: {saved}"
    );
    dispatch(Action::TaskComplete(result), &mut app);
    assert!(
        !app.agents[&tab].session.is_yolo(),
        "not told: the tab stays Ask"
    );
    assert_eq!(
        new_tab_flags(&mut app),
        (false, false),
        "not told: /new is Ask"
    );
    let effects = dispatch(Action::SetPermissionMode(K::Ask), &mut app);
    let result = tracked_save(&effects, refusing_owner()).await;
    dispatch(Action::TaskComplete(result), &mut app);
    assert!(
        !app.agents[&tab].session.is_yolo(),
        "a later refusal does not restore the unconfirmed always-approve"
    );
    assert_eq!(new_tab_flags(&mut app), (false, false), "/new is still Ask");
}

/// A tightening applies at once. A restored always-approve tab under an Ask default asks for Auto: the tab is in
/// Auto at once, but Ask to Auto loosens the window default, so `/new` stays Ask until the change is confirmed.
#[tokio::test]
async fn a_tightening_applies_at_once_and_a_loosened_window_default_waits() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(true);
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab = resume_reporting(&mut app, "sess-split", K::AlwaysApprove);
    let effects = dispatch(Action::SetPermissionMode(K::Auto), &mut app);
    let s = &app.agents[&tab].session;
    assert!(s.is_auto() && !s.is_yolo(), "the tab tightened at once");
    assert_eq!(
        new_tab_flags(&mut app),
        (false, false),
        "/new waits for the result"
    );
    let result = tracked_save(&effects, owner_allows()).await;
    dispatch(Action::TaskComplete(result), &mut app);
    assert_eq!(
        new_tab_flags(&mut app),
        (false, true),
        "confirmed: /new is Auto"
    );
}

/// A tightening whose save fails stays in place with a warning, and the session is still told.
#[tokio::test]
async fn a_failed_tightening_save_keeps_the_tighter_mode() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(false);
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.default_yolo = true;
    app.current_ui.permission_mode = Some("always-approve".into());
    let tab = resume_reporting(&mut app, "sess-tighten", K::AlwaysApprove);
    let effects = dispatch(Action::SetPermissionMode(K::Ask), &mut app);
    assert!(!app.agents[&tab].session.is_yolo(), "Ask at once");
    let (tx, notified) = spawn_owner_check_agent(|| Ok(()));
    let result = tracked_save(&effects, tx).await;
    dispatch(Action::TaskComplete(result), &mut app);
    let s = &app.agents[&tab].session;
    assert!(
        !s.is_yolo() && !s.is_auto(),
        "the save failed: the tab keeps Ask"
    );
    assert_eq!(new_tab_flags(&mut app), (false, false), "/new keeps Ask");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        notified.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the session is told about the tighter mode"
    );
}

/// A pending loosening shows "switching" and leaves the tab in its confirmed mode.
#[test]
fn a_pending_loosening_shows_switching() {
    use crate::app::actions::PermissionModeKind as K;
    let mut app = test_app_with_agent();
    app.auto_mode_gate = true;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    dispatch(Action::SetPermissionMode(K::Auto), &mut app);
    let agent = &app.agents[&AgentId(0)];
    assert_eq!(
        agent.mode_switch_banner.as_ref().map(|(m, _)| m.as_str()),
        Some("Switching to mode: Auto\u{2026}")
    );
    assert!(!agent.session.is_auto(), "still Ask until confirmed");
}

/// A split change (the tab tightens, the window default loosens) whose save fails: the tab keeps the tighter
/// mode and the session is told about it, while the window default never moved.
#[tokio::test]
async fn a_split_change_whose_save_fails_keeps_the_tab_and_tells_the_session() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(false);
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab = resume_reporting(&mut app, "sess-split-fail", K::AlwaysApprove);
    let effects = dispatch(Action::SetPermissionMode(K::Auto), &mut app);
    let (tx, notified) = spawn_owner_check_agent(|| Ok(()));
    let result = tracked_save(&effects, tx).await;
    dispatch(Action::TaskComplete(result), &mut app);
    let s = &app.agents[&tab].session;
    assert!(
        s.is_auto() && !s.is_yolo(),
        "the tab keeps the tighter Auto"
    );
    assert_eq!(new_tab_flags(&mut app), (false, false), "/new stays Ask");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        notified.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the session is told about the tighter mode"
    );
}

/// A refused split change goes back like any refused tightening: the tab returns to its own always-approve
/// (what the session still runs), the window default never moved, and nothing is left waiting.
#[tokio::test]
async fn a_refused_split_change_puts_the_tab_back() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(true);
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab = resume_reporting(&mut app, "sess-split-refused", K::AlwaysApprove);
    let effects = dispatch(Action::SetPermissionMode(K::Auto), &mut app);
    let result = tracked_save(&effects, refusing_owner()).await;
    dispatch(Action::TaskComplete(result), &mut app);
    let agent = &app.agents[&tab];
    assert!(
        agent.session.is_yolo(),
        "back in the session's always-approve"
    );
    assert!(agent.pending_permission_modes.is_empty(), "nothing waits");
    assert_eq!(new_tab_flags(&mut app), (false, false), "/new stays Ask");
}

/// One queued permission with an allow-once option on tab `id`; the receiver sees any answer the pager sends.
fn queue_one_permission(
    app: &mut AppView,
    id: AgentId,
) -> tokio::sync::oneshot::Receiver<Result<acp::RequestPermissionResponse, acp::Error>> {
    use crate::views::permission_view::{PermissionFocus, PermissionViewState};
    use std::sync::Arc;
    let (response_tx, response_rx) = tokio::sync::oneshot::channel();
    let request = acp::RequestPermissionRequest::new(
        acp::SessionId::new(Arc::from("test-sess")),
        acp::ToolCallUpdate::new(
            acp::ToolCallId::new(Arc::from("tc-pending")),
            acp::ToolCallUpdateFields::default(),
        ),
        vec![acp::PermissionOption::new(
            acp::PermissionOptionId::new(Arc::from("opt-allow-once")),
            "Allow once",
            acp::PermissionOptionKind::AllowOnce,
        )],
    );
    let options = request.options.clone();
    app.agents
        .get_mut(&id)
        .expect("tab")
        .permission_queue
        .push_back(PermissionViewState {
            request: fuigo_acp_lib::AcpArgs {
                request,
                response_tx,
            },
            id: 1,
            focus: PermissionFocus::Options,
            options,
            active_idx: 0,
            bash_highlights: None,
            bash_selection_count: 0,
            bash_deny_selection_count: 0,
            bash_command_raw: None,
            mcp_scope: None,
            title: "pending".into(),
            description: vec![],
            args_expanded: false,
            desc_scroll: 0,
            subagent_label: None,
            auto_review: None,
            painted_rows: vec![],
            pattern: String::new(),
            options_scroll_offset: 0,
        });
    response_rx
}

/// Always-approve that waits for its result, and is then refused, answers no queued permission.
#[tokio::test]
async fn a_pending_or_refused_always_approve_leaves_queued_permissions_alone() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(true);
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab = resume_reporting(&mut app, "sess-queue", K::Ask);
    let mut rx = queue_one_permission(&mut app, tab);
    let effects = dispatch(Action::SetYoloMode(true), &mut app);
    assert_eq!(
        app.agents[&tab].permission_queue.len(),
        1,
        "pending: queued"
    );
    assert!(rx.try_recv().is_err(), "pending: not answered");
    let result = tracked_save(&effects, refusing_owner()).await;
    dispatch(Action::TaskComplete(result), &mut app);
    assert_eq!(
        app.agents[&tab].permission_queue.len(),
        1,
        "refused: queued"
    );
    assert!(rx.try_recv().is_err(), "refused: not answered");
}

/// A late confirm of a loosening on tab A does not undo a tightening of the window default made since on tab B
/// (tighten instant wins); tab A still takes its confirmed mode.
#[tokio::test]
async fn a_late_confirm_does_not_loosen_a_window_default_tightened_since() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(true);
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("auto".into());
    let tab_a = resume_reporting(&mut app, "sess-late-a", K::Auto);
    let tab_b = resume_reporting(&mut app, "sess-late-b", K::Auto);
    switch_to_agent(&mut app, tab_a, SwitchCause::Picker);
    let a = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    switch_to_agent(&mut app, tab_b, SwitchCause::Picker);
    let b = dispatch(Action::SetPermissionMode(K::Ask), &mut app);
    let a = tracked_save(&a, owner_allows()).await;
    let b = tracked_save(&b, owner_allows()).await;
    for result in [a, b] {
        dispatch(Action::TaskComplete(result), &mut app);
    }
    assert!(app.agents[&tab_a].session.is_yolo(), "tab A is confirmed");
    assert_eq!(
        new_tab_flags(&mut app),
        (false, false),
        "/new keeps tab B's Ask"
    );
}

/// Shift+Tab on a tab whose session does not exist yet is confirmed at once (no leader can refuse it),
/// so a refusal of another tab's change settling later does not undo it.
#[tokio::test]
async fn a_pre_session_shift_tab_survives_another_tabs_refusal() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(true);
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab_a = resume_reporting(&mut app, "sess-pre-a", K::Auto);
    let a = dispatch(Action::SetPermissionMode(K::Ask), &mut app);
    dispatch(Action::NewSession, &mut app);
    let ActiveView::Agent(tab_b) = app.active_view else {
        panic!("a new tab")
    };
    assert_ne!(tab_b, tab_a);
    dispatch(Action::CycleMode, &mut app);
    dispatch(Action::CycleMode, &mut app);
    assert_eq!(
        app.current_ui.permission_mode.as_deref(),
        Some("auto"),
        "Plan to Auto"
    );
    let a = tracked_save(&a, refusing_owner()).await;
    dispatch(Action::TaskComplete(a), &mut app);
    assert!(
        app.agents[&tab_a].session.is_auto(),
        "tab A is back in Auto"
    );
    assert_eq!(
        new_tab_flags(&mut app),
        (false, true),
        "/new keeps the Shift+Tab's Auto"
    );
}

/// A slow leader that answers each `fuigo/session/owner_check` 100 ms late, in order from `refuse` (true refuses),
/// and logs what reached it: "check" on arrival, "answered" on the reply, "told <mode>" for each `yolo_mode_changed`.
fn slow_scripted_leader(
    refuse: Vec<bool>,
) -> (
    fuigo_acp_lib::AcpAgentTx,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = log.clone();
    tokio::spawn(async move {
        let mut answers = refuse.into_iter();
        while let Some(msg) = rx.recv().await {
            match msg {
                fuigo_acp_lib::AcpAgentMessage::ExtMethod(args)
                    if args.request.method.as_ref() == "fuigo/session/owner_check" =>
                {
                    seen.lock().expect("log").push("check".into());
                    let refused = answers.next().unwrap_or(false);
                    let seen = seen.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        seen.lock().expect("log").push("answered".into());
                        let reply = if refused {
                            Err(fuigo_shell::acp_error::invalid_request(
                                "this session is driven by another client",
                            ))
                        } else {
                            let raw = serde_json::value::RawValue::from_string("{}".into())
                                .expect("raw {}");
                            Ok(acp::ExtResponse::new(std::sync::Arc::from(raw)))
                        };
                        let _ = args.response_tx.send(reply);
                    });
                }
                fuigo_acp_lib::AcpAgentMessage::ExtMethod(args) => {
                    let raw =
                        serde_json::value::RawValue::from_string("{}".into()).expect("raw {}");
                    let _ = args
                        .response_tx
                        .send(Ok(acp::ExtResponse::new(std::sync::Arc::from(raw))));
                }
                fuigo_acp_lib::AcpAgentMessage::ExtNotification(args) => {
                    if args.request.method.as_ref() == "fuigo/yolo_mode_changed" {
                        let params: serde_json::Value =
                            serde_json::from_str(args.request.params.get()).unwrap_or_default();
                        let mode = params["permission_mode"].as_str().unwrap_or("").to_string();
                        seen.lock().expect("log").push(format!("told {mode}"));
                    }
                    let _ = args.response_tx.send(Ok(()));
                }
                _ => {}
            }
        }
    });
    (tx, log)
}

/// Run `effects` through the event loop's effect runner, then dispatch every result as it lands (and run what
/// those results ask for) until nothing is left.
async fn run_mode_effects(app: &mut AppView, effects: Vec<Effect>) {
    let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tasks = tokio::task::JoinSet::new();
    crate::app::event_loop::process_effects(effects, &mut tasks, app, &progress_tx);
    while let Some(joined) = tasks.join_next().await {
        let result = joined.expect("task");
        let more = dispatch(Action::TaskComplete(result), app);
        crate::app::event_loop::process_effects(more, &mut tasks, app, &progress_tx);
    }
}

/// Two loosenings on one tab (Auto, then Always-Approve) under a slow leader that
/// refuses. Only the newest goes out: the superseded Auto is never checked, saved or sent, the refusal settles the
/// Always-Approve, and the tab, `/new` and the file stay at the confirmed Ask.
#[tokio::test]
async fn two_overlapping_loosenings_with_one_refused_settle_one_at_a_time() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.yolo_policy_block = None;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab = resume_reporting(&mut app, "sess-two-loose", K::Ask);
    let (tx, log) = slow_scripted_leader(vec![true]);
    app.acp_tx = tx;
    let mut effects = dispatch(Action::SetPermissionMode(K::Auto), &mut app);
    effects.extend(dispatch(
        Action::SetPermissionMode(K::AlwaysApprove),
        &mut app,
    ));
    assert!(!app.agents[&tab].session.is_yolo(), "both wait");
    run_mode_effects(&mut app, effects).await;
    assert_eq!(
        *log.lock().expect("log"),
        ["check", "answered"],
        "only the newest change goes out"
    );
    assert!(
        !app.agents[&tab].session.is_yolo(),
        "the refused newest does not apply"
    );
    assert!(app.agents[&tab].pending_permission_modes.is_empty());
    assert_eq!(new_tab_flags(&mut app), (false, false));
    let saved = std::fs::read_to_string(home.path().join("config.toml")).unwrap_or_default();
    assert!(
        !saved.contains("always-approve") && !saved.contains("auto"),
        "{saved}"
    );
}

/// Loosen, tighten, loosen on one tab under a slow leader that refuses the third. Each change is
/// sent only after the one before it settled; the first, superseded by the tightening, is never sent (Fable R7
/// M3), so the refused third leaves the tab, `/new` and the file at the confirmed Ask.
#[tokio::test]
async fn loosen_tighten_loosen_on_one_tab_under_a_slow_leader_ends_at_the_confirmed_mode() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.yolo_policy_block = None;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab = resume_reporting(&mut app, "sess-ltl", K::Ask);
    let (tx, log) = slow_scripted_leader(vec![false, true]);
    app.acp_tx = tx;
    let mut effects = vec![];
    for kind in [K::AlwaysApprove, K::Ask, K::AlwaysApprove] {
        effects.extend(dispatch(Action::SetPermissionMode(kind), &mut app));
    }
    run_mode_effects(&mut app, effects).await;
    assert_eq!(
        *log.lock().expect("log"),
        ["check", "answered", "told ask", "check", "answered"],
        "one change in flight per tab, in order"
    );
    assert!(
        !app.agents[&tab].session.is_yolo(),
        "the refused third change does not apply"
    );
    assert!(app.agents[&tab].pending_permission_modes.is_empty());
    assert_eq!(new_tab_flags(&mut app), (false, false), "/new is Ask");
    let saved = std::fs::read_to_string(home.path().join("config.toml")).unwrap_or_default();
    assert!(saved.contains("\"ask\""), "the file ends at Ask: {saved}");
}

/// A loosening asked before the tab's session exists saves nothing and is held on the tab. Once the
/// session exists only the newest held request is sent to it, and the tab takes it only when that is
/// confirmed. A confirm for a tab that is gone puts the saved default back to the window's confirmed one.
#[test]
fn a_held_pre_session_loosening_is_sent_once_the_session_exists() {
    use crate::app::actions::PermissionModeKind as K;
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.yolo_policy_block = None;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    dispatch(Action::NewSession, &mut app);
    let ActiveView::Agent(tab) = app.active_view else {
        panic!("a new tab")
    };
    assert!(app.agents[&tab].session.session_id.is_none());
    let mut asked = dispatch(Action::SetPermissionMode(K::Auto), &mut app);
    asked.extend(dispatch(
        Action::SetPermissionMode(K::AlwaysApprove),
        &mut app,
    ));
    assert!(
        !asked
            .iter()
            .any(|e| matches!(e, Effect::PersistPermissionMode { .. })),
        "nothing is saved before the session exists: {asked:?}"
    );
    assert!(!app.agents[&tab].session.is_yolo(), "held: waits");
    let sid = acp::SessionId::new("sess-pre-loose");
    let created = dispatch(
        Action::TaskComplete(TaskResult::SessionCreated {
            agent_id: tab,
            session_id: sid.clone(),
            models: None,
            scheduler_background_loops: None,
        }),
        &mut app,
    );
    let sent: Vec<Effect> = created
        .into_iter()
        .filter(|e| matches!(e, Effect::PersistPermissionMode { .. }))
        .collect();
    assert_eq!(sent.len(), 1, "only the newest request goes out: {sent:?}");
    assert!(
        matches!(&sent[0], Effect::PersistPermissionMode {
            canonical: "always-approve",
            session_id: Some(s),
            ..
        } if *s == sid),
        "{sent:?}"
    );
    assert!(
        !app.agents[&tab].session.is_yolo(),
        "the session was not told yet"
    );
    confirm_mode_changes(&mut app, &sent);
    assert!(
        app.agents[&tab].session.is_yolo(),
        "confirmed: the tab takes it"
    );
    assert!(app.agents[&tab].pending_permission_modes.is_empty());
    assert_eq!(new_tab_flags(&mut app), (true, false));
    // A dropped confirm (the tab is gone) never leaves the saved default looser than the window's.
    let mut app = test_app();
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab = resume_reporting(&mut app, "sess-gone", K::Ask);
    let effects = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    app.agents.shift_remove(&tab);
    let restore = dispatch_saved(&mut app, &effects);
    assert!(
        restores_ask(&restore),
        "the saved default goes back to Ask: {restore:?}"
    );
}

/// Whether `effects` put the saved default back to Ask (a guarded restore; nobody is told).
fn restores_ask(effects: &[Effect]) -> bool {
    effects.iter().any(|e| {
        matches!(
            e,
            Effect::PersistPermissionMode {
                canonical: "ask",
                session_id: None,
                persist: crate::app::actions::PermissionModePersist::Restore(_),
                ..
            }
        )
    })
}

/// Run only the permission mode effects of `effects` (and what their results ask for) through the effect runner.
async fn run_mode_only(app: &mut AppView, effects: Vec<Effect>) {
    let effects = effects
        .into_iter()
        .filter(|e| matches!(e, Effect::PersistPermissionMode { .. }))
        .collect();
    run_mode_effects(app, effects).await;
}

/// A held request leaves the default alone unless the session and the save both succeed.
#[tokio::test]
async fn a_pre_session_loosening_without_a_save_leaves_the_config_byte_identical() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    let config = home.path().join("config.toml");
    const SEED: &str = "# the user's own notes\n[ui]\npermission_mode    =   \"ask\"\n";
    for exit in [
        "refused",
        "old leader",
        "save failed",
        "fork failed first",
        "fork failed after",
        "tab closed",
        "quit",
        "bound by a load",
    ] {
        std::fs::write(&config, SEED).expect("seed");
        unsafe {
            std::env::set_var("FUIGO_HOME", home.path());
        }
        let mut app = test_app();
        app.auto_mode_gate = true;
        app.yolo_policy_block = None;
        app.default_yolo = false;
        app.current_ui.permission_mode = Some("ask".into());
        // A second tab, so the first may be closed.
        dispatch(Action::NewSession, &mut app);
        dispatch(Action::NewSession, &mut app);
        let ActiveView::Agent(tab) = app.active_view else {
            panic!("a new tab")
        };
        assert!(app.agents[&tab].session.session_id.is_none());
        app.acp_tx = match exit {
            "refused" => refusing_owner(),
            "old leader" => old_leader().0,
            _ => owner_allows(),
        };
        let asked = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
        let fork_failed = Action::TaskComplete(TaskResult::ForkSessionFailed {
            agent_id: tab,
            error: "fork failed".into(),
        });
        if exit == "fork failed first" {
            let more = dispatch(fork_failed, &mut app);
            run_mode_only(&mut app, asked).await;
            run_mode_only(&mut app, more).await;
        } else {
            run_mode_only(&mut app, asked).await;
            let more = match exit {
                "refused" | "old leader" | "save failed" => {
                    if exit == "save failed" {
                        // FUIGO_HOME is now a file, so saving fails.
                        unsafe {
                            std::env::set_var("FUIGO_HOME", &config);
                        }
                    }
                    dispatch(
                        Action::TaskComplete(TaskResult::SessionCreated {
                            agent_id: tab,
                            session_id: acp::SessionId::new("sess-r152"),
                            models: None,
                            scheduler_background_loops: None,
                        }),
                        &mut app,
                    )
                }
                "fork failed after" => dispatch(fork_failed, &mut app),
                "tab closed" => dispatch_sessions_confirm_close(&mut app, tab),
                "quit" => dispatch(Action::Quit, &mut app),
                _ => dispatch(
                    Action::TaskComplete(TaskResult::SessionLoaded {
                        attempt: 0,
                        agent_id: tab,
                        session_id: acp::SessionId::new("sess-r152-loaded"),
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
                ),
            };
            run_mode_only(&mut app, more).await;
        }
        assert_eq!(
            std::fs::read_to_string(&config).expect("config"),
            SEED,
            "{exit}: config.toml is untouched"
        );
        assert_eq!(
            new_tab_flags(&mut app),
            (false, false),
            "{exit}: /new is Ask"
        );
        if let Some(agent) = app.agents.get(&tab) {
            assert_eq!(agent.session.is_yolo(), exit == "save failed", "{exit}");
        }
    }
}

/// A restore is not a mode change. Window Ask; tab A asks for Auto, tab B is set to Ask, tab A asks
/// for Always-Approve. A's first confirm puts the saved default back; that restore neither drops A's second, still
/// waiting request nor marks the window rewritten, so A's second confirm applies to the tab and the window.
#[test]
fn a_restore_does_not_supersede_another_waiting_loosening() {
    use crate::app::actions::PermissionModeKind as K;
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.yolo_policy_block = None;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab_a = resume_reporting(&mut app, "sess-m1-a", K::Ask);
    let first = dispatch(Action::SetPermissionMode(K::Auto), &mut app);
    resume_reporting(&mut app, "sess-m1-b", K::Ask);
    let b = dispatch(Action::SetPermissionMode(K::Ask), &mut app);
    dispatch_saved(&mut app, &b);
    app.active_view = ActiveView::Agent(tab_a);
    let second = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    let restore = dispatch_saved(&mut app, &first);
    assert!(
        restores_ask(&restore),
        "A's first confirm puts the saved default back: {restore:?}"
    );
    assert_eq!(
        app.agents[&tab_a].pending_permission_modes.len(),
        1,
        "the restore leaves A's second request waiting"
    );
    let after = dispatch_saved(&mut app, &second);
    assert!(
        app.agents[&tab_a].session.is_yolo(),
        "A's second confirm applies"
    );
    assert!(
        !restores_ask(&after),
        "and its window default with it: {after:?}"
    );
    assert_eq!(new_tab_flags(&mut app), (true, false));
}

/// Under a slow leader, tab A in Ask asks for Always-Approve, and while its owner check is out asks
/// for Ask. The superseded loosening is never saved or sent: the session is only ever told Ask.
#[tokio::test]
async fn a_loosening_superseded_during_its_owner_check_is_never_sent() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.yolo_policy_block = None;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab = resume_reporting(&mut app, "sess-m3", K::Ask);
    let (tx, log) = slow_scripted_leader(vec![false, false]);
    app.acp_tx = tx;
    let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tasks = tokio::task::JoinSet::new();
    let loosen = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    crate::app::event_loop::process_effects(loosen, &mut tasks, &mut app, &progress_tx);
    while !log.lock().expect("log").iter().any(|l| l == "check") {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let tighten = dispatch(Action::SetPermissionMode(K::Ask), &mut app);
    crate::app::event_loop::process_effects(tighten, &mut tasks, &mut app, &progress_tx);
    while let Some(joined) = tasks.join_next().await {
        let more = dispatch(Action::TaskComplete(joined.expect("task")), &mut app);
        crate::app::event_loop::process_effects(more, &mut tasks, &mut app, &progress_tx);
    }
    assert_eq!(
        *log.lock().expect("log"),
        ["check", "answered", "check", "answered", "told ask"],
        "the superseded Always-Approve is never saved or sent"
    );
    assert!(!app.agents[&tab].session.is_yolo());
    assert!(app.agents[&tab].pending_permission_modes.is_empty());
    let saved = std::fs::read_to_string(home.path().join("config.toml")).unwrap_or_default();
    assert!(!saved.contains("always-approve"), "{saved}");
}

/// Tab A asks for a loosening; another tab then confirms Ask (the file
/// holds it); A's session is not told. Whatever the window default was, nothing of A's change reaches the file.
#[tokio::test]
async fn a_loosening_the_session_was_not_told_never_reaches_the_file() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    let config = home.path().join("config.toml");
    const ASK: &str = "[ui]\npermission_mode = \"ask\"\n";
    for (window, tab_mode, asked) in [
        ("auto", K::Auto, K::AlwaysApprove),
        ("auto", K::Ask, K::Auto),
        ("always-approve", K::Ask, K::Auto),
        ("always-approve", K::Ask, K::AlwaysApprove),
    ] {
        let mut app = test_app();
        app.auto_mode_gate = true;
        app.yolo_policy_block = None;
        app.default_yolo = window == "always-approve";
        app.current_ui.permission_mode = Some(window.into());
        resume_reporting(&mut app, "sess-r154-h1", tab_mode);
        let a = dispatch(Action::SetPermissionMode(asked), &mut app);
        std::fs::write(&config, ASK).expect("another tab's Ask");
        let result = tracked_save(&a, notify_failing_owner()).await;
        assert!(
            matches!(
                result,
                TaskResult::PermissionModeResolved {
                    result: crate::app::actions::PermissionModeResult::NotNotified { .. },
                    ..
                }
            ),
            "window {window}, asked {asked:?}: {result:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&config).expect("config"),
            ASK,
            "window {window}, asked {asked:?}: the file keeps the confirmed Ask"
        );
    }
}

/// A leader that allows every owner check at once and acks each `fuigo/yolo_mode_changed` 100 ms late, logging
/// "told <mode>" when it arrives.
fn slow_notify_leader() -> (
    fuigo_acp_lib::AcpAgentTx,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = log.clone();
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                fuigo_acp_lib::AcpAgentMessage::ExtMethod(args) => {
                    let raw =
                        serde_json::value::RawValue::from_string("{}".into()).expect("raw {}");
                    let _ = args
                        .response_tx
                        .send(Ok(acp::ExtResponse::new(std::sync::Arc::from(raw))));
                }
                fuigo_acp_lib::AcpAgentMessage::ExtNotification(args) => {
                    let params: serde_json::Value =
                        serde_json::from_str(args.request.params.get()).unwrap_or_default();
                    let mode = params["permission_mode"].as_str().unwrap_or("").to_string();
                    seen.lock().expect("log").push(format!("told {mode}"));
                    tokio::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        let _ = args.response_tx.send(Ok(()));
                    });
                }
                _ => {}
            }
        }
    });
    (tx, log)
}

/// Wait until `mode` has reached the leader (its ack is still out).
async fn wait_until_told(log: &std::sync::Mutex<Vec<String>>, mode: &str) {
    let told = format!("told {mode}");
    let wait = async {
        while !log.lock().expect("log").contains(&told) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    if tokio::time::timeout(std::time::Duration::from_secs(10), wait)
        .await
        .is_err()
    {
        panic!("{told} never reached the leader");
    }
}

/// Tab A in Ask asks for Always-Approve; while its session is being told, A is set to Ask, whose
/// save then fails. The superseded loosening never writes, so the file keeps the confirmed Ask, and A's session ends in
/// Ask.
#[tokio::test]
async fn a_loosening_superseded_before_its_save_never_writes() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    let config = home.path().join("config.toml");
    const SEED: &str = "[ui]\npermission_mode = \"ask\"\n";
    std::fs::write(&config, SEED).expect("seed");
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.yolo_policy_block = None;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab = resume_reporting(&mut app, "sess-r154-h2", K::Ask);
    let (tx, log) = slow_notify_leader();
    app.acp_tx = tx;
    let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tasks = tokio::task::JoinSet::new();
    let loosen = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    crate::app::event_loop::process_effects(loosen, &mut tasks, &mut app, &progress_tx);
    wait_until_told(&log, "always-approve").await;
    // FUIGO_HOME is now a file, so the Ask's save fails.
    unsafe {
        std::env::set_var("FUIGO_HOME", &config);
    }
    let tighten = dispatch(Action::SetPermissionMode(K::Ask), &mut app);
    crate::app::event_loop::process_effects(tighten, &mut tasks, &mut app, &progress_tx);
    while let Some(joined) = tasks.join_next().await {
        let more = dispatch(Action::TaskComplete(joined.expect("task")), &mut app);
        crate::app::event_loop::process_effects(more, &mut tasks, &mut app, &progress_tx);
    }
    assert_eq!(std::fs::read_to_string(&config).expect("config"), SEED);
    assert!(!app.agents[&tab].session.is_yolo());
    assert_eq!(
        log.lock().expect("log").last().map(String::as_str),
        Some("told ask"),
        "the session ends in Ask"
    );
}

/// A loosening to Always-Approve (asked on a resumed tab, or held until the session was created)
/// is being told to its session when the app quits. The file keeps the confirmed Ask: a loosening is saved only on the
/// session's ack.
#[tokio::test]
async fn quit_while_a_loosening_is_being_told_leaves_the_file_at_the_confirmed_mode() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    let config = home.path().join("config.toml");
    const SEED: &str = "# the user's own notes\n[ui]\npermission_mode    =   \"ask\"\n";
    for held in [false, true] {
        std::fs::write(&config, SEED).expect("seed");
        let mut app = test_app();
        app.auto_mode_gate = true;
        app.yolo_policy_block = None;
        app.default_yolo = false;
        app.current_ui.permission_mode = Some("ask".into());
        let (tx, log) = slow_notify_leader();
        let loosen = if held {
            dispatch(Action::NewSession, &mut app);
            let ActiveView::Agent(tab) = app.active_view else {
                panic!("a new tab")
            };
            app.acp_tx = tx;
            dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
            dispatch(
                Action::TaskComplete(TaskResult::SessionCreated {
                    agent_id: tab,
                    session_id: acp::SessionId::new("sess-r154-h3-held"),
                    models: None,
                    scheduler_background_loops: None,
                }),
                &mut app,
            )
        } else {
            resume_reporting(&mut app, "sess-r154-h3", K::Ask);
            app.acp_tx = tx;
            dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app)
        };
        let loosen = loosen
            .into_iter()
            .filter(|e| matches!(e, Effect::PersistPermissionMode { .. }))
            .collect();
        let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tasks = tokio::task::JoinSet::new();
        crate::app::event_loop::process_effects(loosen, &mut tasks, &mut app, &progress_tx);
        wait_until_told(&log, "always-approve").await;
        let more = dispatch(Action::Quit, &mut app);
        // Nothing has begun to write, so quit does not wait (a zero timeout polls once).
        tokio::time::timeout(
            std::time::Duration::ZERO,
            crate::app::event_loop::settle_started_mode_saves(&mut tasks, &mut app),
        )
        .await
        .expect("quit adds no wait");
        // Quitting drops the tasks still running.
        tasks.shutdown().await;
        run_mode_only(&mut app, more).await;
        assert_eq!(
            std::fs::read_to_string(&config).expect("config"),
            SEED,
            "held {held}: config.toml is untouched"
        );
    }
}

#[tokio::test]
async fn a_failed_default_write_confirms_only_the_requesting_session() {
    use crate::app::actions::{ModeSaves, PermissionModeKind as K};
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    let config = home.path().join("config.toml");
    let lock = home.path().join("config.toml.lock");
    const SEED: &str = "[ui]\npermission_mode = \"ask\"\n";
    std::fs::write(&config, SEED).expect("seed");
    std::fs::create_dir(&lock).expect("block the write lock");
    let mut app = app_in_mode(K::Ask);
    let tab = AgentId(0);
    app.agents.get_mut(&tab).unwrap().plan_mode_active = true;
    let mut rx = queue_one_permission(&mut app, tab);
    let (tx, log) = slow_notify_leader();
    app.acp_tx = tx;
    let loosen = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    run_mode_only(&mut app, loosen).await;
    assert_eq!(*log.lock().expect("log"), ["told always-approve"]);
    let agent = &app.agents[&tab];
    assert!(agent.session.is_yolo());
    assert!(agent.pending_permission_modes.is_empty());
    assert_eq!(
        agent.mode_switch_banner.as_ref().map(|(m, _)| m.as_str()),
        Some("Switched to mode: Always-Approve")
    );
    assert!(matches!(
        rx.try_recv().expect("answered").expect("approved").outcome,
        acp::RequestPermissionOutcome::Selected(_)
    ));
    let toast = read_toast(&app);
    assert!(toast.contains("always-approve for this session only"));
    assert!(toast.contains("could not save it as the default"));
    assert!(toast.contains("plan mode still blocks file edits"));
    assert!(!app.confirmed_modes.tracking());
    assert!(!ModeSaves::lock(&app.confirmed_modes.saves()).any_started());
    assert_eq!(app.current_ui.permission_mode.as_deref(), Some("ask"));
    assert_eq!(new_tab_flags(&mut app), (false, false));
    let created = dispatch(Action::NewSession, &mut app);
    assert_eq!(create_overrides(&created), [None]);
    assert_eq!(tab_mode(&app), "ask");
    assert!(app.agents[&tab].session.is_yolo());
    assert_eq!(std::fs::read_to_string(&config).unwrap(), SEED);
    std::fs::remove_dir(lock).expect("unblock saves");
    fuigo_shell::util::config::set_show_timeline(true)
        .await
        .unwrap();
    let saved = std::fs::read_to_string(config).unwrap();
    assert!(saved.contains("permission_mode = \"ask\""));
    assert!(!saved.contains("always-approve"));
}

#[tokio::test]
async fn a_session_only_warning_stays_on_the_tab_that_changed() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    std::fs::create_dir(home.path().join("config.toml.lock")).expect("block the write lock");
    let mut app = app_in_mode(K::Ask);
    let tab = AgentId(0);
    let (tx, _log) = slow_notify_leader();
    app.acp_tx = tx;
    let loosen = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    dispatch(Action::NewSession, &mut app);
    run_mode_only(&mut app, loosen).await;
    let shown = |agent: &crate::app::agent_view::AgentView| {
        agent
            .toast
            .as_ref()
            .is_some_and(|(m, _)| m.contains("for this session only"))
    };
    assert!(shown(&app.agents[&tab]));
    assert!(
        app.agents
            .iter()
            .filter(|(id, _)| **id != tab)
            .all(|(_, a)| !shown(a))
    );
    assert!(app.agents.len() > 1);
}

#[tokio::test]
async fn a_session_only_change_respects_the_previous_or_a_newer_window_default() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(false);
    for newer in [false, true] {
        let mut app = app_in_mode(K::AlwaysApprove);
        let tab = resume_reporting(&mut app, "resumed", K::Ask);
        let effects = dispatch(Action::SetPermissionMode(K::Auto), &mut app);
        assert_eq!(new_tab_flags(&mut app), (false, true));
        let result = tracked_save(&effects, owner_allows()).await;
        if newer {
            switch_to_agent(&mut app, AgentId(0), SwitchCause::Picker);
            dispatch_confirmed(Action::SetPermissionMode(K::Ask), &mut app);
        }
        dispatch(Action::TaskComplete(result), &mut app);
        assert!(app.agents[&tab].session.is_auto());
        assert_eq!(new_tab_flags(&mut app), (!newer, false));
        assert!(!app.confirmed_modes.tracking());
    }
}

#[tokio::test]
async fn repeating_then_tightening_a_session_only_mode_settles() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(false);
    let mut app = app_in_mode(K::Ask);
    let (tx, log) = slow_notify_leader();
    app.acp_tx = tx;
    for (action, kind) in [
        (Action::SetPermissionMode(K::Auto), K::Auto),
        (Action::SetPermissionMode(K::Auto), K::Auto),
        (Action::CycleMode, K::AlwaysApprove),
        (Action::SetPermissionMode(K::Ask), K::Ask),
    ] {
        let effects = dispatch(action, &mut app);
        run_mode_only(&mut app, effects).await;
        assert_eq!(tab_mode(&app), kind.as_canonical());
        assert_eq!(new_tab_flags(&mut app), (false, false));
        assert!(app.agents[&AgentId(0)].pending_permission_modes.is_empty());
        assert!(!app.confirmed_modes.tracking());
    }
    assert_eq!(
        *log.lock().expect("log"),
        ["told auto", "told auto", "told always-approve", "told ask"]
    );
}

#[tokio::test]
async fn a_pinned_mode_is_refused_even_when_the_default_cannot_be_written() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    std::fs::write(
        home.path().join("requirements.toml"),
        "[ui]\ndisable_bypass_permissions_mode = true\n",
    )
    .unwrap();
    std::fs::create_dir(home.path().join("config.toml.lock")).unwrap();
    let mut app = app_in_mode(K::Ask);
    app.yolo_policy_block = fuigo_workspace::permission::resolution::yolo_disabled_by_policy();
    let mut rx = queue_one_permission(&mut app, AgentId(0));
    let effects = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    assert!(effects.is_empty());
    assert_eq!(read_toast(&app), POLICY_WARNING);
    assert_eq!(tab_mode(&app), "ask");
    assert!(rx.try_recv().is_err());
    assert!(!app.confirmed_modes.tracking());
}

#[tokio::test]
async fn a_closed_tab_with_a_failed_write_needs_no_restore() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(false);
    let mut app = test_app_with_two_agents();
    let effects = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    let result = tracked_save(&effects, owner_allows()).await;
    dispatch_sessions_confirm_close(&mut app, AgentId(0));
    assert!(!app.agents.contains_key(&AgentId(0)));
    let more = dispatch(Action::TaskComplete(result), &mut app);
    assert!(mode_requests(&more).is_empty());
    assert!(!app.confirmed_modes.tracking());
    assert_eq!(new_tab_flags(&mut app), (false, false));
}

/// A load binds `tab` to session `sid`, which runs in Ask.
fn resume_into(app: &mut AppView, tab: AgentId, sid: &str) {
    dispatch(
        Action::TaskComplete(TaskResult::SessionLoaded {
            attempt: 0,
            agent_id: tab,
            session_id: acp::SessionId::new(sid),
            models: None,
            code_restored: false,
            restore_summary: None,
            restore_degree: None,
            running_prompt_id: None,
            scheduler_background_loops: None,
            restored_permission_mode: Some(crate::app::actions::PermissionModeKind::Ask),
            plan_review_restoring: false,
        }),
        app,
    );
    assert_eq!(
        app.agents[&tab].session.session_id,
        Some(acp::SessionId::new(sid))
    );
}

/// Window Auto; resumed tab A in Ask asks for Always-Approve. While its session is being told, its window default
/// stops applying: another tab sets the window default to Ask, the Auto gate closes, A is closed, or a load binds A to
/// another session. A's
/// save never writes the looser value, so a quit right after A's task ends (its result never dispatched) leaves the file
/// at the confirmed Auto.
#[tokio::test]
#[serial_test::serial(FUIGO_AGENT_DASHBOARD)]
async fn a_loosening_whose_window_default_will_not_apply_never_writes() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    let config = home.path().join("config.toml");
    const SEED: &str = "# the user's own notes\n[ui]\npermission_mode    =   \"auto\"\n";
    let mut written = vec![];
    for exit in [
        "window changed",
        "auto gated off",
        "tab closed",
        "bound by a load",
    ] {
        std::fs::write(&config, SEED).expect("seed");
        let mut app = test_app();
        app.auto_mode_gate = true;
        app.yolo_policy_block = None;
        app.default_yolo = false;
        app.current_ui.permission_mode = Some("auto".into());
        // A second tab, so A may be closed.
        dispatch(Action::NewSession, &mut app);
        let tab = resume_reporting(&mut app, "sess-r154-gap", K::Ask);
        let (tx, log) = slow_notify_leader();
        app.acp_tx = tx;
        let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tasks = tokio::task::JoinSet::new();
        let loosen = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
        crate::app::event_loop::process_effects(loosen, &mut tasks, &mut app, &progress_tx);
        wait_until_told(&log, "always-approve").await;
        match exit {
            "window changed" => {
                dispatch(Action::NewSession, &mut app);
                dispatch(Action::SetPermissionMode(K::Ask), &mut app);
                assert_eq!(new_tab_flags(&mut app), (false, false), "{exit}");
            }
            "auto gated off" => {
                app.auto_mode_gate = false;
                crate::app::dispatch::downgrade_displayed_auto_if_gated(&mut app);
                assert_eq!(new_tab_flags(&mut app), (false, false), "{exit}");
            }
            "tab closed" => {
                dispatch(Action::OpenDashboard, &mut app);
                app.dashboard.as_mut().expect("dashboard").attached_agent = Some(tab);
                dispatch(Action::DashboardOverlayStop, &mut app);
                assert!(!app.agents.contains_key(&tab), "{exit}");
            }
            _ => {
                resume_into(&mut app, tab, "sess-r154-gap-loaded");
            }
        }
        // Quit right after A's save task ends: its result is never dispatched.
        while let Some(joined) = tasks.join_next().await {
            joined.expect("task");
        }
        if std::fs::read_to_string(&config).expect("config") != SEED {
            written.push(exit);
        }
    }
    assert!(written.is_empty(), "config.toml was rewritten: {written:?}");
}

/// Window and file Always-Approve; resumed tab A in Ask asks for Auto, which tightens the window default at once.
/// A is closed, or a load binds it to another session, while its session is being told: the tightened default is still
/// saved, so the file is never left looser than the window default.
#[tokio::test]
#[serial_test::serial(FUIGO_AGENT_DASHBOARD)]
async fn a_void_change_still_saves_the_window_default_it_tightened() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    let config = home.path().join("config.toml");
    for closed in [true, false] {
        std::fs::write(&config, "[ui]\npermission_mode = \"always-approve\"\n").expect("seed");
        let mut app = test_app();
        app.auto_mode_gate = true;
        app.yolo_policy_block = None;
        app.default_yolo = true;
        app.current_ui.permission_mode = Some("always-approve".into());
        dispatch(Action::NewSession, &mut app);
        let tab = resume_reporting(&mut app, "sess-r154-void", K::Ask);
        let (tx, log) = slow_notify_leader();
        app.acp_tx = tx;
        let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tasks = tokio::task::JoinSet::new();
        let change = dispatch(Action::SetPermissionMode(K::Auto), &mut app);
        crate::app::event_loop::process_effects(change, &mut tasks, &mut app, &progress_tx);
        wait_until_told(&log, "auto").await;
        if closed {
            dispatch(Action::OpenDashboard, &mut app);
            app.dashboard.as_mut().expect("dashboard").attached_agent = Some(tab);
            dispatch(Action::DashboardOverlayStop, &mut app);
            assert!(!app.agents.contains_key(&tab));
        } else {
            resume_into(&mut app, tab, "sess-r154-void-loaded");
        }
        while let Some(joined) = tasks.join_next().await {
            joined.expect("task");
        }
        let saved = std::fs::read_to_string(&config).expect("config");
        assert!(
            saved.contains("permission_mode = \"auto\""),
            "closed {closed}: {saved}"
        );
    }
}

/// Window and file Always-Approve; a tab (in Ask, or in Always-Approve) asks for Auto, which
/// tightens the window default at once. Before its save writes, the Auto gate tightens the window default to Ask with no
/// save. The file then gets that Ask: not the Auto, and not left at Always-Approve.
#[tokio::test]
async fn a_change_whose_window_default_was_tightened_meanwhile_saves_the_tighter_one() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    let config = home.path().join("config.toml");
    let mut wrong = vec![];
    for tab_mode in [K::Ask, K::AlwaysApprove] {
        std::fs::write(&config, "[ui]\npermission_mode = \"always-approve\"\n").expect("seed");
        let mut app = test_app();
        app.auto_mode_gate = true;
        app.yolo_policy_block = None;
        app.default_yolo = true;
        app.current_ui.permission_mode = Some("always-approve".into());
        resume_reporting(&mut app, "sess-r154-tight", tab_mode);
        let (tx, log) = slow_notify_leader();
        app.acp_tx = tx;
        let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tasks = tokio::task::JoinSet::new();
        let change = dispatch(Action::SetPermissionMode(K::Auto), &mut app);
        crate::app::event_loop::process_effects(change, &mut tasks, &mut app, &progress_tx);
        // A tab in Always-Approve tightens: it saves first, so the gate closes before its task first runs.
        if tab_mode == K::Ask {
            wait_until_told(&log, "auto").await;
        }
        app.auto_mode_gate = false;
        crate::app::dispatch::downgrade_displayed_auto_if_gated(&mut app);
        assert_eq!(new_tab_flags(&mut app), (false, false), "{tab_mode:?}");
        // Quit right after the save task ends: its result is never dispatched.
        while let Some(joined) = tasks.join_next().await {
            joined.expect("task");
        }
        let saved = std::fs::read_to_string(&config).expect("config");
        if !saved.contains("permission_mode = \"ask\"") {
            wrong.push((tab_mode, saved));
        }
    }
    assert!(wrong.is_empty(), "not the window default: {wrong:?}");
}

/// Window and file Always-Approve; tab A asks for Auto and is slow, tab B asks for Ask after it and ends first. With B
/// confirmed, A's Auto does not write over B's Ask. With B refused, A's Auto is still saved, so the file never stays at
/// Always-Approve. A stricter file that no later change wrote does not stop A: window Always-Approve (a flag), file Ask,
/// no tab B, and Auto is saved.
#[tokio::test]
async fn a_slow_tightening_never_loosens_the_file_another_tab_tightened() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    let config = home.path().join("config.toml");
    let mut wrong = vec![];
    for (file, b_refused, want) in [
        ("always-approve", Some(false), "ask"),
        ("always-approve", Some(true), "auto"),
        ("ask", None, "auto"),
    ] {
        std::fs::write(&config, format!("[ui]\npermission_mode = \"{file}\"\n")).expect("seed");
        let mut app = test_app();
        app.auto_mode_gate = true;
        app.yolo_policy_block = None;
        app.default_yolo = true;
        app.current_ui.permission_mode = Some("always-approve".into());
        let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
        resume_reporting(&mut app, "sess-slow-a", K::AlwaysApprove);
        let slow_a = dispatch(Action::SetPermissionMode(K::Auto), &mut app);
        // B's change runs to its end before A's, which was asked for first, gets to save.
        let mut runs = vec![];
        if let Some(b_refused) = b_refused {
            resume_reporting(&mut app, "sess-fast-b", K::AlwaysApprove);
            let fast_b = dispatch(Action::SetPermissionMode(K::Ask), &mut app);
            let b_leader = if b_refused {
                refusing_owner()
            } else {
                owner_allows()
            };
            runs.push((fast_b, b_leader));
        }
        runs.push((slow_a, owner_allows()));
        for (effects, leader) in runs {
            app.acp_tx = leader;
            let mut tasks = tokio::task::JoinSet::new();
            crate::app::event_loop::process_effects(effects, &mut tasks, &mut app, &progress_tx);
            while let Some(joined) = tasks.join_next().await {
                let next = dispatch(Action::TaskComplete(joined.expect("task")), &mut app);
                crate::app::event_loop::process_effects(next, &mut tasks, &mut app, &progress_tx);
            }
        }
        let saved = std::fs::read_to_string(&config).expect("config");
        if !saved.contains(&format!("permission_mode = \"{want}\"")) {
            wrong.push((file, b_refused, saved));
        }
    }
    assert!(
        wrong.is_empty(),
        "(file before, B refused, file after): {wrong:?}"
    );
}

/// R-154 (the residual): a loosening to Always-Approve has written `config.toml` and its result is not
/// dispatched yet when its tab closes and the app quits. Quit puts the file back to the confirmed Ask. With the tab still
/// open the loosening was saved and told, so the file keeps it; quit does not run its confirm.
#[tokio::test]
#[serial_test::serial(FUIGO_AGENT_DASHBOARD)]
async fn quit_after_a_loosening_wrote_puts_it_back_when_its_tab_closed() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    let config = home.path().join("config.toml");
    for closed in [true, false] {
        std::fs::write(&config, "[ui]\npermission_mode = \"ask\"\n").expect("seed");
        let mut app = test_app();
        app.auto_mode_gate = true;
        app.yolo_policy_block = None;
        app.default_yolo = false;
        app.current_ui.permission_mode = Some("ask".into());
        dispatch(Action::NewSession, &mut app);
        let tab = resume_reporting(&mut app, "sess-r154-quit", K::Ask);
        let (tx, _log) = slow_notify_leader();
        app.acp_tx = tx;
        let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tasks = tokio::task::JoinSet::new();
        let loosen = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
        crate::app::event_loop::process_effects(loosen, &mut tasks, &mut app, &progress_tx);
        let written = async {
            while !std::fs::read_to_string(&config)
                .expect("config")
                .contains("always-approve")
            {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), written)
            .await
            .expect("the loosening is saved");
        if closed {
            dispatch(Action::OpenDashboard, &mut app);
            app.dashboard.as_mut().expect("dashboard").attached_agent = Some(tab);
            dispatch(Action::DashboardOverlayStop, &mut app);
            assert!(!app.agents.contains_key(&tab));
        }
        dispatch(Action::Quit, &mut app);
        // The exit every normal quit of the loop takes.
        let mut stall =
            crate::app::event_loop_stall::StallRollup::new(std::time::Duration::from_secs(60));
        crate::app::event_loop::finish_loop_run(&mut tasks, &mut app, &mut stall).await;
        tasks.shutdown().await;
        let want = if closed { "ask" } else { "always-approve" };
        let saved = std::fs::read_to_string(&config).expect("config");
        assert!(
            saved.contains(&format!("permission_mode = \"{want}\"")),
            "closed {closed}: {saved}"
        );
        if !closed {
            assert!(
                !app.agents[&tab].session.is_yolo(),
                "quit does not run the confirm, which approves queued permissions"
            );
        }
    }
}

/// Quit waits at most 2 seconds for a started save that does not end.
#[tokio::test]
async fn quit_waits_at_most_two_seconds_for_a_started_save() {
    let mut app = test_app();
    crate::app::actions::ModeSaves::lock(&app.confirmed_modes.saves()).start(1);
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(std::future::pending::<TaskResult>());
    let quit = std::time::Instant::now();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        crate::app::event_loop::settle_started_mode_saves(&mut tasks, &mut app),
    )
    .await
    .expect("bounded");
    assert!(quit.elapsed() >= std::time::Duration::from_secs(2));
}

/// A held loosening is sent with the window default of the moment it is sent. Window Auto
/// (confirmed on resumed tab B); session-less tab A asks for Always-Approve (held); a session-less tab C then sets the
/// window default to Ask; A's session is created and its request sent; B's tightening to Ask is then refused. The
/// restore puts back the confirmed window default, Ask, never the Auto A's request was asked under.
#[tokio::test]
async fn a_held_loosening_is_sent_with_the_current_window_default() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(true);
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.yolo_policy_block = None;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    dispatch(Action::NewSession, &mut app);
    let ActiveView::Agent(tab_a) = app.active_view else {
        panic!("a new tab")
    };
    let tab_b = resume_reporting(&mut app, "sess-m1-held-b", K::Ask);
    let auto = dispatch(Action::SetPermissionMode(K::Auto), &mut app);
    dispatch_saved(&mut app, &auto);
    assert_eq!(new_tab_flags(&mut app), (false, true), "window Auto");
    app.active_view = ActiveView::Agent(tab_a);
    let held = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    assert!(
        !held
            .iter()
            .any(|e| matches!(e, Effect::PersistPermissionMode { .. })),
        "A's request is held: {held:?}"
    );
    dispatch(Action::NewSession, &mut app);
    let c = dispatch(Action::SetPermissionMode(K::Ask), &mut app);
    dispatch_saved(&mut app, &c);
    assert_eq!(new_tab_flags(&mut app), (false, false), "C set window Ask");
    let sent = dispatch(
        Action::TaskComplete(TaskResult::SessionCreated {
            agent_id: tab_a,
            session_id: acp::SessionId::new("sess-m1-held-a"),
            models: None,
            scheduler_background_loops: None,
        }),
        &mut app,
    );
    assert!(
        sent.iter().any(|e| matches!(
            e,
            Effect::PersistPermissionMode {
                canonical: "always-approve",
                ..
            }
        )),
        "A's held request is sent: {sent:?}"
    );
    assert_eq!(app.agents[&tab_a].pending_permission_modes.len(), 1);
    app.active_view = ActiveView::Agent(tab_b);
    let b = dispatch(Action::SetPermissionMode(K::Ask), &mut app);
    let refused = tracked_save(&b, refusing_owner()).await;
    dispatch(Action::TaskComplete(refused), &mut app);
    assert_eq!(
        new_tab_flags(&mut app),
        (false, false),
        "the restore keeps window Ask"
    );
}

/// A tab's mode change is sent naming that tab's session, so the shell changes only it and
/// never a sibling session of the same window.
#[tokio::test]
async fn a_mode_change_notice_names_only_its_tabs_session() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(true);
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.yolo_policy_block = None;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    resume_reporting(&mut app, "sess-sibling", K::Ask);
    resume_reporting(&mut app, "sess-own", K::Ask);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let seen = told.clone();
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                fuigo_acp_lib::AcpAgentMessage::ExtMethod(args) => {
                    let raw =
                        serde_json::value::RawValue::from_string("{}".into()).expect("raw {}");
                    let _ = args
                        .response_tx
                        .send(Ok(acp::ExtResponse::new(std::sync::Arc::from(raw))));
                }
                fuigo_acp_lib::AcpAgentMessage::ExtNotification(args) => {
                    if args.request.method.as_ref() == "fuigo/yolo_mode_changed" {
                        seen.lock().expect("log").push(
                            serde_json::from_str(args.request.params.get()).unwrap_or_default(),
                        );
                    }
                    let _ = args.response_tx.send(Ok(()));
                }
                _ => {}
            }
        }
    });
    for kind in [K::Auto, K::Ask] {
        let effects = dispatch(Action::SetPermissionMode(kind), &mut app);
        let result = tracked_save(&effects, tx.clone()).await;
        dispatch(Action::TaskComplete(result), &mut app);
    }
    let told = told.lock().expect("log").clone();
    assert_eq!(told.len(), 2, "{told:?}");
    for notice in &told {
        assert_eq!(
            notice["sessionId"], "sess-own",
            "only the tab's own session: {notice}"
        );
    }
}

/// Under an Ask window, tab A asks for Always-Approve (it waits); tab B, restored in Auto, is set
/// to Ask (instant, the same rank as the window). A's later confirm must not raise the window over B's newer Ask, and
/// the saved default goes back to Ask.
#[test]
fn a_confirm_does_not_raise_a_window_default_rewritten_at_the_same_rank() {
    use crate::app::actions::PermissionModeKind as K;
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.yolo_policy_block = None;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    let tab_a = resume_reporting(&mut app, "sess-m3-a", K::Ask);
    let a = dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
    resume_reporting(&mut app, "sess-m3-b", K::Auto);
    let b = dispatch(Action::SetPermissionMode(K::Ask), &mut app);
    dispatch_saved(&mut app, &b);
    let after_a = dispatch_saved(&mut app, &a);
    assert!(
        app.agents[&tab_a].session.is_yolo(),
        "A's own tab takes its confirmed change"
    );
    assert_eq!(
        new_tab_flags(&mut app),
        (false, false),
        "/new keeps B's newer Ask"
    );
    assert_eq!(app.current_ui.permission_mode.as_deref(), Some("ask"));
    assert!(
        restores_ask(&after_a),
        "the saved default goes back to Ask: {after_a:?}"
    );
}

/// W-TUI-80: the tab in view jumps to Plan by Shift+Tab on the plan nudge (the collapse to Ask is confirmed).
fn nudge_jump_to_plan(app: &mut AppView) {
    let ActiveView::Agent(id) = app.active_view else {
        panic!("an agent is in view")
    };
    let _ = app.agents.get_mut(&id).unwrap().ephemeral_tip.show(
        crate::tips::plan_nudge::plan_nudge_tip(),
        &mut std::collections::HashMap::new(),
    );
    dispatch_confirmed(Action::CycleMode, app);
    assert_eq!(
        app.agents[&id].plan_mode_pending,
        Some(true),
        "the jump enters Plan"
    );
    assert_eq!(tab_mode(app), "ask", "the jump collapses to Ask");
}

fn app_in_mode(kind: crate::app::actions::PermissionModeKind) -> AppView {
    let mut app = test_app_with_agent();
    app.auto_mode_gate = true;
    app.yolo_policy_block = None;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    dispatch_confirmed(Action::SetPermissionMode(kind), &mut app);
    assert_eq!(tab_mode(&app), kind.as_canonical());
    app
}

/// The permission mode of the tab in view.
fn tab_mode(app: &AppView) -> &'static str {
    let ActiveView::Agent(id) = app.active_view else {
        panic!("an agent is in view")
    };
    let session = &app.agents[&id].session;
    match (session.is_yolo(), session.is_auto()) {
        (true, _) => "always-approve",
        (_, true) => "auto",
        _ => "ask",
    }
}

/// Answer a plan review on the tab in view and dispatch what the key press asks for, as the event loop does.
fn answer_plan_review(app: &mut AppView, approve: bool, note: &str) -> Vec<Effect> {
    use crate::app::app_view::InputOutcome;
    let ActiveView::Agent(id) = app.active_view else {
        panic!("an agent is in view")
    };
    let agent = app.agents.get_mut(&id).unwrap();
    agent.plan_mode_active = true;
    agent.plan_mode_pending = None;
    let (tx, _rx) = tokio::sync::oneshot::channel();
    agent.plan_approval_view = Some(
        crate::views::plan_approval_view::PlanApprovalViewState::new(
            crate::views::plan_approval_view::ExitPlanModeExtRequest {
                session_id: "test-session".into(),
                tool_call_id: "call-1".into(),
                plan_content: Some("# Plan".into()),
            },
            Default::default(),
            tx,
        ),
    );
    agent.prompt.set_text(note);
    let outcome = if approve {
        agent.approve_plan()
    } else {
        agent.abandon_plan()
    };
    match outcome {
        InputOutcome::Action(action) => dispatch(action, app),
        InputOutcome::ActionPair(first, second) => {
            let mut effects = dispatch(first, app);
            effects.extend(dispatch(second, app));
            effects
        }
        _ => vec![],
    }
}

/// W-TUI-80 under R-140: the restore waits for its result, so until then the tab and the window stay in Ask.
fn assert_restore_waits_then_applies(app: &mut AppView, effects: &[Effect], prior: &str) {
    assert_eq!(tab_mode(app), "ask", "a restore is never optimistic");
    assert_eq!(
        new_tab_flags(app),
        (false, false),
        "nor is the window default"
    );
    assert_eq!(app.current_ui.permission_mode.as_deref(), Some("ask"));
    let asked: Vec<_> = effects
        .iter()
        .filter_map(|e| match e {
            Effect::PersistPermissionMode {
                canonical,
                session_id,
                persist: crate::app::actions::PermissionModePersist::WithRollback("ask"),
                ..
            } => Some((*canonical, session_id.is_some())),
            _ => None,
        })
        .collect();
    assert_eq!(
        asked,
        [(prior, true)],
        "one change, through the refusable path"
    );
    dispatch_saved(app, effects);
    assert_eq!(
        tab_mode(app),
        prior,
        "the confirm restores the mode from before plan"
    );
}

/// W-TUI-80: the nudge's jump collapses Auto to Ask; approving the plan returns to Auto.
#[test]
fn nudge_collapse_then_plan_approve_restores_auto() {
    use crate::app::actions::PermissionModeKind as K;
    let mut app = app_in_mode(K::Auto);
    nudge_jump_to_plan(&mut app);
    let effects = answer_plan_review(&mut app, true, "");
    assert_restore_waits_then_applies(&mut app, &effects, "auto");
    assert_eq!(new_tab_flags(&mut app), (false, true), "/new is Auto again");
}

/// W-TUI-80: approving with notes still sends the notes, and abandoning restores too.
#[test]
fn nudge_collapse_then_approve_with_notes_or_abandon_restores() {
    use crate::app::actions::PermissionModeKind as K;
    let mut app = app_in_mode(K::AlwaysApprove);
    nudge_jump_to_plan(&mut app);
    let effects = answer_plan_review(&mut app, true, "mind the tests");
    assert!(
        format!("{effects:?}").contains("mind the tests"),
        "the review notes are sent: {effects:?}"
    );
    assert_restore_waits_then_applies(&mut app, &effects, "always-approve");

    let mut app = app_in_mode(K::AlwaysApprove);
    nudge_jump_to_plan(&mut app);
    let effects = answer_plan_review(&mut app, false, "");
    assert_restore_waits_then_applies(&mut app, &effects, "always-approve");
}

/// W-TUI-80: Shift+Tab out of Plan returns to the mode before the jump instead of the ring's next one (Auto).
#[test]
fn nudge_collapse_then_shift_tab_out_restores_always_approve() {
    use crate::app::actions::PermissionModeKind as K;
    let mut app = app_in_mode(K::AlwaysApprove);
    nudge_jump_to_plan(&mut app);
    let effects = dispatch(Action::CycleMode, &mut app);
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::SetSessionMode { mode_id, .. } if &*mode_id.0 == "default"
        )),
        "the session leaves Plan: {effects:?}"
    );
    assert_restore_waits_then_applies(&mut app, &effects, "always-approve");
    assert_eq!(app.agents[&AgentId(0)].plan_mode_pending, Some(false));
}

/// W-TUI-80: turning plan mode off in the settings leaves Plan too.
#[test]
fn nudge_collapse_then_plan_mode_off_restores() {
    use crate::app::actions::{PermissionModeKind as K, PlanModeKind};
    let mut app = app_in_mode(K::Auto);
    nudge_jump_to_plan(&mut app);
    let effects = dispatch(Action::SetPlanMode(PlanModeKind::Off), &mut app);
    assert_restore_waits_then_applies(&mut app, &effects, "auto");
}

/// W-TUI-80: a policy that pins always-approve off while the tab is in Plan holds on the restore; Plan is still left.
#[test]
fn restore_respects_yolo_policy_pin() {
    use crate::app::actions::PermissionModeKind as K;
    const PIN: &str = "pinned by policy";
    for shift_tab in [true, false] {
        let mut app = app_in_mode(K::AlwaysApprove);
        nudge_jump_to_plan(&mut app);
        app.yolo_policy_block = Some(PIN);
        app.agents.get_mut(&AgentId(0)).unwrap().toast = None;
        let effects = if shift_tab {
            let effects = dispatch(Action::CycleMode, &mut app);
            assert!(
                effects
                    .iter()
                    .any(|e| matches!(e, Effect::SetSessionMode { .. })),
                "a pin must not strand the session in Plan: {effects:?}"
            );
            effects
        } else {
            answer_plan_review(&mut app, true, "")
        };
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::PersistPermissionMode { .. })),
            "nothing is asked for: {effects:?}"
        );
        assert_eq!(tab_mode(&app), "ask");
        assert_eq!(app.current_ui.permission_mode.as_deref(), Some("ask"));
        let agent = &app.agents[&AgentId(0)];
        assert!(agent.pending_permission_modes.is_empty());
        assert_eq!(agent.toast.as_ref().map(|(t, _)| t.as_str()), Some(PIN));
    }
}

#[tokio::test]
async fn only_a_refused_plan_restore_stays_in_ask() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(false);
    for refused in [true, false] {
        let mut app = app_in_mode(K::Auto);
        nudge_jump_to_plan(&mut app);
        let effects = answer_plan_review(&mut app, true, "");
        assert_eq!(app.agents[&AgentId(0)].pending_permission_modes.len(), 1);
        let result = if refused {
            mode_change_result(&effects, false)
        } else {
            tracked_save(&effects, owner_allows()).await
        };
        dispatch(Action::TaskComplete(result), &mut app);
        assert_eq!(tab_mode(&app), if refused { "ask" } else { "auto" });
        assert_eq!(new_tab_flags(&mut app), (false, false), "refused={refused}");
    }
}

/// W-TUI-80: a mode the user picks while in Plan wins; leaving Plan does not bring the older one back, and a later plan
/// that the nudge did not start restores nothing.
#[test]
fn a_mode_picked_in_plan_wins_over_the_restore() {
    use crate::app::actions::PermissionModeKind as K;
    let mut app = app_in_mode(K::AlwaysApprove);
    nudge_jump_to_plan(&mut app);
    dispatch_confirmed(Action::SetPermissionMode(K::Auto), &mut app);
    dispatch_confirmed(Action::SetPermissionMode(K::Ask), &mut app);
    let effects = answer_plan_review(&mut app, true, "");
    assert!(effects.is_empty(), "nothing to restore: {effects:?}");
    assert_eq!(tab_mode(&app), "ask");

    // Control: the same approve with no pick restores, once.
    let mut app = app_in_mode(K::Auto);
    nudge_jump_to_plan(&mut app);
    let effects = answer_plan_review(&mut app, true, "");
    dispatch_saved(&mut app, &effects);
    assert_eq!(tab_mode(&app), "auto");
    app.agents.get_mut(&AgentId(0)).unwrap().plan_mode_active = false;
    app.agents.get_mut(&AgentId(0)).unwrap().plan_mode_pending = None;
    dispatch_confirmed(Action::SetPermissionMode(K::Ask), &mut app);
    dispatch(Action::CycleMode, &mut app);
    let effects = answer_plan_review(&mut app, true, "");
    assert!(effects.is_empty(), "the value is used once: {effects:?}");
}

/// W-TUI-80: a tab that resumed in its own Auto under an Ask window gets its Auto back, but the window default (and so
/// the saved one) stays Ask: approving a plan is not choosing a default. The same when another tab picked Ask meanwhile.
#[test]
fn a_restore_never_raises_a_window_default_the_jump_did_not_lower() {
    use crate::app::actions::PermissionModeKind as K;
    let mut app = test_app();
    app.auto_mode_gate = true;
    app.yolo_policy_block = None;
    app.default_yolo = false;
    app.current_ui.permission_mode = Some("ask".into());
    resume_reporting(&mut app, "sess-own-auto", K::Auto);
    nudge_jump_to_plan(&mut app);
    let effects = answer_plan_review(&mut app, true, "");
    assert_restore_waits_then_applies(&mut app, &effects, "auto");
    assert_eq!(new_tab_flags(&mut app), (false, false), "/new stays Ask");
    assert_eq!(app.current_ui.permission_mode.as_deref(), Some("ask"));

    let mut app = app_in_mode(K::Auto);
    nudge_jump_to_plan(&mut app);
    let first = app.active_view;
    resume_reporting(&mut app, "sess-other", K::Auto);
    dispatch_confirmed(Action::SetPermissionMode(K::Ask), &mut app);
    app.active_view = first;
    let effects = answer_plan_review(&mut app, true, "");
    assert_restore_waits_then_applies(&mut app, &effects, "auto");
    assert_eq!(
        new_tab_flags(&mut app),
        (false, false),
        "/new keeps the other tab's newer Ask"
    );
}

/// W-TUI-115: a plan review opens on the tab in view (a key has already reached it). Returns the shell's side of it.
fn open_plan_review(
    app: &mut AppView,
    plan: Option<&str>,
    note: &str,
) -> tokio::sync::oneshot::Receiver<fuigo_acp_lib::AcpResult<acp::ExtResponse>> {
    let ActiveView::Agent(id) = app.active_view else {
        panic!("an agent is in view")
    };
    let agent = app.agents.get_mut(&id).unwrap();
    agent.plan_mode_active = true;
    agent.plan_mode_pending = None;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut review = crate::views::plan_approval_view::PlanApprovalViewState::new(
        crate::views::plan_approval_view::ExitPlanModeExtRequest {
            session_id: "test-session".into(),
            tool_call_id: "call-1".into(),
            plan_content: plan.map(Into::into),
        },
        Default::default(),
        tx,
    );
    review.shortcuts_armed = true;
    agent.plan_approval_view = Some(review);
    agent.prompt.set_text(note);
    agent.show_plan_preview();
    rx
}

/// Press `c` on the tab in view and dispatch what it asks for, as the event loop does.
fn press(app: &mut AppView, c: char) -> Vec<Effect> {
    use crate::app::app_view::InputOutcome;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    let ActiveView::Agent(id) = app.active_view else {
        panic!("an agent is in view")
    };
    let modifiers = if c.is_uppercase() {
        KeyModifiers::SHIFT
    } else {
        KeyModifiers::NONE
    };
    let outcome = app.agents.get_mut(&id).unwrap().handle_input(
        &Event::Key(KeyEvent::new(KeyCode::Char(c), modifiers)),
        &crate::actions::ActionRegistry::defaults(),
    );
    match outcome {
        InputOutcome::Action(action) => dispatch(action, app),
        InputOutcome::ActionPair(first, second) => {
            let mut effects = dispatch(first, app);
            effects.extend(dispatch(second, app));
            effects
        }
        _ => vec![],
    }
}

fn review_outcome(
    mut rx: tokio::sync::oneshot::Receiver<fuigo_acp_lib::AcpResult<acp::ExtResponse>>,
) -> String {
    let answer = rx.try_recv().expect("the review is answered").expect("ok");
    let answer: serde_json::Value = serde_json::from_str(answer.0.get()).expect("json");
    answer["outcome"].as_str().expect("outcome").to_owned()
}

/// The new tab's `session/new` succeeds.
fn new_tab_starts(app: &mut AppView) -> Vec<Effect> {
    dispatch(
        Action::TaskComplete(TaskResult::SessionCreated {
            agent_id: AgentId(1),
            session_id: acp::SessionId::new("sess-new"),
            models: None,
            scheduler_background_loops: None,
        }),
        app,
    )
}

fn create_overrides(effects: &[Effect]) -> Vec<Option<crate::app::actions::PermissionModeKind>> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::CreateSession {
                permission_mode_override,
                ..
            } => Some(*permission_mode_override),
            _ => None,
        })
        .collect()
}

fn mode_requests(effects: &[Effect]) -> Vec<(&'static str, Option<String>, u64)> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::PersistPermissionMode {
                canonical,
                session_id,
                before,
                ..
            } => Some((
                *canonical,
                session_id.as_ref().map(|s| s.0.to_string()),
                before.request,
            )),
            _ => None,
        })
        .collect()
}

/// W-TUI-115: the old review is answered `abandoned` and the old session is sent nothing; the new tab, in the same
/// folder, gets the plan with the user's comments and notes as its first prompt, verbatim.
#[test]
fn clear_context_abandons_the_old_review_and_prompts_only_the_new_tab() {
    const PLAN: &str = "# Plan\n\n1. Do the thing\n/new\nthen /btw check it";
    let mut app = app_in_mode(crate::app::actions::PermissionModeKind::Ask);
    let rx = open_plan_review(&mut app, Some(PLAN), "mind the tests");
    let old = app.agents.get_mut(&AgentId(0)).unwrap();
    old.plan_approval_view.as_mut().unwrap().comments.push(
        crate::views::plan_approval_view::PlanComment {
            id: 0,
            line_range: 3..4,
            text: "do it twice".into(),
        },
    );
    let cwd = old.session.cwd.clone();
    let effects = press(&mut app, 't');
    assert_eq!(review_outcome(rx), "abandoned");
    assert_eq!(app.agents.len(), 2);
    assert!(matches!(app.active_view, ActiveView::Agent(AgentId(1))));
    assert_eq!(create_overrides(&effects).len(), 1, "{effects:?}");
    assert!(
        effects.iter().all(|e| matches!(
            e,
            Effect::CreateSession { .. } | Effect::UnregisterActiveSession { .. }
        )),
        "nothing goes to the old session: {effects:?}"
    );
    let old = &app.agents[&AgentId(0)];
    assert!(old.session.pending_prompts.is_empty());
    assert!(old.plan_approval_view.is_none() && old.line_viewer.is_none());
    assert_eq!(old.plan_mode_pending, Some(false));
    assert!(mode_requests(&effects).is_empty());

    let new = &app.agents[&AgentId(1)];
    assert_eq!(new.session.cwd, cwd, "the same folder");
    assert_eq!(new.session.pending_prompts.len(), 1);
    let prompt = &new.session.pending_prompts[0].text.text;
    for part in [PLAN, "> 1. Do the thing", "do it twice", "mind the tests"] {
        assert!(prompt.contains(part), "{part:?} missing from {prompt}");
    }
    let sent = format!("{:?}", new_tab_starts(&mut app));
    assert!(
        sent.contains("sess-new") && sent.contains("do it twice"),
        "the plan is the new session's first prompt: {sent}"
    );
    assert!(app.agents[&AgentId(1)].session.pending_prompts.is_empty());
}

#[tokio::test]
async fn clear_context_new_tab_waits_in_ask_for_the_mode_from_before_plan() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(false);
    for (kind, result) in [
        (K::Auto, "confirmed"),
        (K::AlwaysApprove, "confirmed"),
        (K::Auto, "refused"),
        (K::AlwaysApprove, "save failed"),
    ] {
        let mut app = app_in_mode(kind);
        nudge_jump_to_plan(&mut app);
        let _rx = open_plan_review(&mut app, Some("# Plan"), "");
        let effects = press(&mut app, 't');
        assert_eq!(create_overrides(&effects), [Some(K::Ask)]);
        assert!(
            mode_requests(&effects).is_empty(),
            "held until the session exists: {effects:?}"
        );
        assert!(
            app.agents[&AgentId(0)].permission_before_plan.is_none(),
            "the old tab keeps nothing to restore"
        );
        let effects = new_tab_starts(&mut app);
        let asked = mode_requests(&effects);
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].0, kind.as_canonical());
        assert_eq!(asked[0].1.as_deref(), Some("sess-new"));
        assert_eq!(tab_mode(&app), "ask");
        assert_eq!(new_tab_flags(&mut app), (false, false));
        match result {
            "confirmed" => {
                dispatch_saved(&mut app, &effects);
                assert_eq!(tab_mode(&app), kind.as_canonical());
            }
            "refused" => {
                let refused = mode_change_result(&effects, false);
                dispatch(Action::TaskComplete(refused), &mut app);
            }
            _ => {
                let failed = tracked_save(&effects, owner_allows()).await;
                dispatch(Action::TaskComplete(failed), &mut app);
            }
        }
        if result != "confirmed" {
            let expected = if result == "refused" {
                "ask"
            } else {
                kind.as_canonical()
            };
            assert_eq!(tab_mode(&app), expected, "{result}");
            assert_eq!(new_tab_flags(&mut app), (false, false), "{result}");
        }
        app.active_view = ActiveView::Agent(AgentId(0));
        assert_eq!(tab_mode(&app), "ask", "only the new tab asks for it");
    }
}

/// W-TUI-115: a plan the nudge did not start (`/plan` in always-approve, or in a tab's own Auto). The new tab starts in Ask
/// even under an Always-Approve window and asks for the old tab's mode; its confirm writes neither the window default nor
/// `config.toml`, and the window default is not lowered either.
#[test]
fn clear_context_mode_of_a_plan_the_nudge_did_not_start_is_for_the_tab_only() {
    use crate::app::actions::PermissionModeKind as K;
    for auto_tab in [false, true] {
        let mut app = app_in_mode(K::AlwaysApprove);
        let old = app.agents.get_mut(&AgentId(0)).unwrap();
        old.session.yolo_mode = !auto_tab;
        old.session.auto_mode = auto_tab;
        let _rx = open_plan_review(&mut app, Some("# Plan"), "");
        let effects = press(&mut app, 't');
        assert_eq!(create_overrides(&effects), [Some(K::Ask)]);
        assert_eq!(tab_mode(&app), "ask");
        assert_eq!(new_tab_flags(&mut app), (true, false), "window unchanged");
        let effects = new_tab_starts(&mut app);
        let asked = mode_requests(&effects);
        assert_eq!(asked.len(), 1);
        assert!(
            app.confirmed_modes.window_written_after(asked[0].2),
            "the save task writes no default for it"
        );
        assert_eq!(tab_mode(&app), "ask");
        dispatch_saved(&mut app, &effects);
        assert_eq!(
            tab_mode(&app),
            if auto_tab { "auto" } else { "always-approve" }
        );
        assert_eq!(new_tab_flags(&mut app), (true, false), "window unchanged");
    }
    // A pin set while in Plan holds: nothing is asked for.
    let mut app = app_in_mode(K::AlwaysApprove);
    nudge_jump_to_plan(&mut app);
    app.yolo_policy_block = Some("pinned by policy");
    let _rx = open_plan_review(&mut app, Some("# Plan"), "");
    press(&mut app, 't');
    assert!(mode_requests(&new_tab_starts(&mut app)).is_empty());
    assert_eq!(tab_mode(&app), "ask");
}

/// W-TUI-115: the worktree preference is not consulted; the plan was made for this folder.
#[test]
fn clear_context_opens_no_worktree_question() {
    use crate::app::app_view::WorktreeMode;
    for mode in [WorktreeMode::Ask, WorktreeMode::Always] {
        let mut app = app_in_mode(crate::app::actions::PermissionModeKind::Ask);
        app.new_session_worktree_mode = mode;
        app.cwd_has_git_ancestor = true;
        app.agents.get_mut(&AgentId(0)).unwrap().current_branch = Some("main".into());
        let _rx = open_plan_review(&mut app, Some("# Plan"), "");
        let effects = press(&mut app, 't');
        assert_eq!(create_overrides(&effects).len(), 1, "{effects:?}");
        assert!(app.agents.values().all(|a| a.question_view.is_none()));
        assert!(
            app.agents[&AgentId(0)].session.pending_prompts.is_empty(),
            "the plan never reaches the old tab"
        );
        assert_eq!(app.agents[&AgentId(1)].session.pending_prompts.len(), 1);
    }
}

/// W-TUI-115: when the new session cannot start, its tab stays in view in Ask with the whole plan in its prompt
/// box; nothing is sent or saved, and the old tab's prompt box is not touched.
#[test]
fn clear_context_failed_start_keeps_the_plan_in_the_new_tab() {
    use crate::app::actions::PermissionModeKind as K;
    let mut app = app_in_mode(K::AlwaysApprove);
    nudge_jump_to_plan(&mut app);
    let _rx = open_plan_review(&mut app, Some("# Plan\n\nstep one\nstep two"), "my note");
    press(&mut app, 't');
    let queued = app.agents[&AgentId(1)].session.pending_prompts[0]
        .text
        .text
        .clone();
    let effects = dispatch(
        Action::TaskComplete(TaskResult::SessionFailed {
            agent_id: AgentId(1),
            error: "No space left on device".into(),
        }),
        &mut app,
    );
    assert!(effects.is_empty(), "nothing is sent or saved: {effects:?}");
    assert!(matches!(app.active_view, ActiveView::Agent(AgentId(1))));
    let new = &app.agents[&AgentId(1)];
    assert_eq!(new.prompt.text(), queued, "whole and editable");
    assert!(new.session.pending_prompts.is_empty());
    assert!(new.pending_permission_modes.is_empty());
    assert!(new.load_failed);
    assert_eq!(tab_mode(&app), "ask");
    assert_eq!(new_tab_flags(&mut app), (false, false));
    assert_eq!(app.agents[&AgentId(0)].prompt.text(), "");
    // Enter is refused and keeps the text.
    assert!(dispatch(Action::SendPrompt(queued.clone()), &mut app).is_empty());
    assert_eq!(app.agents[&AgentId(1)].prompt.text(), queued);
}

#[test]
fn failed_start_of_a_new_tab_returns_a_single_prompt() {
    let mut app = app_in_mode(crate::app::actions::PermissionModeKind::Ask);
    dispatch(Action::NewSession, &mut app);
    let id = AgentId(1);
    let new = app.agents.get_mut(&id).unwrap();
    new.session.enqueue_prompt("typed early".into());
    dispatch(
        Action::TaskComplete(TaskResult::SessionFailed {
            agent_id: id,
            error: "No space left on device".into(),
        }),
        &mut app,
    );
    assert!(matches!(app.active_view, ActiveView::Agent(active) if active == id));
    let new = &app.agents[&id];
    assert!(new.load_failed);
    assert_eq!(new.prompt.text(), "typed early");
    assert!(new.session.pending_prompts.is_empty());
    assert_eq!(app.agents[&AgentId(0)].prompt.text(), "");
}

/// W-TUI-115: a double key press, or the action arriving twice, opens one tab.
#[test]
fn clear_context_twice_opens_one_tab() {
    let mut app = app_in_mode(crate::app::actions::PermissionModeKind::Ask);
    let _rx = open_plan_review(&mut app, Some("# Plan"), "");
    press(&mut app, 't');
    assert!(press(&mut app, 't').is_empty());
    assert!(dispatch(Action::ImplementPlanInNewTab, &mut app).is_empty());
    assert_eq!(app.agents.len(), 2);
    app.active_view = ActiveView::Agent(AgentId(0));
    assert!(dispatch(Action::ImplementPlanInNewTab, &mut app).is_empty());
    assert_eq!(app.agents.len(), 2);
}

/// W-TUI-115: refused with the review still open when there is no plan to carry, when the notes hold a slash command, or
/// when no session may start; the first key after the review opens is text.
#[test]
fn clear_context_refusals_keep_the_review_open() {
    use crate::app::actions::PermissionModeKind as K;
    for case in ["no plan", "slash", "no start", "first key"] {
        let mut app = app_in_mode(K::Ask);
        let plan = (case != "no plan").then_some("# Plan");
        let note = if case == "slash" { "/new" } else { "" };
        let mut rx = open_plan_review(&mut app, plan, note);
        if case == "no start" {
            app.auth_state = crate::app::app_view::AuthState::Pending { error: None };
        }
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.toast = None;
        agent.session.enqueue_prompt("queued".into());
        if case == "first key" {
            agent.plan_approval_view.as_mut().unwrap().shortcuts_armed = false;
        }
        assert!(press(&mut app, 't').is_empty(), "{case}");
        assert_eq!(app.agents.len(), 1, "{case}");
        let agent = &app.agents[&AgentId(0)];
        assert!(agent.plan_approval_view.is_some(), "{case}");
        assert!(rx.try_recv().is_err(), "{case}: not answered");
        assert_eq!(agent.session.queue_len(), 1, "{case}: nothing is taken");
        if case == "first key" {
            assert_eq!(agent.prompt.text(), "t");
        } else {
            assert!(agent.toast.is_some(), "{case}: says why");
        }
    }
}

/// W-TUI-115 in minimal mode: the same key works, and a refusal goes to the transcript (no toasts there).
#[test]
fn clear_context_works_in_minimal_mode() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    crate::app::set_minimal_mode_active_for_test(true);
    let mut app = app_in_mode(crate::app::actions::PermissionModeKind::Ask);
    app.screen_mode = crate::app::ScreenMode::Minimal;
    let _rx = open_plan_review(&mut app, None, "");
    let rows = app.agents[&AgentId(0)].scrollback.len();
    press(&mut app, 't');
    assert_eq!(app.agents[&AgentId(0)].scrollback.len(), rows + 1);
    assert_eq!(app.agents.len(), 1);

    let rx = open_plan_review(&mut app, Some("# Plan"), "");
    press(&mut app, 't');
    assert_eq!(review_outcome(rx), "abandoned");
    assert!(matches!(app.active_view, ActiveView::Agent(AgentId(1))));
    assert!(format!("{:?}", new_tab_starts(&mut app)).contains("# Plan"));
}

/// W-TUI-115: the plan file as it is now (the user may have edited it during the review) and its path.
#[test]
fn clear_context_carries_the_edited_plan_file_and_its_path() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(true);
    let mut app = app_in_mode(crate::app::actions::PermissionModeKind::Ask);
    let _rx = open_plan_review(&mut app, Some("# Reviewed"), "");
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.plan_approval_view.as_mut().unwrap().source =
        crate::views::plan_approval_view::PlanReviewSource::FileBacked;
    let path = agent.plan_file_path().expect("a session has a plan path");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "# Edited by hand").unwrap();
    press(&mut app, 't');
    let prompt = &app.agents[&AgentId(1)].session.pending_prompts[0].text.text;
    assert!(prompt.contains("# Edited by hand"), "{prompt}");
    assert!(prompt.contains(&path.display().to_string()), "{prompt}");
    assert!(!prompt.contains("# Reviewed"), "{prompt}");
}

/// W-TUI-115 leaves the plain Approve key alone.
#[test]
fn plain_approve_key_is_unchanged() {
    let mut app = app_in_mode(crate::app::actions::PermissionModeKind::Ask);
    let rx = open_plan_review(&mut app, Some("# Plan"), "");
    assert!(press(&mut app, 'a').is_empty());
    assert_eq!(review_outcome(rx), "approved");
    assert_eq!(app.agents.len(), 1);
}

/// `t` works in either case, and `A`, which Caps Lock sends for `a`, approves here. `n` stays the preview's
/// next search match, and an unarmed `T` is text for the notes.
#[test]
fn clear_context_key_is_t_in_either_case_and_capital_a_approves() {
    let ask = crate::app::actions::PermissionModeKind::Ask;
    for (key, outcome, tabs) in [
        ('t', "abandoned", 2),
        ('T', "abandoned", 2),
        ('a', "approved", 1),
        ('A', "approved", 1),
    ] {
        let mut app = app_in_mode(ask);
        let rx = open_plan_review(&mut app, Some("# Plan"), "");
        press(&mut app, key);
        assert_eq!(app.agents.len(), tabs, "{key}");
        assert_eq!(review_outcome(rx), outcome, "{key}");
    }
    for (key, armed) in [('n', true), ('N', true), ('t', false), ('T', false)] {
        let mut app = app_in_mode(ask);
        let _rx = open_plan_review(&mut app, Some("# Plan"), "");
        app.agents
            .get_mut(&AgentId(0))
            .unwrap()
            .plan_approval_view
            .as_mut()
            .unwrap()
            .shortcuts_armed = armed;
        press(&mut app, key);
        assert_eq!(app.agents.len(), 1, "{key}");
        assert!(
            app.agents[&AgentId(0)].plan_approval_view.is_some(),
            "{key}"
        );
    }
}

/// What these effects send to the first tab's session as a prompt.
fn old_tab_sends(effects: &[Effect]) -> Vec<&str> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::SendPrompt { agent_id, text, .. } if *agent_id == AgentId(0) => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect()
}

/// The user's local queued prompts leave the old tab's queue at once, and their text is in its prompt box in
/// queue order, after the draft from before the review. Nothing is left to run there, and a message sent there later
/// sends only itself. A shell command and a shell-mode draft keep their `!`, scheduled prompts and another window's rows
/// stay queued.
#[test]
fn clear_context_puts_the_old_tabs_queue_back_in_its_prompt_box() {
    use crate::app::agent_view::PromptInputMode;
    for (draft_mode, draft) in [
        (PromptInputMode::Normal, "my draft"),
        (PromptInputMode::Bash, "! my draft"),
    ] {
        let mut app = app_in_mode(crate::app::actions::PermissionModeKind::Ask);
        let _rx = open_plan_review(&mut app, Some("# Plan"), "a note");
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.prompt_input_mode = draft_mode;
        agent.plan_approval_view.as_mut().unwrap().stashed_prompt =
            crate::views::prompt_widget::StashedPrompt::from_submission(
                "my draft".into(),
                vec![],
                vec![],
            );
        agent.session.start_turn(&mut agent.scrollback);
        agent
            .session
            .enqueue_prompt("implement this plan\n\nall of it".into());
        agent.session.enqueue_bash_command("ls".into());
        agent
            .session
            .enqueue_cron_prompt("hourly".into(), "task".into(), "every hour".into());
        let sid = agent.session.session_id.clone().unwrap().0.to_string();
        app.push_optimistic_prompt_echo(&sid, "srv-other", "another window's", "prompt");
        let shared = app.shared_prompt_queue(&sid).cloned().unwrap();
        app.agents.get_mut(&AgentId(0)).unwrap().shared_queue = shared;

        press(&mut app, 't');
        assert!(
            app.agents[&AgentId(1)].session.pending_prompts[0]
                .text
                .text
                .ends_with("a note")
        );
        let old = app.agents.get_mut(&AgentId(0)).unwrap();
        assert_eq!(
            old.prompt.text(),
            format!("{draft}\nimplement this plan\n\nall of it\n! ls")
        );
        assert_eq!(old.prompt_input_mode, PromptInputMode::Normal);
        let left: Vec<_> = old.shared_queue.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(left, ["srv-other"]);
        let left: Vec<_> = old.session.pending_prompts.iter().map(|p| p.kind).collect();
        assert_eq!(left, [crate::app::agent::QueueEntryKind::Cron]);

        old.session.pending_prompts.clear();
        old.shared_queue.clear();
        assert!(old_tab_sends(&dispatch(end_turn(), &mut app)).is_empty());
        app.active_view = ActiveView::Agent(AgentId(0));
        assert!(old_tab_sends(&dispatch(Action::DrainQueue, &mut app)).is_empty());
        let sent = dispatch(Action::SendPrompt("go".into()), &mut app);
        assert_eq!(old_tab_sends(&sent), ["go"]);
    }
}

/// With nothing queued, the old tab keeps its draft, its input mode and its transcript, and the review is
/// answered at once.
#[test]
fn clear_context_with_an_empty_queue_changes_nothing_in_the_old_tab() {
    use crate::app::agent_view::PromptInputMode;
    let mut app = app_in_mode(crate::app::actions::PermissionModeKind::Ask);
    let rx = open_plan_review(&mut app, Some("# Plan"), "");
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.prompt_input_mode = PromptInputMode::Bash;
    agent.plan_approval_view.as_mut().unwrap().stashed_prompt =
        crate::views::prompt_widget::StashedPrompt::from_submission("ls".into(), vec![], vec![]);
    let rows = agent.scrollback.len();
    press(&mut app, 't');
    assert_eq!(review_outcome(rx), "abandoned");
    let old = &app.agents[&AgentId(0)];
    assert_eq!(old.prompt.text(), "ls");
    assert_eq!(old.prompt_input_mode, PromptInputMode::Bash);
    assert_eq!(old.scrollback.len(), rows);
    assert!(!old.session.hook_block_hold);
}

/// A notification from the shell about the first tab's session.
fn from_shell(app: &mut AppView, method: &'static str, mut params: serde_json::Value) {
    let session_id = app.agents[&AgentId(0)].session.session_id.clone().unwrap();
    params["sessionId"] = session_id.0.as_ref().into();
    let raw = serde_json::value::to_raw_value(&params).unwrap();
    let (response_tx, _rx) = tokio::sync::oneshot::channel();
    crate::app::acp_handler::handle(
        fuigo_acp_lib::AcpClientMessage::ExtNotification(fuigo_acp_lib::AcpArgs {
            request: acp::ExtNotification::new(method, std::sync::Arc::from(raw)),
            response_tx,
        }),
        app,
    );
}

/// The shell's queue update: `(id, version, text)` rows and the running prompt.
fn shell_queue(app: &mut AppView, rows: &[(&str, u64, &str)], running: Option<&str>) {
    let entries: Vec<_> = rows
        .iter()
        .map(|(id, version, text)| {
            serde_json::json!({"id": id, "version": version, "kind": "prompt", "text": text})
        })
        .collect();
    let params = serde_json::json!({"entries": entries, "runningPromptId": running});
    from_shell(app, "fuigo/queue/changed", params);
}

/// A queue update that names what the shell took out for a take-back (the only evidence a prompt came back).
fn shell_queue_withdrawing(
    app: &mut AppView,
    rows: &[(&str, u64, &str)],
    running: Option<&str>,
    withdrawn: &[&str],
) {
    let entries: Vec<_> = rows
        .iter()
        .map(|(id, version, text)| {
            serde_json::json!({"id": id, "version": version, "kind": "prompt", "text": text})
        })
        .collect();
    let params = serde_json::json!({"entries": entries, "runningPromptId": running, "withdrawnIds": withdrawn});
    from_shell(app, "fuigo/queue/changed", params);
}

/// The rows these effects ask the shell to take out of its queue.
fn take_backs(effects: &[Effect]) -> Vec<(&str, u64)> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::QueueRemove {
                id,
                expected_version,
                ..
            } => Some((id.as_str(), *expected_version)),
            _ => None,
        })
        .collect()
}

/// Rows the shell holds keep the review open. They are asked back once, go to the draft the review keeps once the
/// shell's update shows them gone, and only then does the key start the plan. A row that ran or was interjected is not in
/// the prompt box, one that comes back changed stays queued and is asked for again, and an echo the shell has not listed
/// yet is not asked for.
#[test]
fn clear_context_keeps_the_review_open_until_the_shell_gave_the_prompts_back() {
    for case in ["removed", "ran", "interjected", "changed", "echo"] {
        let mut app = app_in_mode(crate::app::actions::PermissionModeKind::Ask);
        let mut rx = open_plan_review(&mut app, Some("# Plan"), "");
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.plan_approval_view.as_mut().unwrap().stashed_prompt =
            crate::views::prompt_widget::StashedPrompt::from_submission(
                "my draft".into(),
                vec![],
                vec![],
            );
        agent.session.start_turn(&mut agent.scrollback);
        agent.session.enqueue_prompt("local".into());
        agent.note_self_originated_prompt("mine");
        if case == "echo" {
            agent.optimistic_queue_ids.insert("mine".into());
            let sid = agent.session.session_id.clone().unwrap().0.to_string();
            app.push_optimistic_prompt_echo(&sid, "mine", "implement", "prompt");
            let echo = app.shared_prompt_queue(&sid).cloned().unwrap();
            app.agents.get_mut(&AgentId(0)).unwrap().shared_queue = echo;
            assert!(take_backs(&press(&mut app, 't')).is_empty());
            assert_eq!(app.agents.len(), 1, "{case}");
        }
        let rows = [("other", 0, "another window's"), ("mine", 2, "implement")];
        shell_queue(&mut app, &rows, Some("turn"));

        assert_eq!(take_backs(&press(&mut app, 't')), [("mine", 2)], "{case}");
        assert!(press(&mut app, 't').is_empty(), "{case}: asked once");
        // An update from before the shell got to it changes nothing.
        shell_queue(&mut app, &rows, Some("turn"));
        assert!(press(&mut app, 't').is_empty(), "{case}: asked once");
        match case {
            "ran" => shell_queue(&mut app, &rows[..1], Some("mine")),
            "interjected" => {
                let params = serde_json::json!({"text": "implement", "interjectionId": "mine"});
                from_shell(&mut app, "fuigo/session/interjection", params);
                shell_queue(&mut app, &rows[..1], Some("turn"));
            }
            "changed" => {
                let changed = [rows[0], ("mine", 3, "implement it")];
                shell_queue(&mut app, &changed, Some("turn"));
                assert_eq!(take_backs(&press(&mut app, 't')), [("mine", 3)]);
                shell_queue_withdrawing(&mut app, &rows[..1], Some("turn"), &["mine"]);
            }
            _ => shell_queue_withdrawing(&mut app, &rows[..1], Some("turn"), &["mine"]),
        }
        assert_eq!(app.agents.len(), 1, "{case}: no tab yet");
        assert!(rx.try_recv().is_err(), "{case}: not answered yet");
        let old = &app.agents[&AgentId(0)];
        assert_eq!(old.session.queue_len(), 1, "{case}: the local row waits");
        let draft = match case {
            "ran" | "interjected" => "my draft",
            "changed" => "my draft\nimplement it",
            _ => "my draft\nimplement",
        };
        let review = old.plan_approval_view.as_ref().expect("open");
        assert_eq!(review.stashed_prompt.text, draft, "{case}");

        assert!(take_backs(&press(&mut app, 't')).is_empty(), "{case}");
        assert_eq!(review_outcome(rx), "abandoned", "{case}");
        assert_eq!(app.agents.len(), 2, "{case}");
        let old = &app.agents[&AgentId(0)];
        assert_eq!(old.prompt.text(), format!("{draft}\nlocal"), "{case}");
        let left: Vec<_> = old.shared_queue.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(left, ["other"], "{case}: another window's row stays");
    }
}

/// Approving in this tab while the shell still holds a prompt it was asked to give back: the text goes to the live
/// prompt box when it comes.
#[test]
fn a_prompt_given_back_after_the_review_closed_goes_to_the_prompt_box() {
    let mut app = app_in_mode(crate::app::actions::PermissionModeKind::Ask);
    let _rx = open_plan_review(&mut app, Some("# Plan"), "");
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.session.start_turn(&mut agent.scrollback);
    agent.note_self_originated_prompt("mine");
    shell_queue(&mut app, &[("mine", 0, "implement")], Some("turn"));
    assert_eq!(take_backs(&press(&mut app, 't')).len(), 1);
    press(&mut app, 'a');
    assert!(app.agents[&AgentId(0)].plan_approval_view.is_none());
    shell_queue_withdrawing(&mut app, &[], Some("turn"), &["mine"]);
    shell_queue_withdrawing(&mut app, &[], Some("turn"), &["mine"]);
    assert_eq!(app.agents[&AgentId(0)].prompt.text(), "implement");
    assert_eq!(app.agents.len(), 1);
}

/// The draft and a queued prompt each number their images from 1. Both images stay attached, each to its own
/// placeholder.
#[test]
fn clear_context_keeps_the_images_of_the_draft_and_of_a_queued_prompt() {
    let mut app = app_in_mode(crate::app::actions::PermissionModeKind::Ask);
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    let mut typed = |text: &str, mime: &str| {
        let mut image = crate::app::agent_view::test_fixtures::test_pasted_image();
        image.mime_type = mime.into();
        agent.prompt.set_text(text);
        agent.prompt.set_cursor(text.len());
        agent.prompt.insert_image(image).expect("inserted");
        let stash = agent.prompt.stash();
        agent.prompt.set_text("");
        stash
    };
    let draft = typed("draft ", "image/png");
    let (text, images, chip_elements) = typed("queued ", "image/webp").into_submission();
    let _rx = open_plan_review(&mut app, Some("# Plan"), "");
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.plan_approval_view.as_mut().unwrap().stashed_prompt = draft;
    agent
        .session
        .pending_prompts
        .push_back(crate::app::agent::QueuedPrompt {
            images,
            chip_elements,
            ..crate::app::agent::QueuedPrompt::plain(
                7,
                text,
                crate::app::agent::QueueEntryKind::Prompt,
            )
        });
    press(&mut app, 't');
    let prompt = &mut app.agents.get_mut(&AgentId(0)).unwrap().prompt;
    let text = prompt.text().to_owned();
    let (first, second) = text.split_once('\n').expect("two lines");
    assert_eq!(first.trim_end(), "draft [Image #1]");
    assert_eq!(second.trim_end(), "queued [Image #2]");
    assert!(prompt.unbound_image_placeholders().is_empty());
    let attached: Vec<_> = prompt
        .images
        .iter()
        .map(|image| (image.display_number, image.mime_type.as_str()))
        .collect();
    assert_eq!(attached, [(1, "image/png"), (2, "image/webp")]);
}

/// A plan file that is gone, unreadable or empty keeps the review open and says why; the reviewed text is not
/// sent in its place.
#[test]
fn clear_context_with_no_plan_file_to_read_keeps_the_review_open() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(true);
    for case in ["missing", "empty", "not text"] {
        let mut app = app_in_mode(crate::app::actions::PermissionModeKind::Ask);
        let mut rx = open_plan_review(&mut app, Some("# Reviewed"), "");
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.plan_approval_view.as_mut().unwrap().source =
            crate::views::plan_approval_view::PlanReviewSource::FileBacked;
        let path = agent.plan_file_path().expect("a session has a plan path");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        match case {
            "empty" => std::fs::write(&path, " \n").unwrap(),
            "not text" => std::fs::write(&path, [0xff, 0xfe, 0xfd]).unwrap(),
            _ => assert!(!path.exists()),
        }
        press(&mut app, 't');
        assert_eq!(app.agents.len(), 1, "{case}");
        assert!(rx.try_recv().is_err(), "{case}: not answered");
        let agent = &app.agents[&AgentId(0)];
        assert!(agent.plan_approval_view.is_some(), "{case}");
        let (toast, _) = agent.toast.as_ref().expect("a reason");
        assert!(toast.contains("plan file"), "{case}: {toast}");
    }
}

/// A line comment quotes the text that is sent, and one past the end of a shortened file quotes nothing.
#[test]
fn clear_context_comments_quote_the_plan_that_is_sent() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = mode_save_home(true);
    let mut app = app_in_mode(crate::app::actions::PermissionModeKind::Ask);
    let _rx = open_plan_review(&mut app, Some("# Reviewed\nold two\nold three"), "");
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    let path = agent.plan_file_path().expect("a session has a plan path");
    let review = agent.plan_approval_view.as_mut().unwrap();
    review.source = crate::views::plan_approval_view::PlanReviewSource::FileBacked;
    for (id, line) in [(1, 1), (2, 3)] {
        review
            .comments
            .push(crate::views::plan_approval_view::PlanComment {
                id,
                line_range: line..line + 1,
                text: format!("note {id}"),
            });
    }
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "# Edited\nnew two").unwrap();
    press(&mut app, 't');
    let prompt = &app.agents[&AgentId(1)].session.pending_prompts[0].text.text;
    assert_eq!(prompt.matches("# Edited").count(), 2, "{prompt}");
    assert!(prompt.contains("note 1") && prompt.contains("note 2"));
    assert!(
        !prompt.contains("Reviewed") && !prompt.contains("old three"),
        "{prompt}"
    );
}

/// A mode picked during the review and not confirmed yet is the one the new tab asks for. The new tab stays in
/// Ask, and the old tab's own request is left as it was.
#[test]
fn clear_context_asks_for_the_mode_picked_during_the_review() {
    use crate::app::actions::PermissionModeKind as K;
    for (start, jump) in [(K::Ask, false), (K::Auto, true)] {
        let mut app = app_in_mode(start);
        if jump {
            nudge_jump_to_plan(&mut app);
        }
        let _rx = open_plan_review(&mut app, Some("# Plan"), "");
        dispatch(Action::SetPermissionMode(K::AlwaysApprove), &mut app);
        assert_eq!(tab_mode(&app), "ask", "not confirmed yet");
        press(&mut app, 't');
        assert_eq!(tab_mode(&app), "ask");
        let asked = mode_requests(&new_tab_starts(&mut app));
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].0, "always-approve");
        assert_eq!(asked[0].1.as_deref(), Some("sess-new"));
        assert_eq!(tab_mode(&app), "ask");
        assert_eq!(app.agents[&AgentId(0)].pending_permission_modes.len(), 1);
    }
}

/// R-198 (4), (9): a mode that came from a launch flag goes back to the tab only. The restore runs through the real save
/// path: the session is told and `config.toml` stays byte-identical, for the plain approval and for the new tab.
#[tokio::test]
async fn a_launch_flag_mode_is_restored_on_the_tab_and_never_saved() {
    use crate::app::actions::PermissionModeKind as K;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = mode_save_home(true);
    let config = home.path().join("config.toml");
    const SEED: &str = "# the user's own notes\n[ui]\npermission_mode    =   \"ask\"\n";
    for key in ['a', 't'] {
        let mut app = app_in_mode(K::AlwaysApprove);
        app.permission_mode_from_cli = true;
        nudge_jump_to_plan(&mut app);
        std::fs::write(&config, SEED).expect("seed");
        let (tx, log) = slow_notify_leader();
        app.acp_tx = tx;
        let _rx = open_plan_review(&mut app, Some("# Plan"), "");
        let mut effects = press(&mut app, key);
        if key == 't' {
            effects = new_tab_starts(&mut app);
        }
        assert_eq!(tab_mode(&app), "ask", "{key}");
        run_mode_only(&mut app, effects).await;
        wait_until_told(&log, "always-approve").await;
        assert_eq!(tab_mode(&app), "always-approve", "{key}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), SEED, "{key}");
        assert_eq!(new_tab_flags(&mut app), (false, false), "{key}");
    }
}

/// While the session is told of a tab-only restore, a second tab tightens, the app quits, or a load binds the
/// tab to another session; or it is confirmed. The restore is tab-only when the mode was the plan tab's own (new tab) or
/// came from a launch flag (plain approval and new tab). The file keeps the Ask it holds, which is also the second
/// tab's pick.
#[tokio::test]
async fn a_tab_only_restore_never_writes_the_file() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    for (from, key) in [("own mode", 't'), ("flag", 'a'), ("flag", 't')] {
        for exit in RESTORE_EXITS {
            let case = format!("{from} {key}, {exit}");
            let (saved, tab, window) = restore_through_the_file(from, key, exit).await;
            assert_eq!(window, (false, false), "{case}");
            assert_eq!(saved, RESTORE_SEED, "{case}");
            assert_eq!(tab, restored_tab_mode(exit), "{case}");
        }
    }
}

/// The plan nudge's jump lowered the window default from a saved Always-Approve, and the plain approval or the
/// new tab puts it back. The tab, the window default and the file stay at Ask until it is saved and the session was told;
/// a quit or a load that binds the tab meanwhile leaves them there, and a second tab that tightens keeps the window
/// default and the file there.
#[tokio::test]
async fn a_window_restore_after_the_nudge_is_saved_only_when_confirmed() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    for key in ['a', 't'] {
        for exit in RESTORE_EXITS {
            let case = format!("{key}, {exit}");
            let (saved, tab, window) = restore_through_the_file("window", key, exit).await;
            if exit == "confirmed" {
                let want = RESTORE_SEED.replace("ask", "always-approve");
                assert_eq!(saved, want, "{case}");
                assert_eq!((tab, window), ("always-approve", (true, false)), "{case}");
                continue;
            }
            assert_eq!(saved, RESTORE_SEED, "{case}");
            assert_eq!(window, (false, false), "{case}");
            assert_eq!(tab, restored_tab_mode(exit), "{case}");
        }
    }
}

const RESTORE_SEED: &str = "# the user's own notes\n[ui]\npermission_mode    =   \"ask\"\n";
/// How the tab that left the plan ends. A tightening on another tab moves the window default, not this tab, whose own
/// session was told (`apply_confirmed_loosening`).
fn restored_tab_mode(exit: &str) -> &'static str {
    match exit {
        "confirmed" | "second tab tightens" => "always-approve",
        _ => "ask",
    }
}

const RESTORE_EXITS: [&str; 4] = ["confirmed", "second tab tightens", "quit", "rebound"];

/// Leave a plan with `key` through the real save path and `config.toml`, and let `exit` happen while the session is being
/// told of the mode from before the plan. Returns the file, the mode of the tab that left the plan and the window default.
async fn restore_through_the_file(
    from: &str,
    key: char,
    exit: &str,
) -> (String, &'static str, (bool, bool)) {
    use crate::app::actions::PermissionModeKind as K;
    let home = mode_save_home(true);
    let config = home.path().join("config.toml");
    let mut app = app_in_mode(if from == "own mode" {
        K::Ask
    } else {
        K::AlwaysApprove
    });
    if from == "own mode" {
        app.agents.get_mut(&AgentId(0)).unwrap().session.yolo_mode = true;
    } else {
        app.permission_mode_from_cli = from == "flag";
        nudge_jump_to_plan(&mut app);
    }
    std::fs::write(&config, RESTORE_SEED).expect("seed");
    let (tx, log) = slow_notify_leader();
    app.acp_tx = tx;
    let _rx = open_plan_review(&mut app, Some("# Plan"), "");
    let mut effects = press(&mut app, key);
    if key == 't' {
        effects = new_tab_starts(&mut app);
    }
    effects.retain(|e| matches!(e, Effect::PersistPermissionMode { .. }));
    let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tasks = tokio::task::JoinSet::new();
    crate::app::event_loop::process_effects(effects, &mut tasks, &mut app, &progress_tx);
    wait_until_told(&log, "always-approve").await;
    assert_eq!(tab_mode(&app), "ask", "not confirmed yet");
    assert_eq!(new_tab_flags(&mut app), (false, false), "not confirmed yet");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), RESTORE_SEED);
    let ActiveView::Agent(tab) = app.active_view else {
        panic!("an agent is in view")
    };
    match exit {
        "second tab tightens" => {
            dispatch(Action::NewSession, &mut app);
            let tighten = dispatch(Action::SetPermissionMode(K::Ask), &mut app);
            run_mode_only(&mut app, tighten).await;
        }
        "rebound" => resume_into(&mut app, tab, "sess-r198-loaded"),
        "quit" => {
            let more = dispatch(Action::Quit, &mut app);
            crate::app::event_loop::settle_started_mode_saves(&mut tasks, &mut app).await;
            tasks.shutdown().await;
            run_mode_only(&mut app, more).await;
        }
        _ => {}
    }
    while let Some(joined) = tasks.join_next().await {
        let more = dispatch(Action::TaskComplete(joined.expect("task")), &mut app);
        run_mode_only(&mut app, more).await;
    }
    let saved = std::fs::read_to_string(&config).expect("config");
    let window = new_tab_flags(&mut app);
    app.active_view = ActiveView::Agent(tab);
    (saved, tab_mode(&app), window)
}

/// `--permission-mode plan` still armed (the reviewing session was loaded) does not put the implementing tab
/// into plan mode.
#[test]
fn clear_context_tab_does_not_inherit_an_armed_launch_plan_mode() {
    let mut app = app_in_mode(crate::app::actions::PermissionModeKind::Ask);
    app.launch_plan_mode = true;
    let _rx = open_plan_review(&mut app, Some("# Plan"), "");
    press(&mut app, 't');
    let effects = new_tab_starts(&mut app);
    assert_ne!(app.agents[&AgentId(1)].plan_mode_pending, Some(true));
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::SetSessionMode { .. })),
        "no plan mode is pushed"
    );
}

/// [`shell_queue`] with nothing queued, from a shell that says which prompts it took out.
fn shell_emptied(app: &mut AppView, running: &str, combined: Option<&[&str]>, withdrawn: &[&str]) {
    let params = serde_json::json!({
        "entries": [], "runningPromptId": running, "runningText": "x", "runningCombinedTexts": combined,
        "withdrawnIds": withdrawn,
    });
    from_shell(app, "fuigo/queue/changed", params);
}

fn history_has(app: &AppView, text: &str) -> bool {
    let scrollback = &app.agents[&AgentId(0)].scrollback;
    (0..scrollback.len()).any(|i| {
        let entry = scrollback.get(i).unwrap();
        matches!(&entry.block, crate::scrollback::RenderBlock::System(b) if b.text.contains(text))
    })
}

/// What became of a prompt that was asked back is taken from what the shell says, never from its absence: it is in
/// the prompt box if the shell took it out, and not if it ran, alone or combined. When nobody can tell, its text stays in the
/// history. An older shell only lists what is queued.
#[test]
fn a_prompt_that_was_asked_back_runs_or_comes_back_never_both() {
    // (case, whether it comes back, whether it is kept in the history)
    let cases = [
        ("withdrawn", true, false),
        ("withdrawn, then another starts", true, false),
        ("ran", false, false),
        ("combined", false, true),
        ("gone", false, true),
        ("old shell: gone", false, true),
        ("old shell: combined", false, true),
    ];
    for (case, back, kept) in cases {
        let mut app = test_app_with_agent();
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.session.start_turn(&mut agent.scrollback);
        agent.set_active_pane(crate::app::agent_view::AgentPane::Prompt, true);
        agent.note_self_originated_prompt("mine");
        shell_queue(&mut app, &[("mine", 2, "implement")], Some("turn"));
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.take_back_last_queued().expect("asked back");
        assert_eq!(agent.queue_take_backs.len(), 1);
        match case {
            "withdrawn" => shell_emptied(&mut app, "turn", None, &["mine"]),
            "withdrawn, then another starts" => {
                shell_emptied(&mut app, "other", Some(&["implement", "more"]), &["mine"])
            }
            "ran" => shell_emptied(&mut app, "mine", None, &[]),
            "combined" => shell_emptied(&mut app, "first", Some(&["one", "implement"]), &[]),
            "gone" => shell_emptied(&mut app, "turn", None, &[]),
            "old shell: gone" => shell_queue(&mut app, &[], Some("turn")),
            _ => from_shell(
                &mut app,
                "fuigo/queue/changed",
                serde_json::json!({"entries": [], "runningPromptId": "first", "runningText": "x",
                    "runningCombinedTexts": ["one", "implement"]}),
            ),
        }
        // Later updates change nothing.
        shell_emptied(&mut app, "turn", None, &["mine"]);
        let agent = &app.agents[&AgentId(0)];
        assert!(agent.queue_take_backs.is_empty(), "{case}");
        let want = if back { "implement" } else { "" };
        assert_eq!(agent.prompt.text(), want, "{case}");
        assert_eq!(history_has(&app, "implement"), kept, "{case}");
    }
}

/// A prompt is known by its queue id, never by its words. One that says the same as a segment of the prompt
/// that is running stays asked for until the shell says it was taken out, and then comes back.
#[test]
fn a_queued_prompt_with_the_words_of_a_running_one_is_still_taken_back() {
    let mut app = test_app_with_agent();
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.session.start_turn(&mut agent.scrollback);
    agent.set_active_pane(crate::app::agent_view::AgentPane::Prompt, true);
    agent.note_self_originated_prompt("b");
    let update = |entries: serde_json::Value, withdrawn: &[&str]| {
        serde_json::json!({"entries": entries, "runningPromptId": "first", "runningText": "x",
            "runningCombinedTexts": ["one", "continue"], "withdrawnIds": withdrawn})
    };
    let queued =
        serde_json::json!([{"id": "b", "version": 2, "kind": "prompt", "text": "continue"}]);
    from_shell(&mut app, "fuigo/queue/changed", update(queued.clone(), &[]));
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.take_back_last_queued().expect("asked back");
    from_shell(&mut app, "fuigo/queue/changed", update(queued, &[]));
    let agent = &app.agents[&AgentId(0)];
    assert_eq!(agent.queue_take_backs.len(), 1, "still asked for");
    from_shell(
        &mut app,
        "fuigo/queue/changed",
        update(serde_json::json!([]), &["b"]),
    );
    let agent = &app.agents[&AgentId(0)];
    assert!(agent.queue_take_backs.is_empty());
    assert_eq!(agent.prompt.text(), "continue");
}

/// A shell that does not say which prompts it took out never has one put back by the tab: a prompt that
/// vanished may have run (another client sent it into a goal), so its text stays in the history.
#[test]
fn an_older_shell_never_gets_a_prompt_put_back_without_a_withdrawal() {
    let mut app = test_app_with_agent();
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.session.start_turn(&mut agent.scrollback);
    agent.set_active_pane(crate::app::agent_view::AgentPane::Prompt, true);
    agent.note_self_originated_prompt("b");
    shell_queue(&mut app, &[("b", 2, "implement")], Some("turn"));
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.take_back_last_queued().expect("asked back");
    shell_queue(&mut app, &[], Some("turn"));
    let agent = &app.agents[&AgentId(0)];
    assert_eq!(agent.prompt.text(), "");
    assert!(history_has(&app, "implement"));
}

/// The connection is lost after a row was asked back. When the replay ends the tab asks again by itself, and the
/// shell's answer settles it. What ran during the replay, seen in it or live, does not come back.
#[test]
fn a_reconnect_neither_loses_nor_doubles_a_prompt_that_was_asked_back() {
    let cases = [
        ("withdrawn", true, false),
        ("ran, in the replay", false, false),
        ("started during the replay", false, false),
        ("combined during the replay", false, true),
        ("gone", false, true),
        ("old shell: gone", false, true),
        ("still queued", true, false),
    ];
    for (case, back, kept) in cases {
        let mut app = app_in_mode(crate::app::actions::PermissionModeKind::Ask);
        let _rx = open_plan_review(&mut app, Some("# Plan"), "");
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.session.start_turn(&mut agent.scrollback);
        agent.note_self_originated_prompt("mine");
        let row = [("mine", 2, "implement")];
        shell_queue(&mut app, &row, Some("turn"));
        assert_eq!(take_backs(&press(&mut app, 't')), [("mine", 2)], "{case}");

        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.begin_session_reload(7);
        match case {
            "ran, in the replay" => {
                let sid = agent.session.session_id.clone().unwrap();
                let note = acp::SessionNotification::new(
                    sid,
                    acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(
                        "implement".into(),
                    )),
                )
                .meta(
                    serde_json::json!({"promptId": "mine", "isReplay": true})
                        .as_object()
                        .cloned(),
                );
                let (response_tx, _rx) = tokio::sync::oneshot::channel();
                crate::app::acp_handler::handle(
                    fuigo_acp_lib::AcpClientMessage::SessionNotification(fuigo_acp_lib::AcpArgs {
                        request: note,
                        response_tx,
                    }),
                    &mut app,
                );
            }
            "started during the replay" => shell_queue(&mut app, &[], Some("mine")),
            "combined during the replay" => {
                shell_emptied(&mut app, "first", Some(&["one", "implement"]), &[])
            }
            // An update in the middle of the replay settles nothing: what ran is not known yet.
            _ => shell_queue(&mut app, &[], Some("turn")),
        }
        let held = |app: &AppView| {
            let review = app.agents[&AgentId(0)].plan_approval_view.as_ref();
            review.expect("open").stashed_prompt.text.clone()
        };
        assert_eq!(held(&app), "", "{case}");
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.finalize_reload_and_maybe_adopt(7, true, None);
        let asks = std::mem::take(&mut agent.pending_effects);
        if matches!(
            case,
            "withdrawn"
                | "gone"
                | "old shell: gone"
                | "still queued"
                | "combined during the replay"
        ) {
            // A prompt is known by its id alone, so a combined run (text) settles nothing: it is asked again.
            assert_eq!(take_backs(&asks), [("mine", 2)], "{case}: asked again");
        } else {
            assert!(take_backs(&asks).is_empty(), "{case}: settled");
        }
        match case {
            "withdrawn" => shell_emptied(&mut app, "turn", None, &["mine"]),
            "still queued" => {
                shell_queue(&mut app, &row, Some("turn"));
                assert!(take_backs(&press(&mut app, 't')).is_empty(), "asked once");
                shell_emptied(&mut app, "turn", None, &["mine"]);
            }
            "old shell: gone" => shell_queue(&mut app, &[], Some("turn")),
            _ => shell_emptied(&mut app, "turn", None, &[]),
        }
        let agent = &app.agents[&AgentId(0)];
        assert!(agent.queue_take_backs.is_empty(), "{case}");
        assert!(!agent.queue_take_backs_reconnected, "{case}");
        let want = if back { "implement" } else { "" };
        assert_eq!(held(&app), want, "{case}");
        assert_eq!(history_has(&app, "implement"), kept, "{case}");
    }
}

/// A queued prompt with images stays queued, because the shell's queue gives back only its text; and a tab that moves
/// to another session does not take back what it asked of the old one.
#[test]
fn a_prompt_with_images_or_of_another_session_is_not_taken_back() {
    let mut app = test_app_with_agent();
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.session.start_turn(&mut agent.scrollback);
    agent.set_active_pane(crate::app::agent_view::AgentPane::Prompt, true);
    agent.note_self_originated_prompt("mine");
    shell_queue(&mut app, &[("mine", 2, "see [Image #1]")], Some("turn"));
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    assert!(agent.take_back_last_queued().is_none());

    shell_queue(&mut app, &[("mine", 3, "implement")], Some("turn"));
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.take_back_last_queued().expect("asked back");
    agent.bind_session_id(acp::SessionId::new(std::sync::Arc::from("forked")));
    assert!(agent.queue_take_backs.is_empty());
    assert_eq!(agent.prompt.text(), "");
    assert!(history_has(&app, "implement"), "its text is not lost");
}

#[test]
fn failed_start_keeps_each_tabs_draft_images() {
    let prompt = |name: &str| {
        let mut image = crate::prompt_images::from_clipboard_data(&crate::clipboard::ImageData {
            data: name.as_bytes().to_vec(),
            mime_type: "image/png".to_string(),
        });
        image.display_number = 1;
        crate::views::prompt_widget::StashedPrompt::from_submission(
            format!("{name} [Image #1]"),
            vec![image],
            vec![],
        )
    };
    let mut app = test_app_with_agent();
    app.agents
        .get_mut(&AgentId(0))
        .unwrap()
        .prompt
        .restore(prompt("old"));
    let (id, _) = crate::app::dispatch::session::lifecycle::dispatch_new_session_inner_with_id(
        &mut app, None, false,
    );
    let new = app.agents.get_mut(&id).unwrap();
    new.prompt.restore(prompt("new"));
    dispatch(
        Action::TaskComplete(TaskResult::SessionFailed {
            agent_id: id,
            error: "No space left on device".into(),
        }),
        &mut app,
    );
    for (id, name) in [(AgentId(0), "old"), (id, "new")] {
        let prompt = &app.agents[&id].prompt;
        assert_eq!(prompt.text(), format!("{name} [Image #1]"));
        assert_eq!(prompt.images.len(), 1);
        assert_eq!(prompt.images[0].display_number, 1);
        assert_eq!(
            prompt.images[0].encoded_bytes.as_deref(),
            Some(name.as_bytes())
        );
    }
}

/// W-TUI-121: a queued prompt the shell holds is asked back by Esc, once. an update that does not name it as withdrawn
/// puts nothing in the composer.
#[test]
fn esc_asks_the_shell_for_the_last_queued_prompt() {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    let mut app = test_app_with_agent();
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.session.start_turn(&mut agent.scrollback);
    agent.set_active_pane(crate::app::agent_view::AgentPane::Prompt, true);
    agent.note_self_originated_prompt("mine");
    let rows = [("mine", 2, "implement"), ("other", 0, "another window's")];
    shell_queue(&mut app, &rows, Some("turn"));
    let esc = |app: &mut AppView| {
        app.agents.get_mut(&AgentId(0)).unwrap().handle_input(
            &Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            &crate::actions::ActionRegistry::defaults(),
        )
    };
    use crate::app::app_view::InputOutcome;
    match esc(&mut app) {
        InputOutcome::Action(Action::QueueRemoveShared {
            id,
            expected_version,
        }) => assert_eq!((id.as_str(), expected_version), ("mine", 2)),
        other => panic!("{other:?}"),
    }
    assert!(matches!(esc(&mut app), InputOutcome::Changed), "asked once");
    // Without the shell's withdrawnIds (an older shell) nothing is restored by guessing; the text stays in history.
    shell_queue(&mut app, &rows[1..], Some("turn"));
    assert_eq!(app.agents[&AgentId(0)].prompt.text(), "");
    assert!(history_has(&app, "implement"), "its text is not lost");
}
