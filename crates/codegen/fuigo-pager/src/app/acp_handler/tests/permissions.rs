#![cfg_attr(rustfmt, rustfmt::skip)]
    use super::*;

    #[test]
    fn mcp_args_lines_extracts_planned_tool_input() {
        for variant in ["UseTool", "MCPTool"] {
            let req = permission_req_with_raw_input(Some(serde_json::json!({
                "variant": variant,
                "tool_name": "jira__AddjiraComment",
                "tool_input": {"issue": "ABC-123", "body": "hello"},
            })));
            let lines = mcp_args_lines(&req);
            let joined = lines.join("\n");
            assert!(
                joined.contains("\"issue\": \"ABC-123\""),
                "{variant}: {joined}"
            );
            assert!(
                joined.contains("\"body\": \"hello\""),
                "{variant}: {joined}"
            );
        }
    }

    #[test]
    fn mcp_args_lines_empty_for_non_mcp_shapes() {
        for raw in [
            None,
            Some(serde_json::json!({"variant": "Bash", "command": "ls", "description": "d"})),
            Some(serde_json::json!({"command": "rm -rf /"})),
            Some(serde_json::json!({"file_path": "/tmp/x"})),
            Some(serde_json::json!("not-an-object")),
        ] {
            let req = permission_req_with_raw_input(raw.clone());
            assert!(
                mcp_args_lines(&req).is_empty(),
                "expected empty for {raw:?}"
            );
        }
    }

    #[test]
    fn mcp_args_lines_empty_for_missing_or_null_input() {
        for raw in [
            serde_json::json!({"variant": "UseTool", "tool_name": "t"}),
            serde_json::json!({"variant": "UseTool", "tool_name": "t", "tool_input": null}),
        ] {
            let req = permission_req_with_raw_input(Some(raw));
            assert!(mcp_args_lines(&req).is_empty());
        }
    }

    #[test]
    fn mcp_args_lines_caps_line_length() {
        let req = permission_req_with_raw_input(Some(serde_json::json!({
            "variant": "UseTool",
            "tool_name": "t",
            "tool_input": {"blob": "é".repeat(MCP_ARGS_MAX_LINE_CHARS * 2)},
        })));
        let lines = mcp_args_lines(&req);
        let long = lines
            .iter()
            .find(|l| l.contains("é"))
            .expect("blob line present");
        assert_eq!(long.chars().count(), MCP_ARGS_MAX_LINE_CHARS + 1);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn mcp_args_lines_caps_stored_lines() {
        let big: serde_json::Map<String, serde_json::Value> = (0..MCP_ARGS_MAX_LINES + 50)
            .map(|i| (format!("k{i:04}"), serde_json::Value::from(i)))
            .collect();
        let req = permission_req_with_raw_input(Some(serde_json::json!({
            "variant": "UseTool",
            "tool_name": "t",
            "tool_input": big,
        })));
        let lines = mcp_args_lines(&req);
        assert_eq!(lines.len(), MCP_ARGS_MAX_LINES + 1);
        let last = lines.last().unwrap();
        assert!(
            last.starts_with("… (+") && last.ends_with(" more lines)"),
            "unexpected tail: {last}"
        );
    }

    fn hook_ask_permission_req(
        raw_input: serde_json::Value,
        title: &str,
        options: Vec<acp::PermissionOption>,
    ) -> acp::RequestPermissionRequest {
        let ask = fuigo_workspace::permission::HookAsk {
            hook_name: "guard".to_owned(),
            reason: Some("confirm this".to_owned()),
        };
        let mut meta = serde_json::Map::new();
        meta.insert(
            fuigo_workspace::permission::HOOK_ASK_META_KEY.to_owned(),
            serde_json::to_value(&ask).unwrap(),
        );
        let fields = acp::ToolCallUpdateFields::new()
            .raw_input(Some(raw_input))
            .title(Some(ask.prompt_header(title)));
        acp::RequestPermissionRequest::new(
            acp::SessionId::new(std::sync::Arc::from("s1")),
            acp::ToolCallUpdate::new(acp::ToolCallId::new(std::sync::Arc::from("call-1")), fields),
            options,
        )
        .meta(Some(meta))
    }

    fn allow_all_edits_option() -> acp::PermissionOption {
        acp::PermissionOption::new(
            acp::PermissionOptionId::new(std::sync::Arc::from("allow-edits-session")),
            "Yes, allow all edits this session".to_string(),
            acp::PermissionOptionKind::AllowAlways,
        )
    }

    /// P165: a side-effecting tool prompt (scheduler, workflow, media) renders with its own title, never as a shell command.
    #[test]
    fn side_effecting_tool_prompt_renders_its_title() {
        for (raw_input, acp_title, expected_title) in [
            (
                serde_json::json!({"variant": "SchedulerCreate", "prompt": "run the report", "interval": "5m", "recurring": true}),
                "Create scheduled task (every 5m)",
                "Allow Create scheduled task (every 5m)?",
            ),
            (
                serde_json::json!({"variant": "Workflow", "source": {"type": "name", "name": "ship"}}),
                "Workflow: ship",
                "Allow Workflow: ship?",
            ),
            (
                serde_json::json!({"variant": "ImageGen", "prompt": "a cat", "aspect_ratio": "1:1"}),
                "imagine: a cat",
                "Allow imagine: a cat?",
            ),
        ] {
            let fields = acp::ToolCallUpdateFields::new()
                .raw_input(Some(raw_input))
                .title(Some(acp_title.to_owned()))
                .kind(Some(acp::ToolKind::Other));
            let req = acp::RequestPermissionRequest::new(
                acp::SessionId::new(std::sync::Arc::from("s1")),
                acp::ToolCallUpdate::new(acp::ToolCallId::new(std::sync::Arc::from("call-1")), fields),
                vec![
                    acp::PermissionOption::new(
                        acp::PermissionOptionId::new(std::sync::Arc::from("allow-once")),
                        "Yes, allow once".to_string(),
                        acp::PermissionOptionKind::AllowOnce,
                    ),
                    acp::PermissionOption::new(
                        acp::PermissionOptionId::new(std::sync::Arc::from("reject-once")),
                        "No".to_string(),
                        acp::PermissionOptionKind::RejectOnce,
                    ),
                ],
            );
            let (title, description, command) = build_permission_display(&req, None);
            assert_eq!(title, expected_title);
            assert_eq!(command, None, "{acp_title} is not a shell command");
            assert!(description.is_empty(), "{acp_title}: {description:?}");
        }
    }

    #[test]
    fn hook_ask_is_the_first_description_line_on_every_prompt_shape() {
        let ask_line = "hook 'guard' asks: confirm this";
        for (raw_input, acp_title, options, expected_title, expected_command) in [
            (
                serde_json::json!({"command": "rm -rf /tmp/x", "description": "Clean tmp"}),
                "Execute `rm -rf /tmp/x`",
                vec![],
                "Clean tmp",
                Some("rm -rf /tmp/x"),
            ),
            (
                serde_json::json!({"file_path": "/tmp/x.rs", "old_string": "a", "new_string": "b"}),
                "Edit /tmp/x.rs",
                vec![allow_all_edits_option()],
                "Allow Edit to /tmp/x.rs?",
                None,
            ),
            (
                serde_json::json!({"target_file": "/tmp/x.rs"}),
                "Read `/tmp/x.rs`",
                vec![],
                "Allow Read `/tmp/x.rs`?",
                None,
            ),
            (
                serde_json::json!({"cmd": "ls -la"}),
                "Execute `ls -la`",
                vec![],
                "Allow Execute?",
                Some("ls -la"),
            ),
        ] {
            let req = hook_ask_permission_req(raw_input, acp_title, options);
            let (title, description, command) = build_permission_display(&req, None);
            assert_eq!(title, expected_title);
            assert_eq!(command.as_deref(), expected_command);
            assert_eq!(description.first().map(String::as_str), Some(ask_line));
        }
    }

    /// A write that would replace a file shows what is there now, so the user can see what they are about to lose.
    #[test]
    fn write_approval_card_shows_the_contents_it_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let body: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        std::fs::write(dir.path().join("notes.txt"), &body).unwrap();
        let write = |file: &str| serde_json::json!({"file_path": file, "content": "fresh"});

        // Relative paths resolve against the session directory
        let lines = existing_contents_lines(&write("notes.txt"), dir.path());
        assert_eq!(lines[0], "Replaces existing contents (20 lines):");
        assert_eq!(lines[1], "line 1");
        assert_eq!(lines[12], "line 12");
        assert_eq!(lines.last().map(String::as_str), Some("… (+8 more lines)"));
        assert_eq!(lines.len(), 1 + 12 + 1);

        // A new file replaces nothing; an edit (old_string) is shown as a diff elsewhere
        assert!(existing_contents_lines(&write("missing.txt"), dir.path()).is_empty());
        let edit = serde_json::json!({"file_path": "notes.txt", "old_string": "a", "new_string": "b"});
        assert!(existing_contents_lines(&edit, dir.path()).is_empty());

        // Empty, short, and binary-ish files
        std::fs::write(dir.path().join("empty.txt"), "").unwrap();
        assert_eq!(
            existing_contents_lines(&write("empty.txt"), dir.path()),
            ["Replaces an empty file."]
        );
        std::fs::write(dir.path().join("t.txt"), "a\tb\x1b[31mc").unwrap();
        let lines = existing_contents_lines(&write("t.txt"), dir.path());
        assert_eq!(lines, ["Replaces existing contents (1 line):", "a    b[31mc"]);

        // The queued card carries it
        let mut agent = make_agent(Some("s1"));
        agent.session.cwd = dir.path().to_path_buf();
        let (response_tx, _rx) = tokio::sync::oneshot::channel();
        enqueue_permission(
            fuigo_acp_lib::AcpArgs {
                request: permission_req_with_raw_input(Some(write("notes.txt"))),
                response_tx,
            },
            &mut agent,
        );
        let card = agent.permission_queue.front().expect("queued card");
        assert!(
            card.description.iter().any(|l| l.starts_with("Replaces existing contents (20 lines)")),
            "{:?}",
            card.description
        );
    }

    /// W-TUI-74: auto mode's reason is on the card once Ctrl+F expands it, scrubbed, and never in the title or options.
    #[test]
    fn auto_review_reason_shows_on_the_expanded_card() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        for (meta, line) in [
            (
                serde_json::json!({"trigger": "auto_classifier_deny", "reason": "touches \u{1b}[31m~/.ssh"}),
                "Auto-review: touches",
            ),
            (
                serde_json::json!({"trigger": "auto_classifier_timeout"}),
                "Auto-review: auto classifier timeout",
            ),
        ] {
            let mut agent = make_agent(Some("s1"));
            let mut request = permission_req_with_raw_input(None);
            request.meta = serde_json::json!({"autoReview": meta}).as_object().cloned();
            let (response_tx, _rx) = tokio::sync::oneshot::channel();
            enqueue_permission(
                fuigo_acp_lib::AcpArgs {
                    request,
                    response_tx,
                },
                &mut agent,
            );
            let draw = |agent: &mut AgentView| {
                let area = ratatui::layout::Rect::new(0, 0, 90, 30);
                let mut buf = ratatui::buffer::Buffer::empty(area);
                agent.draw(
                    area,
                    &mut buf,
                    &crate::actions::ActionRegistry::defaults(),
                    &mut crate::scrollback::render::ScratchBuffer::new(),
                    None,
                    false,
                    crate::app::agent_view::BannerSlotParams::none(),
                    &crate::app::bundle::BundleState::default(),
                    false,
                    false,
                    &mut Vec::new(),
                    crate::app::agent_view::AppRenderParams::default(),
                );
                buf.content.iter().map(|c| c.symbol()).collect::<String>()
            };
            assert!(!draw(&mut agent).contains("Auto-review"));
            agent.handle_input(
                &Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
                &crate::actions::ActionRegistry::defaults(),
            );
            let screen = draw(&mut agent);
            assert!(screen.contains(line), "{screen}");
            assert!(!screen.contains('\u{1b}'));
        }
    }

    /// A hook that asks about a web search or a file deletion is named on the approval card, like it is for the other shapes.
    #[test]
    fn hook_ask_names_the_hook_on_web_search_and_file_delete_cards() {
        let ask_line = "hook 'guard' asks: confirm this";
        for (raw_input, acp_title, expected_title) in [
            (
                serde_json::json!({"query": "rust lifetimes"}),
                "Search the web for rust lifetimes",
                "Allow Search the web for rust lifetimes?",
            ),
            (
                serde_json::json!({"file_path": "/tmp/old.rs"}),
                "Delete /tmp/old.rs",
                "Allow Delete /tmp/old.rs?",
            ),
        ] {
            let req = hook_ask_permission_req(raw_input, acp_title, vec![]);
            let (title, description, command) = build_permission_display(&req, None);
            assert_eq!(title, expected_title);
            assert_eq!(command, None);
            assert_eq!(
                description.first().map(String::as_str),
                Some(ask_line),
                "{acp_title}: {description:?}"
            );
        }
    }

    #[test]
    fn recap_fills_uncommitted_spinner_in_place() {
        let mut agent = make_agent(Some("s1"));
        let spinner = agent
            .scrollback
            .push(crate::scrollback::entry::ScrollbackEntry::running(
                recap_block(""),
            ));
        agent.pending_recap_entry = Some(spinner);

        apply_recap_block(&mut agent, false, recap_block("THE RECAP"));

        assert_eq!(agent.scrollback.len(), 1, "filled in place, not appended");
        let entry = agent.scrollback.get_by_id(spinner).expect("entry kept");
        assert!(!entry.is_running, "spinner animation stopped");
        assert!(agent.pending_recap_entry.is_none());
    }

    #[test]
    fn recap_reprints_fresh_block_when_spinner_already_committed() {
        let mut agent = make_agent(Some("s1"));
        let spinner = agent
            .scrollback
            .push(crate::scrollback::entry::ScrollbackEntry::running(
                recap_block(""),
            ));
        agent.pending_recap_entry = Some(spinner);
        agent.scrollback.finish_running(spinner);
        agent.scrollback.mark_committed(0);
        agent.scrollback.set_commit_scan_cursor(1);
        assert!(agent.scrollback.is_committed(spinner));

        apply_recap_block(&mut agent, false, recap_block("THE RECAP"));

        assert_eq!(
            agent.scrollback.len(),
            1,
            "stale committed spinner dropped, fresh block appended"
        );
        let fresh = agent.scrollback.get(0).expect("fresh block");
        assert_ne!(fresh.id, spinner, "a NEW entry, not the committed one");
        assert!(
            !agent.scrollback.is_committed(fresh.id),
            "fresh block is uncommitted so the commit pass will print it"
        );
    }

    #[test]
    fn auto_recap_appends_and_leaves_manual_spinner_pending() {
        let mut agent = make_agent(Some("s1"));
        let spinner = agent
            .scrollback
            .push(crate::scrollback::entry::ScrollbackEntry::running(
                recap_block(""),
            ));
        agent.pending_recap_entry = Some(spinner);

        apply_recap_block(&mut agent, true, recap_block("AUTO RECAP"));

        assert_eq!(agent.scrollback.len(), 2, "auto recap appended");
        assert_eq!(agent.pending_recap_entry, Some(spinner));
    }

    #[test]
    fn late_auto_recap_dropped_when_agent_not_idle() {
        let idle = make_agent(Some("s1"));
        let mut busy = make_agent(Some("s1"));
        busy.session.state = crate::app::agent::AgentState::TurnRunning;

        assert!(should_drop_late_auto_recap(true, false, &busy));
        assert!(
            !should_drop_late_auto_recap(true, false, &idle),
            "idle agent: show auto recap"
        );
        assert!(
            !should_drop_late_auto_recap(false, false, &busy),
            "manual /recap always shown"
        );
        assert!(
            !should_drop_late_auto_recap(true, true, &busy),
            "history replay rebuilds scrollback even mid-turn"
        );
    }

    /// Wake turns (monitor exit, task/subagent completion) never adopt into `TurnRunning`; the pane stays idle while they stream.
    /// Recap must not paint mid-wake-turn.
    #[test]
    fn late_auto_recap_dropped_while_wake_turn_streams() {
        let mut agent = make_agent(Some("s1"));
        agent.running_wake_turn = Some(crate::app::agent_view::RunningWakeTurn {
            prompt_id: "task-completed-mon-1".into(),
            cancel_sent: false,
        });

        assert!(
            should_drop_late_auto_recap(true, false, &agent),
            "streaming wake turn is not idle for recap"
        );
        assert!(
            !should_drop_late_auto_recap(true, true, &agent),
            "history replay rebuilds scrollback even mid-wake-turn"
        );

        agent.running_wake_turn.as_mut().unwrap().cancel_sent = true;
        assert!(
            should_drop_late_auto_recap(true, false, &agent),
            "cancelling wake turn is still not idle"
        );

        agent.running_wake_turn = None;
        assert!(
            !should_drop_late_auto_recap(true, false, &agent),
            "wake terminal landed: recap can paint again"
        );
    }

    fn running_bg_task(is_monitor: bool) -> crate::app::agent::BgTaskState {
        crate::app::agent::BgTaskState {
            task_id: "t1".into(),
            tool_call_id: "c1".into(),
            command: "sleep 5".into(),
            description: None,
            cwd: "/tmp".into(),
            output_file: "/tmp/out".into(),
            status: crate::app::agent::BgTaskStatus::Running,
            start_time: std::time::SystemTime::now(),
            end_time: None,
            exit_code: None,
            signal: None,
            stdout: String::new(),
            stdout_line_count: 0,
            truncated: false,
            pending_kill: false,
            kill_requested_at: None,
            scrollback_entry_id: None,
            is_monitor,
            restored_from_replay: false,
        }
    }

    #[test]
    fn recap_idle_allows_monitors_but_not_subagents_or_turn_wait() {
        let mut agent = make_agent(Some("s1"));
        agent.scrollback.push_block(
            crate::scrollback::block::RenderBlock::agent_message("done"),
        );
        assert!(
            !should_drop_late_auto_recap(true, false, &agent),
            "agent message + idle"
        );

        agent.session.bg_tasks.insert("mon".into(), running_bg_task(true));
        assert!(
            !should_drop_late_auto_recap(true, false, &agent),
            "running monitors must not block recap"
        );

        agent
            .session
            .bg_tasks
            .insert("bash".into(), running_bg_task(false));
        assert!(
            should_drop_late_auto_recap(true, false, &agent),
            "non-monitor bg task is not idle"
        );
        agent.session.bg_tasks.remove("bash");

        agent
            .subagent_sessions
            .insert("child".into(), make_subagent_info("child"));
        assert!(
            should_drop_late_auto_recap(true, false, &agent),
            "running subagent is not idle"
        );
        agent.subagent_sessions.get_mut("child").unwrap().finished = true;
        assert!(
            !should_drop_late_auto_recap(true, false, &agent),
            "finished subagent is idle again"
        );

        agent.session.enqueue_prompt("queued follow-up".into());
        assert!(
            should_drop_late_auto_recap(true, false, &agent),
            "queued prompt is a turn wait"
        );
        agent.session.pending_prompts.clear();

        agent.shared_queue = vec![crate::app::prompt_queue::QueueEntryWire {
            id: "sq-1".into(),
            version: 0,
            owner: None,
            last_editor: None,
            kind: "prompt".into(),
            send_as_text: false,
            text: "server follow-up".into(),
            position: 0,
            combined_texts: None,
        }];
        assert!(
            should_drop_late_auto_recap(true, false, &agent),
            "shared_queue follow-up is a turn wait"
        );
        agent.shared_queue.clear();

        agent.session.in_flight_prompt = Some(crate::app::agent::InFlightPrompt {
            text: "hi".into(),
            images: Vec::new(),
            scrollback_entry: crate::scrollback::entry::EntryId::new(1),
            combined_scrollback_entries: Vec::new(),
            chip_elements: Vec::new(),
        });
        assert!(
            should_drop_late_auto_recap(true, false, &agent),
            "in-flight prompt is a turn wait"
        );
        agent.session.in_flight_prompt = None;

        agent
            .scrollback
            .push_block(crate::scrollback::block::RenderBlock::user_prompt(
                "so wait, what was the issue",
            ));
        assert!(
            should_drop_late_auto_recap(true, false, &agent),
            "trailing user prompt is waiting on a turn"
        );
        agent.scrollback.push_block(
            crate::scrollback::block::RenderBlock::bg_task("monitor logs", "mon-1"),
        );
        assert!(
            should_drop_late_auto_recap(true, false, &agent),
            "bg-task trailer after a waiting user prompt is still a turn wait"
        );
        agent.scrollback.push_block(crate::scrollback::block::RenderBlock::session_event(
            crate::scrollback::blocks::SessionEvent::TurnCancelled {
                elapsed: std::time::Duration::from_secs(1),
                cause: crate::scrollback::blocks::CancelledBy::User,
            },
        ));
        assert!(
            !should_drop_late_auto_recap(true, false, &agent),
            "turn terminal after a user prompt is idle"
        );

        let mut failed = make_agent(Some("s1"));
        failed.scrollback.push_block(
            crate::scrollback::block::RenderBlock::user_prompt("try again"),
        );
        failed.scrollback.push_block(
            crate::scrollback::block::RenderBlock::session_event(
                crate::scrollback::blocks::SessionEvent::ReAuthRequired,
            ),
        );
        assert!(
            !should_drop_late_auto_recap(true, false, &failed),
            "ReAuthRequired settles the turn without TurnFailed"
        );
        failed.scrollback.push_block(
            crate::scrollback::block::RenderBlock::session_event(
                crate::scrollback::blocks::SessionEvent::ContextTooLarge,
            ),
        );
        assert!(
            !should_drop_late_auto_recap(true, false, &failed),
            "ContextTooLarge settles the turn without TurnFailed"
        );
    }

    #[test]
    fn duplicate_live_auto_recap_dropped_after_existing_recap() {
        let mut agent = make_agent(Some("s1"));
        agent.scrollback.push_block(recap_block("first"));
        assert!(should_drop_duplicate_auto_recap(
            true,
            false,
            &agent.scrollback
        ));
        assert!(
            !should_drop_duplicate_auto_recap(true, true, &agent.scrollback),
            "replay must still paint stored recaps"
        );
        assert!(
            !should_drop_duplicate_auto_recap(false, false, &agent.scrollback),
            "manual /recap still allowed"
        );
    }

    #[test]
    fn duplicate_auto_recap_allowed_after_new_user_prompt() {
        let mut agent = make_agent(Some("s1"));
        agent.scrollback.push_block(recap_block("old"));
        agent
            .scrollback
            .push_block(crate::scrollback::block::RenderBlock::user_prompt(
                "next question",
            ));
        assert!(
            !should_drop_duplicate_auto_recap(true, false, &agent.scrollback),
            "new user turn re-arms auto recap"
        );
    }

    #[test]
    fn enqueue_while_scrollback_steals_focus_to_prompt() {
        use crate::app::agent_view::AgentPane;

        let mut app = make_app_with_agent("sess-1");
        app.agents
            .get_mut(&AgentId(0))
            .unwrap()
            .set_active_pane(AgentPane::Scrollback, true);

        let (msg, _rx) = make_permission_message("sess-1");
        handle(msg, &mut app);

        let agent = &app.agents[&AgentId(0)];
        assert_eq!(agent.permission_queue.len(), 1);
        assert_eq!(agent.active_pane, AgentPane::Prompt);
        assert_eq!(agent.permission_stashed_pane, Some(AgentPane::Scrollback));
    }

    #[test]
    fn enqueue_while_prompt_does_not_stash_pane() {
        use crate::app::agent_view::AgentPane;

        let mut app = make_app_with_agent("sess-1");
        app.agents
            .get_mut(&AgentId(0))
            .unwrap()
            .set_active_pane(AgentPane::Prompt, true);

        let (msg, _rx) = make_permission_message("sess-1");
        handle(msg, &mut app);

        let agent = &app.agents[&AgentId(0)];
        assert_eq!(agent.permission_queue.len(), 1);
        assert_eq!(agent.active_pane, AgentPane::Prompt);
        assert!(agent.permission_stashed_pane.is_none());
    }

    #[test]
    fn enqueue_while_queue_or_tasks_does_not_steal() {
        use crate::app::agent_view::AgentPane;

        for pane in [AgentPane::Queue, AgentPane::Tasks] {
            let mut app = make_app_with_agent("sess-1");
            app.agents
                .get_mut(&AgentId(0))
                .unwrap()
                .set_active_pane(pane, true);

            let (msg, _rx) = make_permission_message("sess-1");
            handle(msg, &mut app);

            let agent = &app.agents[&AgentId(0)];
            assert_eq!(agent.permission_queue.len(), 1, "pane={pane:?}");
            assert_eq!(agent.active_pane, pane);
            assert!(agent.permission_stashed_pane.is_none(), "pane={pane:?}");
        }
    }

    #[test]
    fn second_enqueue_does_not_resteal_if_user_returned_to_scrollback() {
        use crate::app::agent_view::AgentPane;

        let mut app = make_app_with_agent("sess-1");
        app.agents
            .get_mut(&AgentId(0))
            .unwrap()
            .set_active_pane(AgentPane::Scrollback, true);

        let (msg1, _rx1) = make_permission_message("sess-1");
        handle(msg1, &mut app);
        app.agents
            .get_mut(&AgentId(0))
            .unwrap()
            .set_active_pane(AgentPane::Scrollback, true);

        let (msg2, _rx2) = make_permission_message("sess-1");
        handle(msg2, &mut app);

        let agent = &app.agents[&AgentId(0)];
        assert_eq!(agent.permission_queue.len(), 2);
        assert_eq!(agent.active_pane, AgentPane::Scrollback);
        assert_eq!(agent.permission_stashed_pane, Some(AgentPane::Scrollback));
    }

    #[test]
    fn enqueue_while_scrollback_then_select_restores_scrollback() {
        use crate::app::actions::Action;
        use crate::app::agent_view::AgentPane;
        use crate::app::dispatch::dispatch;
        use std::sync::Arc;

        let mut app = make_app_with_agent("sess-1");
        app.agents
            .get_mut(&AgentId(0))
            .unwrap()
            .set_active_pane(AgentPane::Scrollback, true);

        let (msg, _rx) = make_permission_message("sess-1");
        handle(msg, &mut app);
        {
            let agent = &app.agents[&AgentId(0)];
            assert_eq!(agent.active_pane, AgentPane::Prompt);
            assert_eq!(agent.permission_stashed_pane, Some(AgentPane::Scrollback));
        }

        let _ = dispatch(
            Action::PermissionSelect(acp::PermissionOptionId::new(Arc::from("allow-once"))),
            &mut app,
        );

        let agent = &app.agents[&AgentId(0)];
        assert!(agent.permission_queue.is_empty());
        assert_eq!(agent.active_pane, AgentPane::Scrollback);
        assert!(agent.permission_stashed_pane.is_none());
    }


    /// A queued permission on an Edit tool call opens its diff row so the change is visible before approving;
    /// once the prompt is gone the row returns to its default fold.
    #[test]
    fn queued_permission_expands_edit_diff_until_resolved() {
        use crate::scrollback::types::DisplayMode;
        let mut agent = make_agent(Some("sess-1"));
        let mut appearance = crate::appearance::AppearanceConfig::default();
        appearance.scrollback.blocks.edit.expanded_by_default = Some(false);
        agent.scrollback.set_appearance(appearance);
        seed_pending_tool(&mut agent, "call-1", "pending");
        let in_progress = acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(
            acp::ToolCallId::new(std::sync::Arc::from("call-1")),
            acp::ToolCallUpdateFields::new()
                .kind(Some(acp::ToolKind::Edit))
                .title(Some("foo.rs".to_string()))
                .raw_input(Some(serde_json::json!({ "file_path": "foo.rs" })))
                .content(Some(vec![acp::ToolCallContent::Diff(
                    acp::Diff::new("foo.rs", "let x = 2;\n".to_string())
                        .old_text(Some("let x = 1;\n".to_string())),
                )])),
        ));
        agent.session.tracker.handle_update(
            in_progress,
            &NotificationMeta::default(),
            &mut agent.scrollback,
        );
        let entry_id = agent
            .session
            .tracker
            .pending_tool_entry_id("call-1")
            .expect("edit entry exists");
        assert_eq!(
            agent.scrollback.get_by_id(entry_id).unwrap().display_mode,
            DisplayMode::Collapsed,
            "edits fold by default"
        );

        agent
            .permission_queue
            .push_back(crate::app::agent_view::test_fixtures::make_followup_permission_state());
        agent.sync_pending_user_input_marks();
        let entry = agent.scrollback.get_by_id(entry_id).unwrap();
        assert!(entry.is_pending_user_input);
        assert_eq!(
            entry.display_mode,
            DisplayMode::Expanded,
            "a pending permission opens the diff row"
        );

        // A second per-frame sync while the prompt is still up must not re-open a fold the user closed.
        agent
            .scrollback
            .get_by_id_mut(entry_id)
            .unwrap()
            .set_display_mode(DisplayMode::Collapsed);
        agent.sync_pending_user_input_marks();
        assert_eq!(
            agent.scrollback.get_by_id(entry_id).unwrap().display_mode,
            DisplayMode::Collapsed,
            "open fires once per prompt"
        );

        agent
            .scrollback
            .get_by_id_mut(entry_id)
            .unwrap()
            .set_display_mode(DisplayMode::Expanded);
        agent.permission_queue.clear();
        agent.sync_pending_user_input_marks();
        let entry = agent.scrollback.get_by_id(entry_id).unwrap();
        assert!(!entry.is_pending_user_input);
        assert_eq!(
            entry.display_mode,
            DisplayMode::Collapsed,
            "the row refolds to its default once the prompt resolves"
        );
    }

