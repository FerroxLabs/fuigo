#![cfg_attr(rustfmt, rustfmt::skip)]
    use super::*;

    #[test]
    fn voice_kill_switch_clears_pending_spawn() {
        // A `/voice` queued a lazy spawn; then the remote flag turns off
        // The teardown must drop the queued spawn so the event loop won't consume it and show a misleading "could not start" toast
        let mut app = make_app_with_agent("sess-1");
        app.voice_mode_enabled = true;
        app.voice_ui_active = true;
        app.voice_state = crate::app::app_view::VoiceState::ColdStart {
            hold: false,
            target: crate::app::app_view::VoiceTarget::DashboardDispatch,
            submit_snapshot: None,
        };

        let affected = handle_ext_notification(&voice_settings_update(false), &mut app);

        assert!(affected);
        assert!(!app.voice_mode_enabled);
        assert!(
            !app.voice_ui_active,
            "remote kill switch disarms voice mode"
        );
        assert!(
            !app.voice_state.pending_cold_start(),
            "queued lazy spawn must be dropped"
        );
    }

    #[test]
    fn settings_api_key_keeps_voice_despite_remote_false() {
        // Remote false alone must not disable an already API-key session.
        let mut app = make_app_with_agent("sess-api-key");
        app.is_api_key_auth = true;
        app.apply_voice_mode_enabled(true);
        app.voice_ui_active = true;
        assert!(handle_ext_notification(
            &voice_settings_update(false),
            &mut app
        ));
        assert!(app.voice_mode_enabled);
        assert!(app.voice_ui_active);

        // Same update can stamp API Key while remote settings sends voice false.
        let mut app = make_app_with_agent("sess-combined");
        let notif = acp::ExtNotification::new(
            "fuigo/settings/update",
            std::sync::Arc::from(
                serde_json::value::to_raw_value(&serde_json::json!({
                    "voice_mode_enabled": false,
                    "subscription_tier_display": "API Key"
                }))
                .unwrap(),
            ),
        );
        assert!(handle_ext_notification(&notif, &mut app));
        assert!(app.is_api_key_auth);
        assert!(app.voice_mode_enabled);
        assert!(app.tier_restricted_commands.is_empty());
    }

    #[test]
    fn settings_non_api_key_tier_clears_stale_api_key_flag() {
        let mut app = make_app_with_agent("sess-stale-key");
        assert!(handle_ext_notification(
            &tier_settings_update("API Key"),
            &mut app
        ));
        assert!(app.is_api_key_auth);
        assert!(!app.usage_visible);
        assert!(app.tier_restricted_commands.is_empty());
        assert!(app.voice_mode_enabled);

        // Later personal Free stamp must not keep API-key bypass or force-on voice.
        assert!(handle_ext_notification(
            &tier_settings_update("Free"),
            &mut app
        ));
        assert!(!app.is_api_key_auth);
        assert!(app.usage_visible);
        assert!(!app.tier_restricted_commands.is_empty());
        assert!(!app.voice_mode_enabled);

        // Paid tier after API Key must not force voice off (omit voice field).
        let mut app = make_app_with_agent("sess-paid-keep-voice");
        assert!(handle_ext_notification(
            &tier_settings_update("API Key"),
            &mut app
        ));
        assert!(app.voice_mode_enabled);
        assert!(handle_ext_notification(
            &tier_settings_update("SuperGrok"),
            &mut app
        ));
        assert!(!app.is_api_key_auth);
        assert!(app.voice_mode_enabled);
        assert!(app.tier_restricted_commands.is_empty());
    }

    #[test]
    fn voice_remote_true_re_enables_after_kill_switch() {
        let mut app = make_app_with_agent("sess-1");
        app.apply_voice_mode_enabled(false);
        assert!(!app.voice_mode_enabled);

        let affected = handle_ext_notification(&voice_settings_update(true), &mut app);

        assert!(affected);
        assert!(
            app.voice_mode_enabled,
            "remote true lifts the kill switch (env unset)"
        );
    }

    #[test]
    fn voice_settings_update_omitted_leaves_gate_unchanged() {
        // Unrelated settings push must not flip the gate (default-on stays on; kill-switch stays off until an explicit true/false)
        let mut app = make_app_with_agent("sess-1");
        app.apply_voice_mode_enabled(true);
        let omit = acp::ExtNotification::new(
            "fuigo/settings/update",
            std::sync::Arc::from(
                serde_json::value::to_raw_value(&serde_json::json!({ "sharing_enabled": true }))
                    .unwrap(),
            ),
        );
        let _ = handle_ext_notification(&omit, &mut app);
        assert!(app.voice_mode_enabled);

        app.apply_voice_mode_enabled(false);
        let _ = handle_ext_notification(&omit, &mut app);
        assert!(!app.voice_mode_enabled);
    }

    /// Build an `fuigo/settings/update` carrying only the scheduler flag.
    fn scheduler_background_loops_update(value: bool) -> acp::ExtNotification {
        acp::ExtNotification::new(
            "fuigo/settings/update",
            std::sync::Arc::from(
                serde_json::value::to_raw_value(&serde_json::json!({
                    "scheduler_background_loops": value
                }))
                .unwrap(),
            ),
        )
    }

    /// Drain the `/loop` instruction the pager actually stored for a session.
    fn loop_instruction(app: &mut AppView, args: &str) -> String {
        use crate::app::actions::Action;

        // `/loop` is `required_tools()`-gated and the registry fails closed until the toolset is advertised, so a bare test agent never reaches the command
        if let Some(agent) = app.agents.get_mut(&AgentId(0)) {
            agent
                .prompt
                .slash_controller
                .registry_mut()
                .set_available_tools(
                    [fuigo_tools::implementations::fuigo_build::SCHEDULER_CREATE_TOOL_NAME]
                        .into_iter()
                        .map(str::to_string)
                        .collect(),
                );
        }
        let effects =
            crate::app::dispatch::dispatch(Action::SendPrompt(format!("/loop {args}")), app);
        let blocks = effects
            .iter()
            .find_map(|e| match e {
                Effect::SendPromptBlocks { blocks, .. } => Some(blocks),
                _ => None,
            })
            .expect("/loop must enqueue an instruction and drain it");
        match &blocks[0] {
            acp::ContentBlock::Text(text) => text.text.clone(),
            other => panic!("expected a text prompt block, got {other:?}"),
        }
    }

    /// `/loop`'s wording must describe THIS session's fires.
    /// The shell pins the fire mode when a session's actor spawns.
    /// A mid-session settings push carrying the opposite value must not change the instruction.
    /// Describing detached fires as in-session drops the self-contained state those fires need.
    #[test]
    fn loop_fire_mode_follows_session_not_later_settings_push() {
        use crate::app::actions::{Action, TaskResult};
        use fuigo_tools::implementations::fuigo_build::{
            LoopFireMode, loop_schedule_instruction,
        };

        let mut app = make_app_with_agent("sess-loop");
        // Seed says detached; only the session's own answer can produce the in-session wording asserted below
        app.scheduler_background_loops_seed = true;
        crate::app::dispatch::dispatch(
            Action::TaskComplete(TaskResult::SessionCreated {
                agent_id: AgentId(0),
                session_id: acp::SessionId::new("sess-loop"),
                models: None,
                scheduler_background_loops: Some(false),
            }),
            &mut app,
        );

        assert!(handle_ext_notification(
            &scheduler_background_loops_update(true),
            &mut app
        ));

        assert_eq!(
            loop_instruction(&mut app, "5m check ci"),
            loop_schedule_instruction("5m check ci", LoopFireMode::InSession),
            "a pushed flip must not re-describe fires this session already pinned"
        );
    }

    /// The value is session-scoped, not frozen for the process: resuming a session adopts the mode that resume's spawn pinned.
    #[test]
    fn loop_fire_mode_adopts_the_loaded_session_value() {
        use crate::app::actions::{Action, TaskResult};
        use fuigo_tools::implementations::fuigo_build::{
            LoopFireMode, loop_schedule_instruction,
        };

        let mut app = make_app_with_agent("sess-loop-load");
        // Opposite of both the seed and the pre-resume value, so only the load response can produce the detached wording asserted below
        app.scheduler_background_loops_seed = false;
        crate::app::dispatch::dispatch(
            Action::TaskComplete(TaskResult::SessionCreated {
                agent_id: AgentId(0),
                session_id: acp::SessionId::new("sess-loop-load"),
                models: None,
                scheduler_background_loops: Some(false),
            }),
            &mut app,
        );
        crate::app::dispatch::dispatch(
            Action::TaskComplete(TaskResult::SessionLoaded {
                restored_permission_mode: None,
                plan_review_restoring: false,
                attempt: 0,
                agent_id: AgentId(0),
                session_id: acp::SessionId::new("sess-loop-load"),
                models: None,
                code_restored: false,
                restore_summary: None,
                restore_degree: None,
                running_prompt_id: None,
                scheduler_background_loops: Some(true),
            }),
            &mut app,
        );

        assert_eq!(
            loop_instruction(&mut app, "5m check ci"),
            loop_schedule_instruction("5m check ci", LoopFireMode::Detached),
            "resume must adopt the value its own spawn pinned"
        );
    }

    #[test]
    fn settings_update_clearing_group_tool_verbs_reverts_to_default() {
        // Expected values come from the same chain the handler resolves, so the test holds regardless of host config/env
        // A local `[ui]` or env override legitimately beats the remote tier on both legs
        let requirements = fuigo_shell::config::load_merged_requirements();
        let user_config = fuigo_shell::config::load_from_disk().ok();
        let managed_config = fuigo_shell::config::load_managed_config().ok();
        let resolve = |remote_val: Option<bool>| {
            let remote = fuigo_shell::util::config::RemoteSettings {
                group_tool_verbs: remote_val,
                ..Default::default()
            };
            fuigo_shell::util::config::resolve_group_tool_verbs(
                requirements.as_ref(),
                user_config.as_ref(),
                managed_config.as_ref(),
                Some(&remote),
            )
            .value
        };
        let expect_on = resolve(Some(true));
        let expect_cleared = resolve(None);
        let mut app = make_app_with_agent("sess-1");

        // Remote enable arrives (redundant with the on-default, still latched).
        assert!(handle_ext_notification(
            &group_tool_verbs_settings_update(Some(true)),
            &mut app
        ));
        assert_eq!(
            crate::appearance::cache::load_group_tool_verbs(),
            expect_on,
            "remote Some(true) must re-resolve into the cache"
        );

        // remote settings clears the remote tier (an absent field parses as None)
        // Seed the cache opposite to the expected outcome (the latched remote enable) so only a real re-resolve can pass
        // The update must revert it to the local/default resolution instead of skipping the field
        // An old payload without the field takes this same path
        crate::appearance::cache::set_group_tool_verbs(!expect_cleared);
        assert!(handle_ext_notification(
            &group_tool_verbs_settings_update(None),
            &mut app
        ));
        assert_eq!(
            crate::appearance::cache::load_group_tool_verbs(),
            expect_cleared,
            "cleared remote tier must re-resolve the full chain, not stay latched"
        );
        // Restore default (on) for other tests that share the process cache.
        crate::appearance::cache::set_group_tool_verbs(true);
    }

    #[test]
    fn settings_update_clearing_collapsed_edit_blocks_reverts_to_default() {
        // Expected values come from the same chain the handler resolves, so the test holds regardless of host config/env
        // A local `[ui]` or env override legitimately beats the remote tier on both legs
        let requirements = fuigo_shell::config::load_merged_requirements();
        let user_config = fuigo_shell::config::load_from_disk().ok();
        let managed_config = fuigo_shell::config::load_managed_config().ok();
        let resolve = |remote_val: Option<bool>| {
            let remote = fuigo_shell::util::config::RemoteSettings {
                collapsed_edit_blocks: remote_val,
                ..Default::default()
            };
            fuigo_shell::util::config::resolve_collapsed_edit_blocks(
                requirements.as_ref(),
                user_config.as_ref(),
                managed_config.as_ref(),
                Some(&remote),
            )
            .value
        };
        let expect_on = resolve(Some(true));
        let expect_cleared = resolve(None);
        let mut app = make_app_with_agent("sess-1");

        // remote settings enable arrives (the team rollout path).
        assert!(handle_ext_notification(
            &collapsed_edit_blocks_settings_update(Some(true)),
            &mut app
        ));
        assert_eq!(
            crate::appearance::cache::load_collapsed_edit_blocks(),
            expect_on,
            "remote Some(true) must re-resolve into the cache"
        );

        // remote settings clears the remote tier (an absent field parses as None)
        // Seed the cache opposite to the expected outcome (the latched remote enable) so only a real re-resolve can pass
        // The update must revert it to the local/default resolution instead of skipping the field
        // An old payload without the field takes this same path
        crate::appearance::cache::set_collapsed_edit_blocks(!expect_cleared);
        assert!(handle_ext_notification(
            &collapsed_edit_blocks_settings_update(None),
            &mut app
        ));
        assert_eq!(
            crate::appearance::cache::load_collapsed_edit_blocks(),
            expect_cleared,
            "cleared remote tier must re-resolve the full chain, not stay latched"
        );
        // Restore default (off) for other tests that share the process cache.
        crate::appearance::cache::set_collapsed_edit_blocks(false);
    }

    /// A remote collapsed_edit_blocks flip re-folds Edit rows still on their default display mode in the live transcript.
    /// The settings toggle applies the same policy via `apply_collapsed_edit_blocks_flip`.
    #[test]
    fn settings_update_collapsed_edit_blocks_flip_refolds_live_edits() {
        use crate::scrollback::types::DisplayMode;

        crate::appearance::cache::set_collapsed_edit_blocks(false);
        let mut app = make_app_with_agent("sess-1");
        let id = {
            let sb = &mut app.agents.get_mut(&AgentId(0)).unwrap().scrollback;
            sb.push_block(crate::scrollback::block::RenderBlock::ToolCall(
                crate::scrollback::blocks::tool::ToolCallBlock::Edit(
                    crate::scrollback::blocks::tool::EditToolCallBlock::new("f.rs", vec![]),
                ),
            ))
        };
        assert_eq!(
            app.agents[&AgentId(0)].scrollback.get_by_id(id).unwrap().display_mode,
            DisplayMode::Expanded,
            "flag off materializes expanded"
        );

        assert!(handle_ext_notification(
            &collapsed_edit_blocks_settings_update(Some(true)),
            &mut app
        ));
        if !crate::appearance::cache::load_collapsed_edit_blocks() {
            // A host-level env/config override outranked the remote value, so no real flip occurred and the re-fold didn't run
            // Nothing to assert on this machine (CI runs with clean layers)
            return;
        }
        assert_eq!(
            app.agents[&AgentId(0)].scrollback.get_by_id(id).unwrap().display_mode,
            DisplayMode::Collapsed,
            "remote enable must collapse the on-default Edit row"
        );
        // Restore default (off) for other tests that share the process cache.
        crate::appearance::cache::set_collapsed_edit_blocks(false);
    }

    /// The live-refresh flip mirrors `set_group_tool_verbs_inner`'s cleanup of stale group expansions.
    /// A previously expanded verb slot must not survive a remote flip as an expanded header.
    #[test]
    fn settings_update_flip_resets_stale_group_expansion() {
        crate::appearance::cache::set_group_tool_verbs(true);
        let mut app = make_app_with_agent("sess-1");
        {
            let sb = &mut app.agents.get_mut(&AgentId(0)).unwrap().scrollback;
            for i in 0..3 {
                sb.push_block(crate::scrollback::block::RenderBlock::read(
                    format!("f{i}.rs"),
                    None,
                ));
            }
            sb.prepare_layout(80, 40);
            sb.set_selected(Some(0));
            assert!(sb.toggle_group_expansion());
            sb.prepare_layout(80, 40);
            let info = sb.get_cached_entry_layouts().unwrap()[0];
            assert!(info.group_collapse_header, "expanded verb slot armed");
        }

        assert!(handle_ext_notification(
            &group_tool_verbs_settings_update(Some(false)),
            &mut app
        ));
        if crate::appearance::cache::load_group_tool_verbs() {
            // A host-level env/config override outranked the remote value, so no real flip occurred and the cleanup path didn't run
            // Nothing to assert on this machine (CI runs with clean layers)
            return;
        }
        let sb = &mut app.agents.get_mut(&AgentId(0)).unwrap().scrollback;
        sb.prepare_layout(80, 40);
        let info = sb.get_cached_entry_layouts().unwrap()[0];
        assert!(
            !info.group_collapse_header,
            "remote flip must drop the stale expansion"
        );
        assert!(
            sb.get_cached_entry_height(1).unwrap_or(0) > 0,
            "rows render individually after the flip"
        );
    }

    #[test]
    fn auto_gate_killswitch_clears_all_agents_regardless_of_active_mirror() {
        // Two agents both in auto; the active tab's global mirror reads "ask" (a tab switch or Shift+Tab re-anchored it away from auto)
        // A mid-session gate kill-switch (`auto_permission_mode_enabled=false`) must clear the per-session auto flag on BOTH agents
        // The old code gated this fan-out on `current_ui.permission_mode == "auto"`, so it skipped background agents
        // The stale `auto_mode` left behind let `switch_to_agent` re-anchor back to "auto" on return
        let mut app = make_app_two_agents();
        app.auto_mode_gate = true;
        for agent in app.agents.values_mut() {
            agent.session.auto_mode = true;
        }
        // Active tab's mirror is NOT "auto", the old bug's skip condition
        app.current_ui.permission_mode = Some("ask".into());

        let killswitch = acp::ExtNotification::new(
            "fuigo/settings/update",
            serde_json::value::to_raw_value(
                &serde_json::json!({ "auto_permission_mode_enabled": false }),
            )
            .unwrap()
            .into(),
        );
        let _ = handle_ext_notification(&killswitch, &mut app);

        assert!(!app.auto_mode_gate, "gate must be off after kill-switch");
        for (id, agent) in &app.agents {
            assert!(
                !agent.session.auto_mode,
                "agent {id:?} auto_mode must be cleared by the kill-switch"
            );
        }
    }

    #[test]
    fn auto_gate_killswitch_notifies_agents_to_leave_auto() {
        // The kill-switch must tell live sessions to leave Auto, else the agent keeps classifier-approving while the UI shows "Ask"
        // The notification is CLIENT-scoped, so exactly ONE fires regardless of how many tabs were in auto
        // It omits `yolo_mode` so a sibling always-approve tab is preserved
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = AppView::new(
            tx,
            ModelState::default(),
            Vec::new(),
            crate::render::draw::EscapeWriter::disconnected(),
        );
        // Two auto agents and one always-approve sibling, all with live sessions
        app.agents.insert(AgentId(0), make_agent(Some("sess-0")));
        app.agents.insert(AgentId(1), make_agent(Some("sess-1")));
        app.agents.insert(AgentId(2), make_agent(Some("sess-yolo")));
        app.auto_mode_gate = true;
        app.agents.get_mut(&AgentId(0)).unwrap().session.auto_mode = true;
        app.agents.get_mut(&AgentId(1)).unwrap().session.auto_mode = true;
        app.agents.get_mut(&AgentId(2)).unwrap().session.yolo_mode = true;

        let killswitch = acp::ExtNotification::new(
            "fuigo/settings/update",
            serde_json::value::to_raw_value(
                &serde_json::json!({ "auto_permission_mode_enabled": false }),
            )
            .unwrap()
            .into(),
        );
        let _ = handle_ext_notification(&killswitch, &mut app);

        assert!(!app.auto_mode_gate, "gate must be off after kill-switch");
        // Sibling always-approve is untouched: the kill-switch clears only auto
        assert!(
            app.agents[&AgentId(2)].session.is_yolo(),
            "sibling always-approve must stay yolo after the auto kill-switch"
        );

        let mut leave_auto_notifs = 0;
        while let Ok(msg) = rx.try_recv() {
            if let fuigo_acp_lib::AcpAgentMessage::ExtNotification(args) = msg {
                if args.request.method.as_ref() != "fuigo/yolo_mode_changed" {
                    continue;
                }
                let params: serde_json::Value =
                    serde_json::from_str(args.request.params.get()).unwrap();
                assert_eq!(params["auto_mode"], serde_json::json!(false));
                assert_eq!(params["permission_mode"], serde_json::json!("ask"));
                assert!(
                    params.get("yolo_mode").is_none(),
                    "yolo_mode must be omitted so a sibling always-approve session is preserved"
                );
                leave_auto_notifs += 1;
            }
        }
        assert_eq!(
            leave_auto_notifs, 1,
            "exactly one client-scoped leave-auto notification, regardless of agent count"
        );
    }

    /// The settings path must not touch announcements: the shell already emits generation-ordered `fuigo/announcements/update` for every settings writer.
    /// Applying announcements here without a generation could clobber a newer push.
    #[test]
    fn settings_update_ignores_announcements_payload() {
        let mut app = make_app_with_agent("sess-ann");
        app.active_announcements = vec![critical_announcement("from-push")];
        app.announcements_last_gen = 7;

        let notif = acp::ExtNotification::new(
            "fuigo/settings/update",
            serde_json::value::to_raw_value(&serde_json::json!({
                "show_resolved_model": false,
                "announcements": [critical_announcement("from-settings")],
            }))
            .unwrap()
            .into(),
        );
        let _ = handle_ext_notification(&notif, &mut app);

        assert_eq!(
            app.active_announcements,
            vec![critical_announcement("from-push")],
            "settings/update must not replace the pushed announcements"
        );
        assert_eq!(app.announcements_last_gen, 7, "watermark untouched");
        assert!(!app.show_resolved_model, "other settings fields still apply");
    }

    /// Temporary client kill switch: remote `sharing_enabled: true` must not re-enable share UI.
    /// Agents stay off and `/share` stays out of the menu (typed `/share` still dispatches for the disable message).
    #[test]
    fn settings_update_sharing_enabled_true_stays_forced_off() {
        let mut app = make_app_with_agent("sess-share-kill");
        app.sharing_enabled = true;
        for agent in app.agents.values_mut() {
            agent.set_sharing_enabled(true);
        }

        let notif = acp::ExtNotification::new(
            "fuigo/settings/update",
            serde_json::value::to_raw_value(&serde_json::json!({
                "sharing_enabled": true,
            }))
            .unwrap()
            .into(),
        );
        let _ = handle_ext_notification(&notif, &mut app);

        assert!(
            !app.sharing_enabled,
            "remote true must not lift the temporary kill switch"
        );
        for agent in app.agents.values() {
            assert!(!agent.sharing_enabled);
            let reg = agent.prompt.slash_controller.registry();
            assert!(
                reg.get("share").is_none(),
                "/share stays out of the completion menu"
            );
            assert!(
                reg.get_for_dispatch("share").is_some(),
                "typed /share still resolves so the disable path can run"
            );
        }
    }

    /// A user-owned mode blocks remote pushes from re-enabling default_yolo or rewriting the UI.
    #[test]
    fn permission_mode_user_claim_blocks_default_yolo_rearm() {
        let mut app = make_app_with_agent("sess-user-claim");
        app.auto_mode_gate = true;
        app.permission_mode_from_soft_default = false;
        app.current_ui.permission_mode = Some("ask".into());
        app.default_yolo = false;

        let apply_yolo = acp::ExtNotification::new(
            "fuigo/settings/update",
            serde_json::value::to_raw_value(&serde_json::json!({
                "permission_mode": "always-approve",
            }))
            .unwrap()
            .into(),
        );
        let _ = handle_ext_notification(&apply_yolo, &mut app);
        assert!(
            !app.default_yolo,
            "user-claimed mode must not re-arm default_yolo from remote always-approve"
        );
        assert_eq!(
            app.current_ui.permission_mode.as_deref(),
            Some("ask"),
            "user-claimed UI must not be rewritten by remote soft-default"
        );
        assert!(
            !app.permission_mode_from_soft_default,
            "user claim origin stays false"
        );
    }

    #[test]
    fn permission_mode_omitted_does_not_clear_soft_default() {
        let mut app = make_app_with_agent("sess-omit-pm");
        app.permission_mode_from_soft_default = true;
        app.current_ui.permission_mode = Some("auto".into());
        app.default_yolo = false;
        app.auto_mode_gate = true;

        let unrelated = acp::ExtNotification::new(
            "fuigo/settings/update",
            serde_json::value::to_raw_value(&serde_json::json!({
                "show_resolved_model": true,
            }))
            .unwrap()
            .into(),
        );
        let _ = handle_ext_notification(&unrelated, &mut app);
        assert_eq!(
            app.current_ui.permission_mode.as_deref(),
            Some("auto"),
            "omitted permission_mode must not clear soft-applied UI mode"
        );
        assert!(
            app.permission_mode_from_soft_default,
            "origin must stay SoftDefault when field is omitted"
        );
        assert!(
            !app.default_yolo,
            "omitted permission_mode must not recompute default_yolo"
        );
    }

    /// Positive wiring: a push carrying permission_mode, with the latch held, must reach the applier through the real handler.
    /// The handler reads the effective config of the home to decide WHICH mode wins (exact outcomes are pinned on the applier with injected TOML).
    /// The test runs in its own process with its own empty home, so the user's config cannot change it. It asserts what the applier does:
    /// the sentinel display is rewritten to a canonical mode and the latch is preserved.
    #[test]
    fn permission_mode_soft_default_push_reaches_applier() {
        // The handler reads the config of the home: this test gets its own, empty one, so the user's own
        // `[ui] permission_mode` cannot decide the outcome.
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let mut app = make_app_with_agent("sess-wire-pm");
        app.auto_mode_gate = true;
        app.permission_mode_from_soft_default = true;
        // Outside the applier's output alphabet; only the applier rewrites it
        app.current_ui.permission_mode = Some("sentinel-not-a-mode".into());

        // A push that tightens (or keeps) the window default reaches it at once.
        let push = acp::ExtNotification::new(
            "fuigo/settings/update",
            serde_json::value::to_raw_value(&serde_json::json!({
                "permission_mode": "ask",
            }))
            .unwrap()
            .into(),
        );
        let _ = handle_ext_notification(&push, &mut app);
        let display = app
            .current_ui
            .permission_mode
            .as_deref()
            .expect("applier always writes a display mode");
        assert!(
            matches!(display, "ask" | "auto" | "always-approve" | "default"),
            "soft push must rewrite the sentinel display via the applier, got {display:?}"
        );
        assert!(
            app.permission_mode_from_soft_default,
            "a soft re-arm must keep SoftDefault origin"
        );
    }

    /// R-146 (2), Astra: under the soft-default latch, a push that would loosen the window default (what `/new` and the
    /// settings show) is not applied at once: it is never saved or told to a session, so nothing confirms it. It takes
    /// effect at the next launch. A push that tightens applies at once. The latch stays set either way.
    #[test]
    fn soft_default_push_under_the_latch_loosens_nothing_at_once() {
        let mut app = make_app_with_agent("sess-pm");
        app.auto_mode_gate = true;
        app.yolo_policy_block = None;
        app.permission_mode_from_soft_default = true;
        app.current_ui.permission_mode = None;
        app.default_yolo = false;
        for remote in ["always-approve", "auto"] {
            super::super::settings::apply_soft_default_permission_mode(&mut app, None, Some(remote));
            assert!(!app.default_yolo, "{remote}: always-approve is not armed");
            assert_eq!(app.current_ui.permission_mode, None, "{remote}: the window default waits");
            assert!(app.permission_mode_from_soft_default, "the latch stays");
        }
        app.default_yolo = true;
        app.current_ui.permission_mode = Some("always-approve".into());
        super::super::settings::apply_soft_default_permission_mode(&mut app, None, Some("auto"));
        assert!(!app.default_yolo, "a tightening push applies at once");
        assert_eq!(app.current_ui.permission_mode.as_deref(), Some("auto"));
        assert!(app.permission_mode_from_soft_default);
        assert!(
            app.pending_effects.is_empty(),
            "a soft default must never be persisted to disk"
        );
    }

    #[test]
    fn permission_mode_null_clears_soft_always_approve() {
        let mut app = make_app_with_agent("sess-null-pm");
        app.auto_mode_gate = true;
        app.permission_mode_from_soft_default = true;
        app.current_ui.permission_mode = Some("always-approve".into());
        app.default_yolo = true;

        super::super::settings::apply_soft_default_permission_mode(&mut app, None, None);
        assert!(!app.default_yolo, "remote null must disarm a soft always-approve");
        assert_ne!(
            app.current_ui.permission_mode.as_deref(),
            Some("always-approve"),
            "the soft always-approve must be cleared from the UI mirror"
        );
        assert!(app.permission_mode_from_soft_default);
        assert!(
            app.pending_effects.is_empty(),
            "a soft default must never be persisted to disk"
        );
    }

    #[test]
    fn permission_mode_broken_config_stays_ask() {
        let mut app = make_app_with_agent("sess-broken-cfg");
        app.auto_mode_gate = true;
        app.permission_mode_from_soft_default = true;

        let fallback = super::super::settings::broken_config_ask_fallback();
        super::super::settings::apply_soft_default_permission_mode(
            &mut app,
            fallback.get("ui"),
            Some("always-approve"),
        );
        assert!(!app.default_yolo, "broken config must not arm always-approve");
        assert_eq!(app.current_ui.permission_mode.as_deref(), Some("ask"));
    }

    #[test]
    fn permission_mode_soft_default_respects_pin_and_gate() {
        let mut app = make_app_with_agent("sess-pin-pm");
        app.permission_mode_from_soft_default = true;
        app.yolo_policy_block = Some("pinned");
        app.default_yolo = false;
        super::super::settings::apply_soft_default_permission_mode(
            &mut app,
            None,
            Some("always-approve"),
        );
        assert!(!app.default_yolo, "policy pin must block a remote always-approve");
        assert_eq!(app.current_ui.permission_mode.as_deref(), Some("ask"));

        let mut app = make_app_with_agent("sess-gate-pm");
        app.permission_mode_from_soft_default = true;
        app.auto_mode_gate = false;
        super::super::settings::apply_soft_default_permission_mode(&mut app, None, Some("auto"));
        assert!(!app.default_yolo);
        assert_eq!(
            app.current_ui.permission_mode.as_deref(),
            Some("ask"),
            "gated-off Auto must display as Ask"
        );
    }

    fn r383_speaker_fixture() -> AppView {
        let mut app = make_app_with_agent("sess-1");
        app.active_view = crate::app::app_view::ActiveView::Agent(AgentId(0));
        app.voice_config.api_base = "https://api.fluxrouter.ai".into();
        app.voice_auth = fuigo_voice::StaticVoiceAuth::shared("fixture");
        app.agents[&AgentId(0)].session.state = AgentState::TurnRunning;
        app.agents[&AgentId(0)].session.current_prompt_id = Some("turn".into());
        app
    }

    #[test]
    fn r383_inactive_first_chunk_mutes_the_rest_of_the_turn() {
        let mut app = r383_speaker_fixture();
        app.speaker.enable_for_test(std::sync::Arc::new(crate::voice::speak::SilentPlayer));
        let active = app.active_view;
        app.active_view = crate::app::app_view::ActiveView::Welcome;
        handle(make_agent_chunk_message("sess-1", "```sh\n"), &mut app);
        app.active_view = active;
        handle(make_agent_chunk_message("sess-1", "Inside a fence. "), &mut app);
        crate::voice::speak::advance(&mut app);
        assert!(!app.speaker.playing(), "returning mid-fence scheduled playback");
    }

    #[test]
    fn r383_enabling_speech_mid_turn_mutes_the_rest_of_the_turn() {
        let mut app = r383_speaker_fixture();
        handle(make_agent_chunk_message("sess-1", "```sh\n"), &mut app);
        crate::voice::speak::handle_event(&mut app, crate::voice::speak::SpeakerEvent::Checked(
            Ok(fuigo_voice::tts::TtsClient::new().unwrap()),
        ));
        handle(make_agent_chunk_message("sess-1", "Inside a fence. "), &mut app);
        crate::voice::speak::advance(&mut app);
        assert!(!app.speaker.playing(), "enabling mid-fence scheduled playback");
    }

    #[test]
    fn r383_acp_speaker_admits_only_live_visible_assistant_text() {
        use crate::app::app_view::{VoiceState, VoiceTarget};
        use acp::{ContentBlock, ContentChunk, SessionUpdate, TextContent};
        for scenario in ["replay", "loading", "viewer", "hidden", "other-prompt", "recording",
                         "server-started", "reasoning", "tool", "live"] {
            let mut app = r383_speaker_fixture();
            let id = AgentId(0);
            app.speaker.enable_for_test(std::sync::Arc::new(crate::voice::speak::SilentPlayer));
            let chunk = || ContentChunk::new(ContentBlock::Text(TextContent::new("A sentence. ")));
            let mut meta = acp::Meta::new();
            let update = match scenario {
                "replay" => {
                    meta.insert("isReplay".into(), true.into());
                    SessionUpdate::AgentMessageChunk(chunk())
                }
                "reasoning" => SessionUpdate::AgentThoughtChunk(chunk()),
                "tool" => SessionUpdate::ToolCall(acp::ToolCall::new(
                    acp::ToolCallId::new("tool"), "Tool output.",
                )),
                _ => SessionUpdate::AgentMessageChunk(chunk()),
            };
            match scenario {
                "loading" => app.agents[&id].session.loading_replay = true,
                "viewer" => app.agents[&id].attached_as_viewer = true,
                "hidden" => app.active_view = crate::app::app_view::ActiveView::Welcome,
                "other-prompt" => { meta.insert("promptId".into(), "other".into()); }
                "server-started" => {
                    app.agents[&id].session.current_prompt_id = Some("scheduler-fired-fixture".into());
                }
                "recording" => {
                    app.voice_state = VoiceState::Recording {
                        session: 1,
                        hold: true,
                        target: VoiceTarget::Agent(id),
                        interim: None,
                        submit_snapshot: None,
                    };
                }
                _ => {}
            }
            let (response_tx, _rx) = tokio::sync::oneshot::channel();
            handle(AcpClientMessage::SessionNotification(fuigo_acp_lib::AcpArgs {
                request: acp::SessionNotification::new(acp::SessionId::new("sess-1"), update)
                    .meta(Some(meta)),
                response_tx,
            }), &mut app);
            crate::voice::speak::advance(&mut app);
            assert_eq!(app.speaker.playing(), scenario == "live", "{scenario}");
        }
    }

    #[test]
    fn r412_reconcile_adoption_speaks_only_a_turn_seen_from_its_first_chunk() {
        for buffered in [true, false] {
            let mut app = r383_speaker_fixture();
            let id = AgentId(0);
            app.speaker.enable_for_test(std::sync::Arc::new(crate::voice::speak::SilentPlayer));
            app.pending_running_adoptions.insert(
                id,
                [crate::app::acp_handler::PendingRunningAdoption {
                    prompt_id: "next".into(),
                    text: Some("queued voice prompt".into()),
                    combined_texts: None,
                    kind: "prompt".into(),
                    turn_ended: false,
                    terminal: None,
                    scope: None,
                }].into(),
            );
            // The queued voice prompt was sent by this client.
            app.agents.get_mut(&id).unwrap().note_self_originated_prompt("next");
            if buffered {
                handle(make_agent_chunk_message_with_prompt("sess-1", "```bash\n", "next", false), &mut app);
                assert!(!app.agents[&id].pending_adoption_updates.is_empty());
            }
            app.agents[&id].pending_turn_end_reconcile = Some(crate::app::agent_view::PendingTurnEnd {
                prompt_id: "turn".into(),
                stop_reason: Some("end_turn".into()),
                agent_result: None,
                cancel_trigger: None,
                cancellation_category: None,
                cancellation_context: None,
                error_kind: None,
                verdicts: None,
                tokens: None,
                received_at: std::time::Instant::now()
                    - (crate::app::dispatch::TURN_END_RECONCILE_GRACE
                        + std::time::Duration::from_secs(1)),
            });
            assert!(crate::app::dispatch::reconcile_overdue_turn_ends(&mut app).is_some());
            assert_eq!(app.agents[&id].session.current_prompt_id.as_deref(), Some("next"));
            handle(make_agent_chunk_message_with_prompt("sess-1", "rm -rf build. ", "next", false), &mut app);
            crate::voice::speak::advance(&mut app);
            assert_eq!(
                app.speaker.playing(),
                !buffered,
                "buffered={buffered}: a turn is spoken only when its first chunk reached the gate"
            );
        }
    }

    #[test]
    fn r419_a_dropped_stale_chunk_does_not_reopen_speech_mid_turn() {
        let mut app = r383_speaker_fixture();
        handle(make_agent_chunk_message("sess-1", "```sh\n"), &mut app);
        app.speaker.enable_for_test(std::sync::Arc::new(crate::voice::speak::SilentPlayer));
        // A chunk of this client's earlier turn arrives late and is dropped by the prompt-id gate.
        app.agents.get_mut(&AgentId(0)).unwrap().note_self_originated_prompt("old");
        handle(make_agent_chunk_message_with_prompt("sess-1", "old text. ", "old", false), &mut app);
        handle(make_agent_chunk_message("sess-1", "Inside a fence. "), &mut app);
        crate::voice::speak::advance(&mut app);
        assert!(!app.agents[&AgentId(0)].attached_as_viewer);
        assert_eq!(app.agents[&AgentId(0)].session.current_prompt_id.as_deref(), Some("turn"));
        assert!(!app.speaker.playing(), "a dropped stale chunk made the running turn speak mid-fence");
    }

    #[test]
    fn r423_many_dropped_stale_chunks_never_push_out_the_running_turn() {
        let mut app = r383_speaker_fixture();
        handle(make_agent_chunk_message("sess-1", "```sh\n"), &mut app);
        app.speaker.enable_for_test(std::sync::Arc::new(crate::voice::speak::SilentPlayer));
        // Late chunks of more earlier turns than the memory holds are all dropped by the prompt-id gate.
        for old in ["old-1", "old-2", "old-3", "old-4", "old-5"] {
            app.agents.get_mut(&AgentId(0)).unwrap().note_self_originated_prompt(old);
            handle(make_agent_chunk_message_with_prompt("sess-1", "old text. ", old, false), &mut app);
        }
        handle(make_agent_chunk_message("sess-1", "Inside a fence. "), &mut app);
        crate::voice::speak::advance(&mut app);
        assert_eq!(app.agents[&AgentId(0)].session.current_prompt_id.as_deref(), Some("turn"));
        assert!(!app.speaker.playing(), "dropped stale chunks pushed the running turn out and it spoke mid-fence");
    }

    #[test]
    fn r419_a_dropped_first_chunk_still_keeps_the_adopted_turn_quiet() {
        for dropped_by in ["prompt-id mismatch", "full adoption buffer"] {
            let mut app = r383_speaker_fixture();
            let id = AgentId(0);
            app.speaker.enable_for_test(std::sync::Arc::new(crate::voice::speak::SilentPlayer));
            let adopt = |app: &mut AppView| {
                app.pending_running_adoptions.insert(
                    id,
                    [crate::app::acp_handler::PendingRunningAdoption {
                        prompt_id: "next".into(),
                        text: Some("queued voice prompt".into()),
                        combined_texts: None,
                        kind: "prompt".into(),
                        turn_ended: false,
                        terminal: None,
                        scope: None,
                    }].into(),
                );
            };
            app.agents.get_mut(&id).unwrap().note_self_originated_prompt("next");
            if dropped_by == "full adoption buffer" {
                adopt(&mut app);
                let thought = agent_client_protocol::SessionUpdate::AgentThoughtChunk(
                    agent_client_protocol::ContentChunk::new("thinking".into()),
                );
                let agent = app.agents.get_mut(&id).unwrap();
                agent.pending_adoption_updates = vec![
                    ("next".into(), thought, Default::default());
                    crate::app::agent_view::MAX_PENDING_ADOPTION_UPDATES
                ];
            }
            // The opening fence of the next turn reaches the gate and is dropped there.
            handle(make_agent_chunk_message_with_prompt("sess-1", "```bash\n", "next", false), &mut app);
            if dropped_by == "prompt-id mismatch" {
                assert!(app.agents[&id].pending_adoption_updates.is_empty());
                assert!(!app.agents[&id].attached_as_viewer);
                adopt(&mut app);
            }
            app.agents[&id].pending_turn_end_reconcile = Some(crate::app::agent_view::PendingTurnEnd {
                prompt_id: "turn".into(),
                stop_reason: Some("end_turn".into()),
                agent_result: None,
                cancel_trigger: None,
                cancellation_category: None,
                cancellation_context: None,
                error_kind: None,
                verdicts: None,
                tokens: None,
                received_at: std::time::Instant::now()
                    - (crate::app::dispatch::TURN_END_RECONCILE_GRACE
                        + std::time::Duration::from_secs(1)),
            });
            assert!(crate::app::dispatch::reconcile_overdue_turn_ends(&mut app).is_some());
            assert_eq!(app.agents[&id].session.current_prompt_id.as_deref(), Some("next"), "{dropped_by}");
            handle(make_agent_chunk_message_with_prompt("sess-1", "rm -rf build. ", "next", false), &mut app);
            crate::voice::speak::advance(&mut app);
            assert!(!app.speaker.playing(), "{dropped_by}: speech started mid-reply after a dropped first chunk");
        }
    }
