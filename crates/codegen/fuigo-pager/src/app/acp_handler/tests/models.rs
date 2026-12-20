#![cfg_attr(rustfmt, rustfmt::skip)]
    use super::*;

    /// Regression: a machine-wide `fuigo/models/update` broadcast carries each model's static catalog-default effort (`high`).
    /// It does not carry the session's chosen `xhigh` and must not clobber that per-session choice.
    #[test]
    fn models_update_preserves_user_reasoning_effort() {
        use fuigo_shell::sampling::types::ReasoningEffort;
        let mut app = make_app_with_agent("sess-1");

        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        let id = acp::ModelId::new(std::sync::Arc::from("reason-model"));
        let mut info = make_model_info("reason-model");
        info.meta = serde_json::json!({
            "supportsReasoningEffort": true,
            "reasoningEffort": "high",
        })
        .as_object()
        .cloned();
        agent.session.models.available.insert(id.clone(), info);
        agent
            .session
            .models
            .set_current(id, Some(ReasoningEffort::Xhigh));
        assert_eq!(
            agent.session.models.reasoning_effort,
            Some(ReasoningEffort::Xhigh)
        );

        let notif = make_reasoning_models_update_notif("reason-model", "high");
        assert!(handle_models_update(&notif, &mut app));

        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert_eq!(
            agent.session.models.reasoning_effort,
            Some(ReasoningEffort::Xhigh),
            "models/update broadcast must not clobber a user-set per-session effort"
        );
    }

    #[test]
    fn models_update_keeps_session_model_when_removed_from_catalog() {
        let mut app = make_app_with_agent("sess-1");

        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        let id_3 = acp::ModelId::new(std::sync::Arc::from("grok-3"));
        agent
            .session
            .models
            .available
            .insert(id_3.clone(), make_model_info("grok-3"));
        agent.session.models.current = Some(id_3);

        let notif = make_models_update_notif("grok-4.3", &["grok-4.3", "grok-4.5"]);
        handle_models_update(&notif, &mut app);

        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert_eq!(
            agent
                .session
                .models
                .current
                .as_ref()
                .map(|id| id.0.as_ref()),
            Some("grok-3"),
            "catalog refresh must not change the displayed session model"
        );
        assert!(
            agent
                .session
                .models
                .available
                .contains_key(&acp::ModelId::new(std::sync::Arc::from("grok-4.5"))),
            "the /model list should reflect the new catalog"
        );
    }

    #[test]
    fn models_update_keeps_app_current_when_still_in_catalog() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = AppView::new(
            tx,
            ModelState::default(),
            Vec::new(),
            crate::render::draw::EscapeWriter::disconnected(),
        );
        let id = acp::ModelId::new(std::sync::Arc::from("grok-3"));
        app.models.available.insert(id.clone(), make_model_info("grok-3"));
        app.models.current = Some(id);

        let notif = make_models_update_notif("grok-4", &["grok-3", "grok-4"]);
        handle_models_update(&notif, &mut app);

        assert_eq!(
            app.models.current.as_ref().map(|id| id.0.as_ref()),
            Some("grok-3"),
            "app-level current stays if it is still in the new catalog"
        );
    }

    /// R-481: the agent keeps sending `currentModelId` (the process default, for older clients); a 1.0.53 pager reads only the
    /// catalog, so an update naming another model changes neither the app default nor any session's model.
    #[test]
    fn models_update_never_takes_a_current_model_from_the_broadcast() {
        let mut app = make_app_with_agent("sess-1");
        let old = acp::ModelId::new(std::sync::Arc::from("opus"));
        app.models.available.insert(old.clone(), make_model_info("opus"));
        app.models.current = Some(old);
        seed_models(&mut app.agents[0], "grok-3", &["grok-3"]);

        let notif = make_models_update_notif("grok-4", &["grok-3", "grok-4"]);
        assert!(handle_models_update(&notif, &mut app));

        assert_eq!(app.models.current_model_id_str(), Some("opus"));
        assert_eq!(app.agents[0].session.models.current_model_id_str(), Some("grok-3"));
        assert!(app.models.available.contains_key(&acp::ModelId::new(std::sync::Arc::from("grok-4"))));
    }

    /// An update without `currentModelId` still refreshes the catalog for the app and every session.
    #[test]
    fn models_update_without_a_current_model_refreshes_the_catalog() {
        let mut app = make_app_with_agent("sess-1");
        let raw = serde_json::value::to_raw_value(&serde_json::json!({
            "availableModels": [make_model_info("grok-3"), make_model_info("grok-4")],
        }))
        .unwrap();
        let notif = acp::ExtNotification::new("fuigo/models/update", std::sync::Arc::from(raw));
        assert!(handle_models_update(&notif, &mut app));

        let id = acp::ModelId::new(std::sync::Arc::from("grok-4"));
        assert!(app.models.available.contains_key(&id));
        assert!(app.agents[0].session.models.available.contains_key(&id));
    }

    #[test]
    fn models_update_preserves_each_agent_model_independently() {
        let mut app = make_app_with_agent("sess-A");
        insert_agent(&mut app, AgentId(1), Some("sess-B"));

        {
            let agent_a = app.agents.get_mut(&AgentId(0)).unwrap();
            let id_3 = acp::ModelId::new(std::sync::Arc::from("grok-3"));
            agent_a
                .session
                .models
                .available
                .insert(id_3.clone(), make_model_info("grok-3"));
            agent_a.session.models.current = Some(id_3);
        }

        {
            let agent_b = app.agents.get_mut(&AgentId(1)).unwrap();
            let id = acp::ModelId::new(std::sync::Arc::from("grok-4.5"));
            agent_b
                .session
                .models
                .available
                .insert(id.clone(), make_model_info("grok-4.5"));
            agent_b.session.models.current = Some(id);
        }

        let notif = make_models_update_notif("grok-4", &["grok-3", "grok-4"]);
        handle_models_update(&notif, &mut app);

        let agent_a = app.agents.get(&AgentId(0)).unwrap();
        assert_eq!(
            agent_a
                .session
                .models
                .current
                .as_ref()
                .map(|id| id.0.as_ref()),
            Some("grok-3"),
            "active agent's model must be preserved"
        );

        let agent_b = app.agents.get(&AgentId(1)).unwrap();
        assert_eq!(
            agent_b
                .session
                .models
                .current
                .as_ref()
                .map(|id| id.0.as_ref()),
            Some("grok-4.5"),
            "inactive agent must keep its session model when the catalog drops it"
        );
    }

    /// A follower client (no in-flight switch of its own) receives the leader's `ModelChanged` broadcast and silently mirrors the new model.
    /// It pushes no scrollback entry and no toast; it updates just enough state for the status bar and the `/model` dropdown to render.
    #[test]
    fn model_changed_updates_state_silently_on_follower() {
        let mut app = make_app_with_agent("sess-1");
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        seed_models(agent, "grok-3", &["grok-3", "grok-4"]);
        let scrollback_before = agent.scrollback.len();
        // Follower: no local switch in flight.
        assert!(!agent.session.model_switch_pending);

        let notif = model_changed_ext("sess-1", "grok-4", None);
        let changed = handle_ext_notification(&notif, &mut app);
        assert!(
            changed,
            "follower's state changed → handler must request a redraw"
        );

        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert_eq!(
            agent
                .session
                .models
                .current
                .as_ref()
                .map(|id| id.0.as_ref()),
            Some("grok-4"),
            "follower must mirror the remote switch into its local model state",
        );
        assert_eq!(
            agent.scrollback.len(),
            scrollback_before,
            "follower must NOT push a 'Switched to' scrollback entry — that is \
             the invoking client's job (SwitchModelComplete owns the system message)"
        );
        assert!(
            !agent.session.model_switch_pending,
            "follower's pending flag must stay false (no local switch was issued)"
        );
    }

    /// A live remote `ModelChanged` (the leader fanning out another client's switch) must apply even when a local `user_model_preference` is set.
    /// Otherwise the status bar desyncs from the gateway session; the preference is updated to track the new live model.
    /// Replayed history would silently revert the model; the shell suppresses that via `ReconnectState::user_selected_model`, not this handler.
    #[test]
    fn model_changed_applies_and_updates_user_model_preference() {
        let mut app = make_app_with_agent("sess-1");
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        seed_models(agent, "heavy", &["auto", "heavy"]);
        agent.session.user_model_preference =
            Some(acp::ModelId::new(std::sync::Arc::from("heavy")));
        assert!(!agent.session.model_switch_pending);

        let notif = model_changed_ext("sess-1", "auto", None);
        let changed = handle_ext_notification(&notif, &mut app);
        assert!(
            changed,
            "remote live ModelChanged must apply despite prior local preference"
        );

        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert_eq!(
            agent
                .session
                .models
                .current
                .as_ref()
                .map(|id| id.0.as_ref()),
            Some("auto"),
            "selector must mirror the remote switch"
        );
        assert_eq!(
            agent
                .session
                .user_model_preference
                .as_ref()
                .map(|id| id.0.as_ref()),
            Some("auto"),
            "preference must track the applied remote switch"
        );
    }

    /// The invoking client is also a subscriber to its own session and so receives the broadcast it triggered.
    /// Its in-flight `SetSessionModelResponse` owns its local state and the single "Switched to X" scrollback entry.
    /// The broadcast handler must therefore be a no-op here, gated on `model_switch_pending == true`.
    ///
    /// The test checks the broadcast does not touch `models.current`, preserving the pre-response snapshot.
    /// `SwitchModelComplete`'s `unchanged` check compares against that snapshot to decide whether to render the "Switched to X" message.
    /// If the broadcast updated state here, the response handler would see `prev == new`, mark it unchanged, and suppress the user-facing message.
    #[test]
    fn model_changed_skipped_when_local_switch_in_flight() {
        let mut app = make_app_with_agent("sess-1");
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        seed_models(agent, "grok-3", &["grok-3", "grok-4"]);
        // Invoker: a local switch is in flight (set by Action::SwitchModel or set_default_model before the SetSessionModelRequest is sent)
        agent.session.model_switch_pending = true;
        let scrollback_before = agent.scrollback.len();

        let notif = model_changed_ext("sess-1", "grok-4", None);
        let changed = handle_ext_notification(&notif, &mut app);
        assert!(
            !changed,
            "broadcast must be a no-op while local switch is pending"
        );

        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert_eq!(
            agent
                .session
                .models
                .current
                .as_ref()
                .map(|id| id.0.as_ref()),
            Some("grok-3"),
            "models.current must stay at the pre-response snapshot — \
             SwitchModelComplete owns the final apply + system message"
        );
        assert_eq!(
            agent.scrollback.len(),
            scrollback_before,
            "broadcast must not push any scrollback entry on the invoker"
        );
        assert!(
            agent.session.model_switch_pending,
            "pending flag must remain set until SwitchModelComplete arrives"
        );
    }

    /// The engine IS on the model a `ModelChanged` names, whether or not this client's catalog lists it.
    /// The catalog fetch can fail (no Flux credential) and a model from the user's own config or a signed-in
    /// subscription may never be in it. Dropping the change left the status line on the default model ("Flux
    /// Auto") while the engine ran Grok. The model is named as the engine named it, with the route it chose.
    #[test]
    fn model_changed_for_a_model_outside_the_catalog_names_the_engines_model_and_route() {
        let mut app = make_app_with_agent("sess-1");
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        seed_models(agent, "flux-auto", &["flux-auto"]);

        let notif = model_changed_ext_with_route("sess-1", "grok", Some("Grok subscription"));
        let changed = handle_ext_notification(&notif, &mut app);
        assert!(changed, "the engine's model differs from the shown one: redraw");

        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert_eq!(agent.session.models.current_model_name().as_deref(), Some("grok"));
        assert_eq!(
            agent.session.models.current_route_label().as_deref(),
            Some("Grok subscription"),
            "the status line must name the route the engine uses"
        );
    }

    /// With no route attached (an older agent) the model is still named, and no route is invented.
    #[test]
    fn model_changed_outside_the_catalog_without_a_route_invents_none() {
        let mut app = make_app_with_agent("sess-1");
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        seed_models(agent, "grok-3", &["grok-3"]);
        let changed = handle_ext_notification(&model_changed_ext("sess-1", "grok-99", None), &mut app);
        assert!(changed);
        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert_eq!(agent.session.models.current_model_name().as_deref(), Some("grok-99"));
        assert_eq!(agent.session.models.current_route_label(), None);
    }

    /// `reasoning_effort` round-trips through the broadcast: the follower applies it alongside the model id.
    /// The prompt header and status bar then show the right effort without waiting for a later `fuigo/models/update`.
    #[test]
    fn model_changed_applies_reasoning_effort_on_follower() {
        use fuigo_shell::sampling::types::ReasoningEffort;
        let mut app = make_app_with_agent("sess-1");
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        seed_models(agent, "grok-3", &["grok-3", "grok-4"]);

        let notif = model_changed_ext("sess-1", "grok-4", Some("high"));
        assert!(handle_ext_notification(&notif, &mut app));

        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert_eq!(
            agent.session.models.reasoning_effort,
            Some(ReasoningEffort::High),
            "follower must mirror the broadcast's reasoning_effort"
        );
    }

    /// `ModelChanged` for a session this client doesn't own or hasn't loaded must be dropped; `find_session_match` returns `None`.
    /// The bug would be: client A switches a model on session X in leader mode, X was never opened here, and the change lands on the active agent.
    #[test]
    fn model_changed_dropped_for_unknown_session_id() {
        let mut app = make_app_with_agent("sess-1");
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        seed_models(agent, "grok-3", &["grok-3", "grok-4"]);

        let notif = model_changed_ext("sess-OTHER", "grok-4", None);
        let changed = handle_ext_notification(&notif, &mut app);
        assert!(!changed);

        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert_eq!(
            agent
                .session
                .models
                .current
                .as_ref()
                .map(|id| id.0.as_ref()),
            Some("grok-3"),
            "unrelated-session broadcast must not touch this agent's model"
        );
    }


    /// The broadcast carries the session's window selection; the pager mirrors it, and clears it when the field is absent.
    #[test]
    fn model_changed_carries_the_context_window_selection() {
        let mut app = make_app_with_agent("sess-1");
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        seed_models(agent, "windowed", &["windowed"]);
        let id = acp::ModelId::new(std::sync::Arc::from("windowed"));
        agent.session.models.available.get_mut(&id).unwrap().meta = serde_json::json!({
            "totalContextTokens": 100_000,
            "contextWindows": [100_000, 400_000],
        })
        .as_object()
        .cloned();
        assert_eq!(agent.session.models.get_context_window(), Some(100_000));

        let with_selection = acp::ExtNotification::new(
            "fuigo/session_notification",
            std::sync::Arc::from(
                serde_json::value::to_raw_value(&SessionNotification {
                    session_id: acp::SessionId::new("sess-1"),
                    update: FuigoSessionUpdate::model_changed("windowed", None, Some(400_000)),
                    meta: None,
                })
                .unwrap(),
            ),
        );
        assert!(handle_ext_notification(&with_selection, &mut app));
        let models = &app.agents.get(&AgentId(0)).unwrap().session.models;
        assert_eq!(models.context_window_selection, Some(400_000));
        assert_eq!(models.get_context_window(), Some(400_000));

        let without = model_changed_ext("sess-1", "windowed", None);
        assert!(handle_ext_notification(&without, &mut app));
        let models = &app.agents.get(&AgentId(0)).unwrap().session.models;
        assert_eq!(models.context_window_selection, None);
        assert_eq!(models.get_context_window(), Some(100_000));
    }

    /// A broadcast arriving while this client's own switch is in flight records the selection and the flag, and leaves the pending state to the switch's completion.
    #[test]
    fn model_changed_during_a_local_switch_keeps_the_broadcast_selection() {
        let mut app = make_app_with_agent("sess-1");
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        seed_models(agent, "windowed", &["windowed"]);
        agent.session.model_switch_pending = true;
        let notif = acp::ExtNotification::new(
            "fuigo/session_notification",
            std::sync::Arc::from(
                serde_json::value::to_raw_value(&SessionNotification {
                    session_id: acp::SessionId::new("sess-1"),
                    update: FuigoSessionUpdate::model_changed("windowed", None, Some(400_000)),
                    meta: None,
                })
                .unwrap(),
            ),
        );
        handle_ext_notification(&notif, &mut app);
        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert!(agent.session.model_switch_pending);
        assert!(agent.session.models.model_changed_during_switch);
        assert_eq!(agent.session.models.context_window_selection, Some(400_000));
    }
