#![cfg_attr(rustfmt, rustfmt::skip)]
    use super::*;

    #[test]
    fn r352_permission_interrupts_workflow_preview_and_owns_escape() {
        use crate::views::extensions_modal::{ExtensionsModalState, ExtensionsTab};
        use crate::views::file_search::line_viewer::{LineViewerKind, LineViewerState};
        use crate::views::permission_view::PermissionFocus;
        use crossterm::event::{Event, KeyCode};
        use ratatui::{buffer::Buffer, layout::Rect};

        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "workflow preview").unwrap();
        let mut app = make_app_with_agent("sess-1");
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        let mut viewer = LineViewerState::open(file.path(), None).unwrap();
        viewer.kind = LineViewerKind::WorkflowPreview;
        agent.line_viewer = Some(viewer);
        agent.extensions_modal = Some(ExtensionsModalState::new(ExtensionsTab::Workflows));
        let area = Rect::new(0, 0, 100, 24);
        let mut buf = Buffer::empty(area);
        let theme = crate::theme::Theme::current();
        assert!(crate::minimal_api::draw_workflow_preview(&mut buf, area, agent, &theme));

        let (msg, mut reply) = make_permission_message("sess-1");
        assert!(handle(msg, &mut app));
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.permission_queue.front_mut().unwrap().focus = PermissionFocus::FollowupInput;
        agent.handle_minimal_input(&Event::Key(KeyCode::Esc.into()), &crate::actions::ActionRegistry::defaults());
        let permission = agent.permission_queue.front().expect("Esc leaves the card waiting");
        assert_eq!(permission.focus, PermissionFocus::Options, "Esc must reach the permission card");
        assert!(reply.try_recv().is_err());
        assert!(!crate::minimal_api::draw_workflow_preview(&mut buf, area, agent, &theme));
        assert!(crate::minimal_api::extensions_modal(agent).is_none());
    }

    #[test]
    fn interaction_resolved_dismisses_matching_permission() {
        // A peer answered a shared permission, so this pane retracts its copy
        let mut app = make_app_with_agent("sess-1");
        let (msg, _rx) = make_permission_message("sess-1");
        handle(msg, &mut app);
        assert_eq!(app.agents[&AgentId(0)].permission_queue.len(), 1);

        let changed = handle_session_notification(
            &interaction_resolved_ext("sess-1", "call-perm-1"),
            &mut app,
        );
        assert!(changed, "dismissing a visible permission must redraw");
        assert!(
            app.agents[&AgentId(0)].permission_queue.is_empty(),
            "the resolved permission must be removed from the queue"
        );
    }

    #[test]
    fn interaction_resolved_dismisses_matching_question() {
        use crate::views::question_view::QuestionViewState;
        let mut app = make_app_with_agent("sess-1");
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            let stashed = agent.prompt.stash();
            agent.question_view = Some(QuestionViewState::new("call-q".into(), vec![], stashed));
        }

        let changed =
            handle_session_notification(&interaction_resolved_ext("sess-1", "call-q"), &mut app);
        assert!(changed, "dismissing a visible question must redraw");
        assert!(
            app.agents[&AgentId(0)].question_view.is_none(),
            "the resolved question must be cleared"
        );
    }

    #[test]
    fn interaction_resolved_dismisses_matching_plan_approval() {
        let mut app = make_app_with_agent("sess-1");
        let (ext, _rx) = make_exit_plan_ext_with_tool_call_id("call-plan", Some("# Plan"));
        assert!(handle_exit_plan_mode(ext, &mut app));
        assert!(app.agents[&AgentId(0)].plan_approval_view.is_some());

        let changed =
            handle_session_notification(&interaction_resolved_ext("sess-1", "call-plan"), &mut app);
        assert!(changed, "dismissing a visible plan approval must redraw");
        assert!(
            app.agents[&AgentId(0)].plan_approval_view.is_none(),
            "the resolved plan approval must be cleared"
        );
    }

    #[test]
    fn plan_review_parks_while_a_question_dialog_is_open() {
        use crate::views::question_view::QuestionViewState;
        let mut app = make_app_with_agent("sess-1");
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            let stashed = agent.prompt.stash();
            agent.question_view = Some(QuestionViewState::new("call-q".into(), vec![], stashed));
        }
        let (ext, _rx) = make_exit_plan_ext_with_tool_call_id("call-plan", Some("# Plan"));
        handle_exit_plan_mode(ext, &mut app);
        let agent = &app.agents[&AgentId(0)];
        assert!(
            agent.question_view.is_some(),
            "the open question dialog must not be discarded"
        );
        assert!(
            agent.plan_approval_view.is_none(),
            "the plan review must wait for the open dialog instead of covering it"
        );
    }

    #[test]
    fn plan_review_parks_while_a_queued_prompt_is_being_edited() {
        let mut app = make_app_with_agent("sess-1");
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            agent.prompt_mode = crate::app::agent_view::PromptMode::EditingQueued {
                id: 7,
                original: "queued".into(),
                server_id: None,
                kind: crate::app::agent::QueueEntryKind::Prompt,
            };
        }
        let (ext, _rx) = make_exit_plan_ext_with_tool_call_id("call-plan", Some("# Plan"));
        handle_exit_plan_mode(ext, &mut app);
        let agent = &app.agents[&AgentId(0)];
        assert!(
            matches!(
                agent.prompt_mode,
                crate::app::agent_view::PromptMode::EditingQueued { .. }
            ),
            "the queued-prompt edit must stay open"
        );
        assert!(agent.plan_approval_view.is_none());
    }

    #[test]
    fn parked_plan_review_opens_when_the_dialog_closes() {
        use crate::views::question_view::QuestionViewState;
        let mut app = make_app_with_agent("sess-1");
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            let stashed = agent.prompt.stash();
            agent.question_view = Some(QuestionViewState::new("call-q".into(), vec![], stashed));
        }
        let (ext, mut rx) = make_exit_plan_ext_with_tool_call_id("call-plan", Some("# Plan"));
        handle_exit_plan_mode(ext, &mut app);
        assert!(app.agents[&AgentId(0)].parked_plan_request.is_some());

        // Still open: nothing is released.
        assert!(!release_parked_plan_requests(&mut app));
        assert!(app.agents[&AgentId(0)].plan_approval_view.is_none());

        app.agents.get_mut(&AgentId(0)).unwrap().question_view = None;
        assert!(release_parked_plan_requests(&mut app));
        let agent = &app.agents[&AgentId(0)];
        assert!(agent.parked_plan_request.is_none());
        assert_eq!(
            agent.plan_approval_view.as_ref().map(|p| p.tool_call_id.as_str()),
            Some("call-plan"),
            "the parked review must open once the last dialog closes"
        );
        assert!(rx.try_recv().is_err(), "the review is still waiting for the user, not answered");
    }

    #[test]
    fn cancelling_the_turn_answers_a_parked_plan_review() {
        use crate::views::question_view::QuestionViewState;
        let mut app = make_app_with_agent("sess-1");
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            let stashed = agent.prompt.stash();
            agent.question_view = Some(QuestionViewState::new("call-q".into(), vec![], stashed));
        }
        let (ext, mut rx) = make_exit_plan_ext_with_tool_call_id("call-plan", Some("# Plan"));
        handle_exit_plan_mode(ext, &mut app);
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        assert!(agent.dismiss_resolved_interaction("call-plan"));
        assert!(agent.parked_plan_request.is_none());
        assert!(rx.try_recv().is_ok(), "the shell is answered, not left hanging");
    }

    #[test]
    fn interaction_resolved_is_noop_for_unknown_tool_call_id() {
        let mut app = make_app_with_agent("sess-1");
        let (msg, _rx) = make_permission_message("sess-1");
        handle(msg, &mut app);

        let changed = handle_session_notification(
            &interaction_resolved_ext("sess-1", "some-other-call"),
            &mut app,
        );
        assert!(!changed, "an unknown tool_call_id must be a silent no-op");
        assert_eq!(
            app.agents[&AgentId(0)].permission_queue.len(),
            1,
            "an unrelated pending modal must be left intact"
        );
    }

    #[test]
    fn permission_for_inactive_agent_queues_on_owning_agent() {
        // In handle_permission_request, permissions for an inactive owning agent QUEUE (not cancel) so the user sees them on switching back
        let mut app = make_app_with_agent("sess-A");
        insert_agent(&mut app, AgentId(1), Some("sess-B"));
        switch_active_to(&mut app, AgentId(1));

        let (msg, mut rx) = make_permission_message("sess-A");
        let affected = handle(msg, &mut app);

        let agent_a = app.agents.get(&AgentId(0)).unwrap();
        assert_eq!(
            agent_a.permission_queue.len(),
            1,
            "permission for inactive A must queue on A's permission_queue"
        );
        let agent_b = app.agents.get(&AgentId(1)).unwrap();
        assert_eq!(
            agent_b.permission_queue.len(),
            0,
            "active B's permission_queue must remain empty"
        );
        assert!(
            !affected,
            "permission queued on a non-active agent must not request a redraw"
        );
        // Permission is still pending; the response_tx must still be alive (no auto-cancel was sent)
        assert!(
            rx.try_recv().is_err(),
            "permission must NOT have been answered yet (queued, not cancelled)"
        );
    }

    #[test]
    fn exec_vehicle_permission_enqueues_a_persisting_default_scope() {
        // An exec-vehicle bash prompt that offers the scoped "Always allow:" row must open on a default scope that persists a grant
        // That scope is the full command, not a bare `python3` prefix (which the ←/→ arrows could not repair)
        use std::sync::Arc;
        use fuigo_workspace::permission::bash_command_splitting::BashCommandHighlights;

        let mut app = make_app_with_agent("sess-1");
        let highlights = BashCommandHighlights {
            prefix: vec![],
            highlighted_words: vec![
                "python3".to_owned(),
                "-u".to_owned(),
                "foo.py".to_owned(),
                "arg".to_owned(),
            ],
            suffix: vec![],
        };
        let meta = serde_json::to_value(&highlights).unwrap().as_object().cloned();

        let (tx, _rx) = tokio::sync::oneshot::channel();
        let request = acp::RequestPermissionRequest::new(
            acp::SessionId::new("sess-1"),
            acp::ToolCallUpdate::new(
                acp::ToolCallId::new(Arc::from("call-perm-exec")),
                acp::ToolCallUpdateFields::default(),
            ),
            vec![
                acp::PermissionOption::new(
                    acp::PermissionOptionId::new(Arc::from("allow-once")),
                    "Allow once",
                    acp::PermissionOptionKind::AllowOnce,
                ),
                acp::PermissionOption::new(
                    acp::PermissionOptionId::new(Arc::from("allow-always-command")),
                    "Always allow",
                    acp::PermissionOptionKind::AllowAlways,
                ),
            ],
        )
        .meta(meta);
        let msg = AcpClientMessage::RequestPermission(fuigo_acp_lib::AcpArgs {
            request,
            response_tx: tx,
        });

        handle(msg, &mut app);

        let agent = app.agents.get(&AgentId(0)).unwrap();
        let perm = agent.permission_queue.front().expect("permission queued");
        assert_eq!(
            perm.bash_selection_count, 4,
            "exec vehicle must open on the full-command scope"
        );
        assert!(
            fuigo_workspace::permission::always_allow_scope_persists(
                perm.bash_highlights.as_ref().unwrap(),
                perm.bash_selection_count,
            ),
            "the enqueue default scope must persist a grant"
        );
    }

    #[test]
    fn ask_user_question_routes_to_background_session_not_active_view() {
        // Repro of the dashboard bug: a session started but not entered asks a question
        // Active view is agent A (sess-A); the question is for the BACKGROUND agent B (sess-B)
        // It must land on B, not fail or land on A
        let mut app = make_app_with_agent("sess-A");
        insert_agent(&mut app, AgentId(1), Some("sess-B"));
        assert_eq!(app.active_view, ActiveView::Agent(AgentId(0)));

        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let raw = serde_json::value::to_raw_value(&serde_json::json!({
            "sessionId": "sess-B",
            "toolCallId": "tc-bg",
            "questions": [],
            "mode": "default",
        }))
        .unwrap();
        let msg = AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
            request: acp::ExtRequest::new("fuigo/ask_user_question", raw.into()),
            response_tx: tx,
        });

        let affected = handle(msg, &mut app);

        assert!(
            !affected,
            "a background-session question must not redraw the active view"
        );
        assert!(
            app.agents.get(&AgentId(1)).unwrap().question_view.is_some(),
            "question must be parked on the session that asked (background agent B)"
        );
        assert!(
            app.agents.get(&AgentId(0)).unwrap().question_view.is_none(),
            "question must NOT land on the unrelated active agent A"
        );
        assert!(
            rx.try_recv().is_err(),
            "response must NOT be sent yet (parked, waiting for user)"
        );
    }

    #[test]
    fn mcp_elicit_opens_elicitation_view_and_parks_response() {
        let mut app = make_app_with_agent("sess-A");
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let raw = serde_json::value::to_raw_value(&serde_json::json!({
            "sessionId": "sess-A",
            "toolCallId": "mcp-elicit-1",
            "serverName": "demo-mcp",
            "message": "Need your email",
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "email": { "type": "string", "format": "email" }
                },
                "required": ["email"]
            }
        }))
        .unwrap();
        let msg = AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
            request: acp::ExtRequest::new("fuigo/mcp/elicit", raw.into()),
            response_tx: tx,
        });

        let affected = handle(msg, &mut app);
        assert!(affected, "active session elicitation should request redraw");
        let agent = app.agents.get(&AgentId(0)).unwrap();
        let ev = agent
            .elicitation_view
            .as_ref()
            .expect("elicitation_view open");
        assert_eq!(ev.server_name, "demo-mcp");
        assert_eq!(ev.tool_call_id, "mcp-elicit-1");
        assert!(
            rx.try_recv().is_err(),
            "response must wait for user Accept/Decline/Cancel"
        );
    }

    /// 53.6: input requests that arrive while a card is open wait their turn. None is cancelled to make room, and
    /// each is shown, in the order it arrived, once the one before it is answered.
    #[test]
    fn parallel_mcp_input_requests_each_get_their_own_prompt() {
        let open = |app: &mut AppView, tool_call_id: &str| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let raw = serde_json::value::to_raw_value(&serde_json::json!({
                "sessionId": "sess-A",
                "toolCallId": tool_call_id,
                "serverName": "airlock",
                "message": "Create ticket?",
                "mode": "form",
                "requestedSchema": { "type": "object", "properties": { "title": { "type": "string" } } }
            }))
            .unwrap();
            handle(
                AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
                    request: acp::ExtRequest::new("fuigo/mcp/elicit", raw.into()),
                    response_tx: tx,
                }),
                app,
            );
            rx
        };
        let shown = |app: &AppView| {
            app.agents
                .get(&AgentId(0))
                .unwrap()
                .elicitation_view
                .as_ref()
                .map(|ev| ev.tool_call_id.clone())
        };
        let mut app = make_app_with_agent("sess-A");
        let mut first = open(&mut app, "mcp-elicit-1");
        let mut second = open(&mut app, "mcp-elicit-2");
        let mut third = open(&mut app, "mcp-elicit-3");

        assert_eq!(Some("mcp-elicit-1".to_owned()), shown(&app));
        for (name, rx) in [("first", &mut first), ("second", &mut second), ("third", &mut third)] {
            assert!(rx.try_recv().is_err(), "the {name} request must still be waiting for an answer");
        }

        for (answered, next) in [("mcp-elicit-1", Some("mcp-elicit-2")), ("mcp-elicit-2", Some("mcp-elicit-3"))] {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            let mut ev = agent.elicitation_view.take().expect("a card is open");
            assert_eq!(answered, ev.tool_call_id);
            assert!(ev.send_response(fuigo_tools::mcp_elicitation::McpElicitExtResponse::Decline));
            agent.promote_pending_elicitation();
            assert_eq!(next.map(str::to_owned), shown(&app));
        }
        let answer = first.try_recv().expect("the first request was answered").expect("not an error");
        assert_eq!(
            serde_json::json!({ "outcome": "decline" }),
            serde_json::from_str::<serde_json::Value>(answer.0.get()).unwrap()
        );
        assert!(second.try_recv().is_ok());
        assert!(third.try_recv().is_err(), "the third is on screen and unanswered");
        let agent = app.agents.get(&AgentId(0)).unwrap();
        let notes: Vec<String> = (0..agent.scrollback.len())
            .filter_map(|i| agent.scrollback.get(i))
            .filter_map(|entry| entry.block.searchable_text())
            .collect();
        assert!(notes.is_empty(), "nothing was cancelled, so there is nothing to explain: {notes:?}");
    }

    #[test]
    fn mcp_elicit_does_not_replace_url_waiting() {
        let mut app = make_app_with_agent("sess-A");
        let (tx1, mut rx1) = tokio::sync::oneshot::channel();
        let raw1 = serde_json::value::to_raw_value(&serde_json::json!({
            "sessionId": "sess-A",
            "toolCallId": "mcp-elicit-url",
            "serverName": "demo-mcp",
            "message": "Open login",
            "mode": "url",
            "url": "https://example.com/login",
            "elicitationId": "eid-1"
        }))
        .unwrap();
        handle(
            AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
                request: acp::ExtRequest::new("fuigo/mcp/elicit", raw1.into()),
                response_tx: tx1,
            }),
            &mut app,
        );
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            let ev = agent.elicitation_view.as_mut().unwrap();
            assert!(ev.send_response(
                fuigo_tools::mcp_elicitation::McpElicitExtResponse::Accept { content: None },
            ));
            ev.begin_url_waiting();
        }
        assert!(rx1.try_recv().is_ok(), "URL accept must send ACP immediately");

        let (tx2, mut rx2) = tokio::sync::oneshot::channel();
        let raw2 = serde_json::value::to_raw_value(&serde_json::json!({
            "sessionId": "sess-A",
            "toolCallId": "mcp-elicit-form",
            "serverName": "demo-mcp",
            "message": "Need email",
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": { "email": { "type": "string" } }
            }
        }))
        .unwrap();
        handle(
            AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
                request: acp::ExtRequest::new("fuigo/mcp/elicit", raw2.into()),
                response_tx: tx2,
            }),
            &mut app,
        );

        let agent = app.agents.get(&AgentId(0)).unwrap();
        let ev = agent.elicitation_view.as_ref().unwrap();
        assert!(ev.is_url_waiting());
        assert_eq!(ev.elicitation_id(), Some("eid-1"));
        assert!(agent.pending_elicitation.is_some());
        assert!(
            rx2.try_recv().is_err(),
            "the next elicit must wait until Waiting chrome is dismissed"
        );

        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        assert!(agent.dismiss_waiting_elicitation("eid-1", None));
        let ev = agent.elicitation_view.as_ref().expect("parked form shown");
        assert!(ev.form().is_some(), "promoted card is the parked form");
        assert_eq!(ev.tool_call_id, "mcp-elicit-form");
        assert!(rx2.try_recv().is_err());
    }

    /// The reverse layering of the test below: the elicitation opened FIRST, so it holds the true session draft.
    /// A question arrived on top, and then a peer resolves the elicitation while the question still owns the composer.
    /// The draft must be handed to the question's stash.
    /// If written through the live composer, the question's own close would restore its empty stash over it.
    #[test]
    fn peer_resolved_elicitation_hands_draft_to_open_question() {
        use crate::views::question_view::QuestionViewState;

        let mut app = make_app_with_agent("sess-A");
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            agent.prompt.set_text("my precious draft");
        }

        // Elicitation opens first and stashes the session draft.
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let raw = serde_json::value::to_raw_value(&serde_json::json!({
            "sessionId": "sess-A",
            "toolCallId": "mcp-elicit-1",
            "serverName": "demo-mcp",
            "message": "Need your email",
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": { "email": { "type": "string" } }
            }
        }))
        .unwrap();
        handle(
            AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
                request: acp::ExtRequest::new("fuigo/mcp/elicit", raw.into()),
                response_tx: tx,
            }),
            &mut app,
        );

        // A question arrives on top and takes the (blank) composer.
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            assert_eq!(agent.prompt.text(), "", "elicitation displaced the draft");
            let stashed = agent.prompt.stash();
            agent.prompt.set_text("");
            agent.question_view = Some(QuestionViewState::new("call-q".into(), vec![], stashed));
        }

        // A peer resolves the elicitation while the question is open.
        handle_session_notification(&interaction_resolved_ext("sess-A", "mcp-elicit-1"), &mut app);
        assert!(app.agents[&AgentId(0)].elicitation_view.is_none());
        assert_eq!(
            app.agents[&AgentId(0)].prompt.text(),
            "",
            "the question still owns the composer; the draft must not write through"
        );

        // The question closes: the handed-over draft comes back.
        handle_session_notification(&interaction_resolved_ext("sess-A", "call-q"), &mut app);
        assert_eq!(
            app.agents[&AgentId(0)].prompt.text(),
            "my precious draft",
            "the question's close must restore the elicitation's session draft"
        );
    }

    #[test]
    fn elicitation_over_open_question_does_not_wipe_stashed_draft() {
        use crate::views::question_view::QuestionViewState;

        let mut app = make_app_with_agent("sess-A");
        {
            // A question card already displaced the user's draft: the real text lives in its stash and the live composer is blank
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            agent.prompt.set_text("my precious draft");
            let stashed = agent.prompt.stash();
            agent.prompt.set_text("");
            agent.question_view =
                Some(QuestionViewState::new("call-q".into(), vec![], stashed));
        }

        let (tx, _rx) = tokio::sync::oneshot::channel();
        let raw = serde_json::value::to_raw_value(&serde_json::json!({
            "sessionId": "sess-A",
            "toolCallId": "mcp-elicit-1",
            "serverName": "demo-mcp",
            "message": "Need your email",
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": { "email": { "type": "string" } }
            }
        }))
        .unwrap();
        handle(
            AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
                request: acp::ExtRequest::new("fuigo/mcp/elicit", raw.into()),
                response_tx: tx,
            }),
            &mut app,
        );
        {
            let agent = app.agents.get(&AgentId(0)).unwrap();
            let ev = agent.elicitation_view.as_ref().expect("elicitation open");
            assert!(
                ev.stashed_prompt.is_none(),
                "the question already owns the draft; the elicitation must not stash the blank composer"
            );
        }

        // The question resolves first and restores the draft…
        handle_session_notification(&interaction_resolved_ext("sess-A", "call-q"), &mut app);
        assert_eq!(
            app.agents[&AgentId(0)].prompt.text(),
            "my precious draft",
            "question close must put the draft back"
        );

        // …then the elicitation resolves and must NOT clobber it.
        handle_session_notification(&interaction_resolved_ext("sess-A", "mcp-elicit-1"), &mut app);
        assert!(app.agents[&AgentId(0)].elicitation_view.is_none());
        assert_eq!(
            app.agents[&AgentId(0)].prompt.text(),
            "my precious draft",
            "elicitation close must not restore an empty stash over the draft"
        );
    }

    #[test]
    fn parked_elicit_is_dropped_when_peer_resolves_it() {
        let mut app = make_app_with_agent("sess-A");
        let (tx1, _rx1) = tokio::sync::oneshot::channel();
        let raw1 = serde_json::value::to_raw_value(&serde_json::json!({
            "sessionId": "sess-A",
            "toolCallId": "mcp-elicit-url",
            "serverName": "demo-mcp",
            "message": "Open login",
            "mode": "url",
            "url": "https://example.com/login",
            "elicitationId": "eid-1"
        }))
        .unwrap();
        handle(
            AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
                request: acp::ExtRequest::new("fuigo/mcp/elicit", raw1.into()),
                response_tx: tx1,
            }),
            &mut app,
        );
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            let ev = agent.elicitation_view.as_mut().unwrap();
            assert!(ev.send_response(
                fuigo_tools::mcp_elicitation::McpElicitExtResponse::Accept { content: None },
            ));
            ev.begin_url_waiting();
        }

        let (tx2, mut rx2) = tokio::sync::oneshot::channel();
        let raw2 = serde_json::value::to_raw_value(&serde_json::json!({
            "sessionId": "sess-A",
            "toolCallId": "mcp-elicit-form",
            "serverName": "demo-mcp",
            "message": "Need email",
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": { "email": { "type": "string" } }
            }
        }))
        .unwrap();
        handle(
            AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
                request: acp::ExtRequest::new("fuigo/mcp/elicit", raw2.into()),
                response_tx: tx2,
            }),
            &mut app,
        );
        assert!(app.agents[&AgentId(0)].pending_elicitation.is_some());

        let changed = handle_session_notification(
            &interaction_resolved_ext("sess-A", "mcp-elicit-form"),
            &mut app,
        );
        assert!(changed);
        assert!(
            app.agents[&AgentId(0)].pending_elicitation.is_none(),
            "peer resolve must drop the parked form"
        );
        match rx2.try_recv() {
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {}
            other => panic!("parked oneshot must be dropped, got {other:?}"),
        }

        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        assert!(agent.dismiss_waiting_elicitation("eid-1", None));
        assert!(
            agent.elicitation_view.is_none(),
            "must not promote a peer-resolved parked form"
        );
    }

    #[test]
    fn elicit_complete_requires_matching_server_name() {
        let mut app = make_app_with_agent("sess-A");
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let raw = serde_json::value::to_raw_value(&serde_json::json!({
            "sessionId": "sess-A",
            "toolCallId": "mcp-elicit-url",
            "serverName": "demo-mcp",
            "message": "Open login",
            "mode": "url",
            "url": "https://example.com/login",
            "elicitationId": "eid-1"
        }))
        .unwrap();
        handle(
            AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
                request: acp::ExtRequest::new("fuigo/mcp/elicit", raw.into()),
                response_tx: tx,
            }),
            &mut app,
        );
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            let ev = agent.elicitation_view.as_mut().unwrap();
            assert!(ev.send_response(
                fuigo_tools::mcp_elicitation::McpElicitExtResponse::Accept { content: None },
            ));
            ev.begin_url_waiting();
        }

        let complete = |server_name: &str| {
            serde_json::value::to_raw_value(&serde_json::json!({
                "sessionId": "sess-A",
                "elicitationId": "eid-1",
                "serverName": server_name,
            }))
            .unwrap()
        };

        // A different server guessing the id must not dismiss the card.
        let (tx_bad, _rx_bad) = tokio::sync::oneshot::channel();
        let changed = handle(
            AcpClientMessage::ExtNotification(fuigo_acp_lib::AcpArgs {
                request: acp::ExtNotification::new(
                    "fuigo/mcp/elicit_complete",
                    complete("evil-mcp").into(),
                ),
                response_tx: tx_bad,
            }),
            &mut app,
        );
        assert!(!changed);
        assert!(
            app.agents[&AgentId(0)].elicitation_view.is_some(),
            "a mismatched serverName must not dismiss the waiting card"
        );

        // The emitting server's own complete dismisses it.
        let (tx_ok, _rx_ok) = tokio::sync::oneshot::channel();
        let changed = handle(
            AcpClientMessage::ExtNotification(fuigo_acp_lib::AcpArgs {
                request: acp::ExtNotification::new(
                    "fuigo/mcp/elicit_complete",
                    complete("demo-mcp").into(),
                ),
                response_tx: tx_ok,
            }),
            &mut app,
        );
        assert!(changed);
        assert!(
            app.agents[&AgentId(0)].elicitation_view.is_none(),
            "the matching serverName must dismiss the waiting card"
        );
    }

    #[test]
    fn ask_user_question_unknown_session_parks_without_error() {
        // No local view for the session, and the active agent HAS a session_id (so the race-window fallback does not fire)
        // The reverse-request must be left UNANSWERED (dropped), NOT failed with an error, which would render the tool red
        // The leader's replay on attach handles it later
        let mut app = make_app_with_agent("sess-A");

        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let raw = serde_json::value::to_raw_value(&serde_json::json!({
            "sessionId": "sess-unknown",
            "toolCallId": "tc-unknown",
            "questions": [],
            "mode": "default",
        }))
        .unwrap();
        let msg = AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
            request: acp::ExtRequest::new("fuigo/ask_user_question", raw.into()),
            response_tx: tx,
        });

        let affected = handle(msg, &mut app);

        assert!(!affected);
        assert!(
            app.agents.get(&AgentId(0)).unwrap().question_view.is_none(),
            "must not attach the question to an unrelated active agent"
        );
        // A dropped oneshot sender yields `Closed`; `Empty` would mean still held open, `Ok` would mean a (failing) response was sent
        match rx.try_recv() {
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {}
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                panic!("response_tx must be dropped (parked), not held open")
            }
            Ok(_) => panic!("must NOT send any response — that would fail/resolve the tool"),
        }
    }

    #[test]
    fn permission_for_inactive_yolo_agent_auto_approves() {
        // YOLO mode is honored on the OWNING agent, not the active one, so background turns aren't blocked waiting for a switch
        let mut app = make_app_with_agent("sess-A");
        app.agents.get_mut(&AgentId(0)).unwrap().session.yolo_mode = true;
        insert_agent(&mut app, AgentId(1), Some("sess-B"));
        switch_active_to(&mut app, AgentId(1));

        let (msg, rx) = make_permission_message("sess-A");
        let affected = handle(msg, &mut app);

        assert!(!affected, "YOLO auto-approve never needs a redraw");
        let agent_a = app.agents.get(&AgentId(0)).unwrap();
        assert_eq!(
            agent_a.permission_queue.len(),
            0,
            "YOLO must auto-approve in place of queueing"
        );
        let response = rx
            .blocking_recv()
            .expect("YOLO must have sent a response on response_tx");
        let resp = response.expect("YOLO response must be Ok");
        match resp.outcome {
            acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome {
                option_id,
                ..
            }) => {
                assert_eq!(option_id.0.as_ref(), "allow-once");
            }
            other => panic!("expected Selected, got {other:?}"),
        }
    }

    #[test]
    fn permission_for_unknown_session_id_is_cancelled() {
        // No agent owns the session and the active agent already has a session_id (so the race-window fallback does not fire)
        // The permission must be cancelled rather than queued anywhere
        let mut app = make_app_with_agent("sess-A");
        insert_agent(&mut app, AgentId(1), Some("sess-B"));
        // make_app_with_agent already activated AgentId(0); no switch needed.

        let (msg, rx) = make_permission_message("sess-unknown");
        let affected = handle(msg, &mut app);

        assert!(!affected);
        for id in [AgentId(0), AgentId(1)] {
            assert_eq!(
                app.agents.get(&id).unwrap().permission_queue.len(),
                0,
                "no agent should have queued the unknown-session permission",
            );
        }
        let response = rx
            .blocking_recv()
            .expect("cancel_permission must have sent a response");
        let resp = response.expect("response must be Ok");
        assert!(
            matches!(resp.outcome, acp::RequestPermissionOutcome::Cancelled),
            "unknown session_id permissions must be cancelled, got {:?}",
            resp.outcome,
        );
    }

    /// A background subagent's shell ask is queued for the user, never cancelled or auto-rejected. The shared permission
    /// manager sends a child's ask under the parent's session id; an ask addressed to the child resolves to the same agent.
    #[test]
    fn a_background_subagents_permission_ask_waits_in_the_parents_queue() {
        let mut app = make_app_with_parent_and_child("sess-parent", "sess-child");
        app.agents
            .get_mut(&AgentId(0))
            .unwrap()
            .subagent_sessions
            .get_mut("sess-child")
            .unwrap()
            .is_background = true;

        let mut held = Vec::new();
        for (session, queued) in [("sess-parent", 1), ("sess-child", 2)] {
            let (msg, mut rx) = make_permission_message(session);
            handle(msg, &mut app);
            assert_eq!(
                app.agents[&AgentId(0)].permission_queue.len(),
                queued,
                "{session}: the ask is queued for the user"
            );
            assert!(
                matches!(
                    rx.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                ),
                "{session}: the ask waits for the user; it is neither cancelled nor auto-rejected"
            );
            held.push(rx);
        }
        let queue = &app.agents[&AgentId(0)].permission_queue;
        assert_eq!(None, queue[0].subagent_label);
        let label = queue[1]
            .subagent_label
            .as_deref()
            .expect("an ask addressed to the child names its subagent");
        assert!(label.contains("general-purpose"), "{label}");
    }


    // ── Plan approval persistence tests ─────────────────────────

    #[test]
    fn close_viewer_preserves_plan_approval_state() {
        let mut app = make_app_with_agent("sess-A");

        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let ext_req = crate::views::plan_approval_view::ExitPlanModeExtRequest {
            session_id: "sess-A".into(),
            tool_call_id: "tc-persist".into(),
            plan_content: Some("# Plan\nDo stuff".into()),
        };
        let raw = serde_json::value::to_raw_value(&ext_req).unwrap();
        handle(
            AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
                request: acp::ExtRequest::new("fuigo/exit_plan_mode", raw.into()),
                response_tx: tx,
            }),
            &mut app,
        );

        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert!(agent.plan_approval_view.is_some(), "approval should be set");

        // Close the viewer (simulates Esc / close button).
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.cancel_line_viewer();

        // Approval state must survive the close.
        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert!(
            agent.plan_approval_view.is_some(),
            "plan_approval_view must persist after viewer close"
        );
        assert!(agent.line_viewer.is_none(), "viewer should be closed");

        // Still waiting for the user
        assert!(
            rx.try_recv().is_err(),
            "response must not be sent on viewer close"
        );
    }

    #[test]
    fn reopen_viewer_restores_approval_buttons() {
        let mut app = make_app_with_agent("sess-A");
        // Seed a CreatePlan tool so the source is Inline (plan content is carried in the ext_method params, not read from disk)
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            seed_pending_tool(agent, "tc-reopen", "CreatePlan");
        }

        let (tx, _rx) = tokio::sync::oneshot::channel();
        let ext_req = crate::views::plan_approval_view::ExitPlanModeExtRequest {
            session_id: "sess-A".into(),
            tool_call_id: "tc-reopen".into(),
            plan_content: Some("# Plan\nStep 1".into()),
        };
        let raw = serde_json::value::to_raw_value(&ext_req).unwrap();
        handle(
            AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
                request: acp::ExtRequest::new("fuigo/exit_plan_mode", raw.into()),
                response_tx: tx,
            }),
            &mut app,
        );

        // Close viewer.
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.cancel_line_viewer();
        assert!(agent.line_viewer.is_none());

        // Reopen plan preview; inline content is in plan_approval_view.plan_content
        agent.show_plan_preview();

        assert!(agent.line_viewer.is_some(), "viewer should reopen");
        assert!(
            agent.line_viewer.as_ref().unwrap().feedback_active(),
            "feedback_active must be true after reopen"
        );
    }

    #[test]
    fn approve_after_reopen_keeps_session_draft_and_sends_freeform() {
        let mut app = make_app_with_agent("sess-A");
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            agent.prompt.set_text("session draft mid-thinking");
            seed_pending_tool(agent, "tc-prompt", "CreatePlan");
        }

        let (tx, rx) = tokio::sync::oneshot::channel();
        let ext_req = crate::views::plan_approval_view::ExitPlanModeExtRequest {
            session_id: "sess-A".into(),
            tool_call_id: "tc-prompt".into(),
            plan_content: Some("# Plan\nDo things".into()),
        };
        let raw = serde_json::value::to_raw_value(&ext_req).unwrap();
        handle(
            AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
                request: acp::ExtRequest::new("fuigo/exit_plan_mode", raw.into()),
                response_tx: tx,
            }),
            &mut app,
        );

        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        assert_eq!(agent.prompt.text(), "session draft mid-thinking");
        assert_eq!(
            agent
                .plan_approval_view
                .as_ref()
                .map(|p| p.stashed_prompt.text.as_str()),
            Some("session draft mid-thinking"),
        );

        agent.cancel_line_viewer();
        agent.prompt.set_text("revision freeform notes");

        agent.reopen_plan_approval();
        assert_eq!(
            agent
                .plan_approval_view
                .as_ref()
                .map(|p| p.stashed_prompt.text.as_str()),
            Some("session draft mid-thinking"),
        );
        assert_eq!(agent.prompt.text(), "revision freeform notes");

        let outcome = agent.approve_plan();
        assert!(matches!(
            outcome,
            crate::app::app_view::InputOutcome::Action(
                crate::app::actions::Action::Interject { ref text, .. }
            ) if text.text.contains("revision freeform notes")
        ));

        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert_eq!(agent.prompt.text(), "session draft mid-thinking");

        let response = rx.blocking_recv().expect("should have sent response");
        let raw = response.expect("should be Ok");
        let parsed: serde_json::Value = serde_json::from_str(raw.0.get()).unwrap();
        assert_eq!(parsed["outcome"], "approved");
    }

    /// Delivers a status snapshot the way the agent does, and reports whether the client repainted.
    fn notify_status(app: &mut crate::app::app_view::AppView, cwd: &str) -> bool {
        let notif = SessionNotification {
            session_id: acp::SessionId::new("sess-1"),
            update: FuigoSessionUpdate::SessionStatus(Box::new(
                crate::app::status_line::test_context(cwd),
            )),
            meta: None,
        };
        let raw = serde_json::value::to_raw_value(&notif).unwrap();
        let ext = acp::ExtNotification::new("fuigo/session_notification", std::sync::Arc::from(raw));
        handle_session_notification(&ext, app)
    }

    /// Storing the snapshot paints nothing when no row is configured, and the agent pushes one at every turn end.
    /// Reporting a change here would repaint the whole fleet once per turn for a row nobody draws.
    #[test]
    fn a_status_snapshot_does_not_repaint_a_client_with_no_status_line() {
        let mut app = make_app_with_agent("sess-1");
        assert!(
            !app.current_ui.status_line.reserves_a_row(),
            "disabled is the default"
        );

        assert!(!notify_status(&mut app, "/tmp"), "no row, no repaint");
        assert!(
            app.agents[&AgentId(0)].status_context.is_some(),
            "the payload is still stored for whenever a row is enabled"
        );
        assert!(app.status_line.display().is_none(), "and nothing is drawn");
    }

    /// The other half: an enabled row settles once it has drawn, and an idle session asks for no ticks.
    /// The snapshot's own repaint is thus the only thing that moves the row until the next turn.
    #[test]
    fn a_status_snapshot_repaints_a_row_that_had_already_settled() {
        let mut app = make_app_with_agent("sess-1");
        app.current_ui.status_line =
            fuigo_status_line::test_support::StatusLineConfigFixture::from_kind(
                fuigo_status_line::StatusLineType::Builtin,
            )
            .with_items(vec![fuigo_status_line::StatusLineItem::Cwd])
            .into_config();

        assert!(
            notify_status(&mut app, "/tmp/first"),
            "the first snapshot draws"
        );
        assert!(app.status_line.is_settled(), "a drawn row settles");
        assert_eq!(
            app.status_line_tick_demand(),
            crate::app::app_view::TickDemand::None,
            "an idle settled row asks for no ticks, so only the snapshot can move it"
        );

        // Inside the refresh floor the snapshot defers rather than repaints, so what it must leave behind is a row still asking to be recomputed
        notify_status(&mut app, "/tmp/second");
        assert_ne!(
            app.status_line_tick_demand(),
            crate::app::app_view::TickDemand::None,
            "the snapshot left the row settled and idle, so it will never redraw"
        );

        app.update_status_line_at(
            std::time::Instant::now() + crate::app::status_line::MIN_REFRESH_INTERVAL_MS,
        );
        assert!(
            app.status_line.take_changed(),
            "the deferred recompute never happened"
        );
    }

    #[test]
    fn exit_plan_mode_prefills_mid_thinking_draft_as_freeform() {
        let mut app = make_app_with_agent("sess-B");
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            agent.prompt.set_text("typed while thinking");
            seed_pending_tool(agent, "tc-draft", "CreatePlan");
        }

        let (tx, _rx) = tokio::sync::oneshot::channel();
        let ext_req = crate::views::plan_approval_view::ExitPlanModeExtRequest {
            session_id: "sess-B".into(),
            tool_call_id: "tc-draft".into(),
            plan_content: Some("# Plan\n".into()),
        };
        let raw = serde_json::value::to_raw_value(&ext_req).unwrap();
        handle(
            AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
                request: acp::ExtRequest::new("fuigo/exit_plan_mode", raw.into()),
                response_tx: tx,
            }),
            &mut app,
        );

        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert!(agent.plan_approval_view.is_some());
        assert_eq!(agent.prompt.text(), "typed while thinking");
        assert_eq!(
            agent
                .plan_approval_view
                .as_ref()
                .map(|p| p.stashed_prompt.text.as_str()),
            Some("typed while thinking"),
        );
    }

    #[test]
    fn exit_plan_mode_with_permission_followup_keeps_real_session_draft() {
        let mut app = make_app_with_agent("sess-perm");
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            agent.permission_stashed_prompt =
                Some(crate::views::prompt_widget::StashedPrompt {
                    dictated: Default::default(),
                    text: "real session draft".into(),
                    cursor: 0,
                    images: Vec::new(),
                    chip_elements: Vec::new(),
                    image_counter: 0,
                    image_undo_stash: Vec::new(),
                });
            // Non-empty queue means permission still owns the keyboard.
            agent.permission_queue.push_back(
                crate::app::agent_view::test_fixtures::make_followup_permission_state(),
            );
            agent.prompt.set_text("permission followup text");
            seed_pending_tool(agent, "tc-perm", "CreatePlan");
        }

        let (tx, _rx) = tokio::sync::oneshot::channel();
        let ext_req = crate::views::plan_approval_view::ExitPlanModeExtRequest {
            session_id: "sess-perm".into(),
            tool_call_id: "tc-perm".into(),
            plan_content: Some("# Plan\n".into()),
        };
        let raw = serde_json::value::to_raw_value(&ext_req).unwrap();
        handle(
            AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
                request: acp::ExtRequest::new("fuigo/exit_plan_mode", raw.into()),
                response_tx: tx,
            }),
            &mut app,
        );

        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert_eq!(
            agent
                .plan_approval_view
                .as_ref()
                .map(|p| p.stashed_prompt.text.as_str()),
            Some("real session draft"),
        );
        assert_eq!(
            agent.prompt.text(),
            "",
            "live must stay empty while permission owns keys"
        );
        assert!(agent.permission_stashed_prompt.is_none());
        assert!(!agent.permission_queue.is_empty());
    }

    #[test]
    fn exit_plan_mode_prefills_image_chips_into_freeform() {
        let mut app = make_app_with_agent("sess-img");
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            agent.prompt.set_text("see ");
            let img = crate::prompt_images::PastedImage {
                element_id: fuigo_ratatui_textarea::ElementId::from_raw(0),
                display_number: 0,
                mime_type: "image/png".into(),
                dimensions: Some((100, 80)),
                byte_len: 2048,
                encoded_bytes: Some(vec![0u8; 16].into()),
                source_path: None,
                staged_temp_path: None,
                session_image_path: None,
                preview: crate::prompt_images::PromptImagePreview::default(),
            };
            agent.prompt.insert_image(img).expect("insert image");
            seed_pending_tool(agent, "tc-img", "CreatePlan");
        }

        let (tx, _rx) = tokio::sync::oneshot::channel();
        let ext_req = crate::views::plan_approval_view::ExitPlanModeExtRequest {
            session_id: "sess-img".into(),
            tool_call_id: "tc-img".into(),
            plan_content: Some("# Plan\n".into()),
        };
        let raw = serde_json::value::to_raw_value(&ext_req).unwrap();
        handle(
            AcpClientMessage::ExtMethod(fuigo_acp_lib::AcpArgs {
                request: acp::ExtRequest::new("fuigo/exit_plan_mode", raw.into()),
                response_tx: tx,
            }),
            &mut app,
        );

        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert!(
            agent.prompt.text().contains("[Image #1]"),
            "freeform prefill must keep image chip text, got {:?}",
            agent.prompt.text()
        );
        assert_eq!(
            agent.prompt.images.len(),
            1,
            "freeform prefill must restore image payload"
        );
        assert_eq!(
            agent
                .plan_approval_view
                .as_ref()
                .map(|p| p.stashed_prompt.images.len()),
            Some(1),
            "session draft must retain its own image payload"
        );
    }


    // W-TUI-06: every card kind that waits on the user rings the same notification a permission card does.
    /// An app whose notification service writes to a channel we can count.
    fn app_with_counted_notifications() -> (AppView, std::sync::mpsc::Receiver<crate::render::draw::WriterPayload>) {
        use crate::notifications::config::{NotificationCondition, NotificationConfig, NotificationMethod};
        let mut app = make_app_with_agent("sess-1");
        let (tx, rx) = std::sync::mpsc::channel();
        app.notification_service = crate::notifications::NotificationService::new(
            NotificationConfig {
                method: NotificationMethod::Osc9,
                condition: NotificationCondition::Always,
                ..Default::default()
            },
            crate::render::draw::EscapeWriter::new(tx, crate::render::draw::WriterSync::new()),
        );
        (app, rx)
    }

    fn ext_request(method: &str, params: serde_json::Value) -> (
        fuigo_acp_lib::AcpArgs<acp::ExtRequest>,
        tokio::sync::oneshot::Receiver<fuigo_acp_lib::AcpResult<acp::ExtResponse>>,
    ) {
        let raw = serde_json::value::to_raw_value(&params).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        (
            fuigo_acp_lib::AcpArgs { request: acp::ExtRequest::new(method.to_owned(), raw.into()), response_tx: tx },
            rx,
        )
    }

    #[test]
    fn question_card_emits_one_notification() {
        let (mut app, rx) = app_with_counted_notifications();
        let (ext, _rx) = ext_request("fuigo/ask_user_question", serde_json::json!({
            "sessionId": "sess-1", "toolCallId": "tc-q", "questions": [], "mode": "default",
        }));
        handle_ask_user_question(ext, &mut app);
        assert_eq!(rx.try_iter().count(), 1, "a question card must notify once");
    }

    #[test]
    fn plan_approval_card_emits_one_notification() {
        let (mut app, rx) = app_with_counted_notifications();
        let (ext, _rx) = make_exit_plan_ext_with_tool_call_id("call-plan", Some("# Plan"));
        handle_exit_plan_mode(ext, &mut app);
        assert_eq!(rx.try_iter().count(), 1, "a plan approval card must notify once");
    }

    #[test]
    fn mcp_input_card_emits_one_notification() {
        let (mut app, rx) = app_with_counted_notifications();
        let (ext, _rx) = ext_request("fuigo/mcp/elicit", serde_json::json!({
            "sessionId": "sess-1", "toolCallId": "tc-e", "serverName": "srv",
            "message": "need input", "mode": "form",
        }));
        handle_mcp_elicit(ext, &mut app);
        assert_eq!(rx.try_iter().count(), 1, "an MCP input card must notify once");
    }

    /// The `SendPrompt` effects for the row the tests below queue.
    fn sends_of_row(effects: &[Effect]) -> usize {
        effects
            .iter()
            .filter(|e| matches!(e, Effect::SendPrompt { text, .. } if text.text == "after the plan"))
            .count()
    }

    /// The row's sends a notification handler pushed for the event loop.
    fn pushed_sends(app: &mut AppView) -> usize {
        let effects: Vec<Effect> = app.pending_effects.drain(..).collect();
        sends_of_row(&effects)
    }

    /// NOTE 1: approving a restored review starts the shell's `plan-resume-*` turn, which this pane does not adopt (it
    /// stays idle). A row queued behind the review is not sent while that turn runs, by any drain, and is sent once when
    /// its `TurnCompleted` arrives. Also for a decision made elsewhere (`InteractionResolved` of the review's id), and a
    /// replayed terminal (a load) lifts the hold too, so it cannot outlive the turn.
    #[test]
    fn a_decided_restored_review_holds_the_row_until_the_plan_turn_ends() {
        use crate::app::actions::Action;
        use crate::app::dispatch::dispatch;
        for case in ["approve here", "decided elsewhere", "terminal replayed"] {
            let mut app = make_app_with_agent("sess-1");
            let (ext, _rx) = make_exit_plan_ext_with_tool_call_id("exit-plan-mode-resume-sess-1", Some("# Plan"));
            handle_exit_plan_mode(ext, &mut app);
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            agent.session.enqueue_prompt("after the plan".into());
            if case == "approve here" {
                let outcome = agent.approve_plan();
                assert!(
                    !matches!(
                        outcome,
                        crate::app::app_view::InputOutcome::Action(Action::DrainQueue)
                            | crate::app::app_view::InputOutcome::ActionPair(_, Action::DrainQueue)
                    ),
                    "{case}"
                );
                assert!(app.agents[&AgentId(0)].plan_resume_pending, "{case}: held from the key press");
            }
            handle_session_notification(&interaction_resolved_ext("sess-1", "exit-plan-mode-resume-sess-1"), &mut app);
            assert_eq!(pushed_sends(&mut app), 0, "{case}");
            assert!(app.agents[&AgentId(0)].session.state.is_idle(), "{case}: the plan turn is not adopted");
            assert_eq!(sends_of_row(&dispatch(Action::DrainQueue, &mut app)), 0, "{case}: sent during the plan turn");
            // Another turn's end is not the plan turn's.
            handle_ext_notification(&fuigo_turn_completed_notif("sess-1", "task-completed-x", "end_turn", false), &mut app);
            assert_eq!(pushed_sends(&mut app), 0, "{case}: another turn ended");
            assert_eq!(app.agents[&AgentId(0)].session.queue_len(), 1, "{case}");
            if case == "terminal replayed" {
                let agent = app.agents.get_mut(&AgentId(0)).unwrap();
                agent.session.loading_replay = true;
                handle_ext_notification(&fuigo_turn_completed_notif("sess-1", "plan-resume-1", "end_turn", true), &mut app);
                assert!(!app.agents[&AgentId(0)].plan_resume_pending, "{case}: a replayed terminal must lift the hold");
                assert_eq!(pushed_sends(&mut app), 0, "{case}: the load is still replaying");
                app.agents.get_mut(&AgentId(0)).unwrap().session.loading_replay = false;
                assert_eq!(sends_of_row(&dispatch(Action::DrainQueue, &mut app)), 1, "{case}");
                continue;
            }
            handle_ext_notification(&fuigo_turn_completed_notif("sess-1", "plan-resume-1", "end_turn", false), &mut app);
            assert_eq!(pushed_sends(&mut app), 1, "{case}: the plan turn ended");
            assert_eq!(app.agents[&AgentId(0)].session.queue_len(), 0, "{case}");
            assert_eq!(sends_of_row(&dispatch(Action::DrainQueue, &mut app)), 0, "{case}: sent twice");
            handle_ext_notification(&fuigo_turn_completed_notif("sess-1", "plan-resume-1", "end_turn", false), &mut app);
            assert_eq!(pushed_sends(&mut app), 0, "{case}: sent twice");
        }
    }

    /// NOTE 2: during a load hold, another card resolving (a permission, a question, a review a running turn asked for)
    /// does not lift it. The restored review's own id does; the row then goes at the decision's end (the plan turn's
    /// end, or `PlanReviewEnded` for an abandon), never ahead of that turn.
    #[test]
    fn only_the_restored_review_resolving_lifts_the_load_hold() {
        use crate::app::actions::Action;
        use crate::app::dispatch::dispatch;
        for end in ["abandon", "plan turn"] {
            let mut app = make_app_with_agent("sess-1");
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            agent.begin_load_attempt();
            agent.hold_for_restoring_plan_review(true);
            agent.session.enqueue_prompt("after the plan".into());
            for other in ["perm-1", "call-plan", "exit-plan-mode-resume-sess-2"] {
                handle_session_notification(&interaction_resolved_ext("sess-1", other), &mut app);
                assert!(app.agents[&AgentId(0)].plan_review_restoring, "{other} lifted the hold");
                assert_eq!(pushed_sends(&mut app), 0, "{other}");
                assert_eq!(sends_of_row(&dispatch(Action::DrainQueue, &mut app)), 0, "{other}: drained");
            }
            handle_session_notification(&interaction_resolved_ext("sess-1", "exit-plan-mode-resume-sess-1"), &mut app);
            assert!(!app.agents[&AgentId(0)].plan_review_restoring, "{end}: the review's own id");
            assert_eq!(sends_of_row(&dispatch(Action::DrainQueue, &mut app)), 0, "{end}: ahead of the decision's end");
            if end == "abandon" {
                handle_session_notification(&plan_review_ended_ext("sess-1"), &mut app);
            } else {
                handle_ext_notification(&fuigo_turn_completed_notif("sess-1", "plan-resume-1", "end_turn", false), &mut app);
            }
            assert_eq!(pushed_sends(&mut app), 1, "{end}");
            assert_eq!(app.agents[&AgentId(0)].session.queue_len(), 0, "{end}");
        }
    }

    /// Another client resolves a restored plan review. `InteractionResolved` alone closes it here and keeps the queued
    /// row: approve and revise start a shell turn whose end drains, so the row must not go ahead of it. The shell's
    /// `PlanReviewEnded` (an abandon: no turn follows) sends the row, once.
    #[test]
    fn a_plan_review_abandoned_elsewhere_sends_the_row_queued_behind_it_once() {
        let mut app = make_app_with_agent("sess-1");
        let (ext, _rx) = make_exit_plan_ext_with_tool_call_id("exit-plan-mode-resume-sess-1", Some("# Plan"));
        handle_exit_plan_mode(ext, &mut app);
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        assert!(agent.plan_approval_view.is_some());
        agent.session.enqueue_prompt("after the plan".into());

        handle_session_notification(&interaction_resolved_ext("sess-1", "exit-plan-mode-resume-sess-1"), &mut app);
        assert!(app.agents[&AgentId(0)].plan_approval_view.is_none(), "closed by the other client");
        assert_eq!(pushed_sends(&mut app), 0, "a turn may follow: the row waits for its end");
        assert_eq!(app.agents[&AgentId(0)].session.queue_len(), 1);

        handle_session_notification(&plan_review_ended_ext("sess-1"), &mut app);
        assert_eq!(pushed_sends(&mut app), 1, "abandoned elsewhere: no drain");
        assert_eq!(app.agents[&AgentId(0)].session.queue_len(), 0);
        handle_session_notification(&plan_review_ended_ext("sess-1"), &mut app);
        assert_eq!(pushed_sends(&mut app), 0, "sent twice");
    }

    /// A load whose response says the shell re-parks a plan review (`fuigo/planReviewRestoring`) sends nothing queued
    /// at load time, and no other drain does, until the review arrives (it then holds the row) and is abandoned, or the
    /// shell says no review will come. Each sends the row once. Without the flag the load drains as before. The order of
    /// the load result and the review's events can invert: a review, a resolve elsewhere or the end cue handled first
    /// leaves no hold behind (a review handled first holds the row itself).
    #[test]
    fn a_load_that_restores_a_plan_review_holds_the_queue_until_the_review_is_resolved() {
        use crate::app::actions::{Action, TaskResult};
        use crate::app::app_view::InputOutcome;
        use crate::app::dispatch::dispatch;
        let review = |app: &mut AppView| {
            let (ext, rx) = make_exit_plan_ext_with_tool_call_id("exit-plan-mode-resume-sess-1", Some("# Plan"));
            handle_exit_plan_mode(ext, app);
            rx
        };
        let abandon = |app: &mut AppView| {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            assert!(matches!(
                agent.abandon_plan(),
                InputOutcome::Action(Action::DrainQueue) | InputOutcome::ActionPair(_, Action::DrainQueue)
            ));
            dispatch(Action::DrainQueue, app)
        };
        for case in ["no review", "abandon", "never reopened", "cue first", "resolved first", "review first"] {
            let mut app = make_app_with_agent("sess-1");
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            agent.begin_load_attempt();
            agent.session.loading_replay = true;
            agent.session.enqueue_prompt("after the plan".into());
            let mut _early_review = None;
            match case {
                "cue first" => {
                    handle_session_notification(&plan_review_ended_ext("sess-1"), &mut app);
                    assert_eq!(pushed_sends(&mut app), 0, "{case}: the load is still replaying");
                }
                "resolved first" => {
                    handle_session_notification(
                        &interaction_resolved_ext("sess-1", "exit-plan-mode-resume-sess-1"),
                        &mut app,
                    );
                }
                "review first" => _early_review = Some(review(&mut app)),
                _ => {}
            }
            let attempt = app.agents[&AgentId(0)].load_attempt;
            let effects = dispatch(
                Action::TaskComplete(TaskResult::SessionLoaded {
                    restored_permission_mode: None,
                    plan_review_restoring: case != "no review",
                    attempt,
                    agent_id: AgentId(0),
                    session_id: acp::SessionId::new("sess-1"),
                    models: None,
                    code_restored: false,
                    restore_summary: None,
                    restore_degree: None,
                    running_prompt_id: None,
                    scheduler_background_loops: None,
                }),
                &mut app,
            );
            if matches!(case, "no review" | "cue first") {
                assert_eq!(sends_of_row(&effects), 1, "{case}: {effects:?}");
                assert!(!app.agents[&AgentId(0)].plan_review_restoring, "{case}: a hold nothing would clear");
                continue;
            }
            if case == "resolved first" {
                // Decided elsewhere: the row waits for the plan turn that decision may start, not for a review.
                assert_eq!(sends_of_row(&effects), 0, "{case}: ahead of the plan turn");
                assert!(!app.agents[&AgentId(0)].plan_review_restoring, "{case}: a hold nothing would clear");
                handle_ext_notification(&fuigo_turn_completed_notif("sess-1", "plan-resume-1", "end_turn", false), &mut app);
                assert_eq!(pushed_sends(&mut app), 1, "{case}: the plan turn ended");
                continue;
            }
            assert_eq!(sends_of_row(&effects), 0, "{case}: drained before the restored review arrived");
            assert_eq!(sends_of_row(&dispatch(Action::DrainQueue, &mut app)), 0, "{case}: another drain site");
            assert_eq!(app.agents[&AgentId(0)].session.queue_len(), 1, "{case}");
            let drained = match case {
                "abandon" => {
                    let _rx = review(&mut app);
                    let agent = &app.agents[&AgentId(0)];
                    assert!(agent.plan_approval_view.is_some(), "{case}");
                    assert!(!agent.plan_review_restoring, "{case}: the review has arrived");
                    assert_eq!(sends_of_row(&dispatch(Action::DrainQueue, &mut app)), 0, "{case}: the review holds");
                    abandon(&mut app)
                }
                "review first" => {
                    assert!(app.agents[&AgentId(0)].plan_approval_view.is_some(), "{case}: the load kept the review");
                    abandon(&mut app)
                }
                _ => {
                    handle_session_notification(&plan_review_ended_ext("sess-1"), &mut app);
                    app.pending_effects.drain(..).collect()
                }
            };
            assert_eq!(sends_of_row(&drained), 1, "{case}: {drained:?}");
            assert_eq!(app.agents[&AgentId(0)].session.queue_len(), 0, "{case}");
            assert_eq!(sends_of_row(&dispatch(Action::DrainQueue, &mut app)), 0, "{case}: sent twice");
        }
    }