#[cfg(test)]
mod compact_recap_tests {
    use super::*;
    use crate::app::acp_handler::permissions::permission_notification_body;

    #[test]
    fn compact_mode_collapses_a_new_recap() {
        let mut agent = make_agent(Some("s1"));
        agent.prompt.set_compact(true);
        apply_recap_block(&mut agent, true, recap_block("THE RECAP"));
        let entry = agent.scrollback.get(0).expect("recap pushed");
        assert_eq!(entry.display_mode(), crate::scrollback::DisplayMode::Collapsed);
    }

    #[test]
    fn roomy_mode_leaves_recap_on_its_default() {
        let mut agent = make_agent(Some("s1"));
        agent.prompt.set_compact(false);
        apply_recap_block(&mut agent, true, recap_block("THE RECAP"));
        let entry = agent.scrollback.get(0).expect("recap pushed");
        assert_ne!(entry.display_mode(), crate::scrollback::DisplayMode::Collapsed);
    }

    #[test]
    fn notification_names_the_asking_subagent() {
        let mut agent = make_agent(Some("s1"));
        let body = permission_notification_body(&agent, &acp::SessionId::new(std::sync::Arc::from("s1")));
        assert_eq!(body, "Approval required");
        agent.subagent_sessions.insert(
            "child".into(),
            crate::app::agent_view::test_fixtures::running_subagent_info("child"),
        );
        let body = permission_notification_body(&agent, &acp::SessionId::new(std::sync::Arc::from("child")));
        assert_eq!(body, "Approval required: test");
    }
}
