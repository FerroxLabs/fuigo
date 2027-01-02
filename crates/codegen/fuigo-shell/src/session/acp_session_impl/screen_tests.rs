use super::*;

fn configured(text: &str) -> Option<Screen> {
    let config =
        crate::agent::config::Config::new_from_toml_cfg(&toml::from_str(text).unwrap()).unwrap();
    Screen::from_config(&config.toolset)
}

fn payload(screen: Option<&Screen>) -> Vec<u8> {
    let mut request = ConversationRequest::from_items(vec![
        ConversationItem::system("Instructions".to_owned()),
        ConversationItem::user("hello"),
    ])
    .with_model("test-model");
    if let Some(screen) = screen {
        screen.offer(&mut request.tools);
        screen.prepare_request(&mut request);
    }
    let body: fuigo_sampling_types::ChatCompletionRequest = request.into();
    serde_json::to_vec(&body).unwrap()
}

#[test]
fn off_preserves_provider_bytes() {
    let baseline = payload(None);
    assert_eq!(baseline, payload(configured("").as_ref()));
    assert_eq!(
        baseline,
        payload(configured("[toolset]\nscreen = false").as_ref())
    );
    assert_ne!(
        baseline,
        payload(configured("[toolset]\nscreen = true").as_ref())
    );
}

#[test]
fn startup_only_updates_installed_drivers_in_the_background() {
    let Some(home) = fuigo_test_support::env::fresh_process_home(
        "session::acp_session::screen::tests::startup_only_updates_installed_drivers_in_the_background",
    ) else {
        return;
    };
    if install::desktop().status().unwrap() == install::Status::Unavailable {
        return;
    }
    let root = home.join(if cfg!(windows) {
        "screen-cua-driver.exe"
    } else {
        "screen-cua-driver"
    });
    let id = uuid::Uuid::now_v7().to_string();
    std::fs::create_dir_all(root.join(&id)).unwrap();
    std::fs::write(
        root.join(&id)
            .join(format!("cua-driver{}", std::env::consts::EXE_SUFFIX)),
        "",
    )
    .unwrap();
    let state = json!({"stable": {"id": id, "version": "old", "sha256": "", "files": []}});
    std::fs::write(root.join("state.json"), state.to_string()).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    check_driver_updates(ClientType::FuigoPager, None, move |_| {
        tx.send(std::thread::current().id()).unwrap();
    });
    let worker = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_ne!(worker, std::thread::current().id());
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    );
}

#[test]
fn pinned_tools_are_available_before_starting_anything() {
    let screen = configured("toolset.screen = true").unwrap();
    screen.begin_turn();
    let mut tools = Vec::new();
    screen.offer(&mut tools);
    let task = screen.task.try_lock().unwrap();
    assert!(task.desktop.is_none() && task.web.is_none() && task.browser_approval.is_none());
    let web = !cfg!(all(windows, target_arch = "aarch64"));
    assert_eq!(tools.len(), if web { 29 } else { 2 });
    for name in [
        "apps",
        "computer",
        "agent_browser_open",
        "agent_browser_screenshot",
    ] {
        assert_eq!(screen.has(name), web || !name.starts_with("agent_browser_"));
    }
    assert!(!screen.has("agent_browser_eval"));
    let restricted = configured("[toolset]\nscreen = true\ndisabled = ['computer']").unwrap();
    assert!(!restricted.has("computer"));
    let limited = |allow: &[&str], deny: &[&str]| {
        let mut agent = fuigo_agent::AgentDefinition::default_fuigo_build();
        agent.tools = allow.iter().map(|t| t.to_string()).collect();
        agent.disallowed_tools = deny.iter().map(|t| t.to_string()).collect();
        configured("toolset.screen = true")
            .unwrap()
            .limited_to(&agent)
    };
    let desktop = limited(&["read_file", "apps", "computer"], &[]).unwrap();
    assert!(desktop.has("computer") && !desktop.has("agent_browser_open"));
    let denied = limited(&[], &["computer"]).unwrap();
    assert!(denied.has("apps") && !denied.has("computer"));
    assert!(limited(&["read_file"], &[]).is_none());
    for tool in &tools {
        let schema = &tool.parameters;
        assert_eq!(
            schema["properties"].get("consequence").is_some(),
            !tool.name.starts_with("agent_browser_") || web::can_act(&tool.name),
            "{}",
            tool.name
        );
        for field in ["session", "extraArgs", "path", "capture"] {
            assert!(schema["properties"].get(field).is_none());
        }
    }
}

use super::super::support;

async fn fixture() -> (
    SessionActor,
    mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut actor =
        support::create_test_actor(0, 256_000, 85, tx, mpsc::unbounded_channel().0).await;
    actor.screen = configured("toolset.screen = true");
    (actor, rx)
}

fn call(name: &str) -> ToolCallResponse {
    ToolCallResponse {
        id: "view".into(),
        kind: "function".into(),
        function: crate::sampling::types::ToolCallFunction::new(name, r#"{"consequence":"none"}"#),
    }
}

fn answer_card(args: fuigo_acp_lib::AcpArgs<acp::RequestPermissionRequest>, choice: &'static str) {
    let _ = args
        .response_tx
        .send(Ok(acp::RequestPermissionResponse::new(
            acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new(choice),
            )),
        )));
}

fn answer_twice(
    mut rx: mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
) -> std::rc::Rc<Cell<usize>> {
    let questions = std::rc::Rc::new(Cell::new(0));
    let count = questions.clone();
    tokio::task::spawn_local(async move {
        while let Some(message) = rx.recv().await {
            if let fuigo_acp_lib::AcpClientMessage::RequestPermission(args) = message {
                let answer = if count.get() == 0 {
                    "allow-once"
                } else {
                    "reject-once"
                };
                count.set(count.get() + 1);
                answer_card(args, answer);
            }
        }
    });
    questions
}

#[tokio::test]
async fn only_enabled_local_screen_calls_carry_the_stop_marker() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut actor, _rx) = fixture().await;
            let (tx, mut events) = mpsc::unbounded_channel();
            actor.event_tx = tx;
            for enabled in [true, false] {
                if !enabled {
                    actor.screen = None;
                }
                let _ = support::prepare_call(&actor, call("computer")).await;
                let mut marked = None;
                while let Ok(event) = events.try_recv() {
                    if let SessionEvent::Notification(SessionNotification::Acp(n)) = event
                        && let acp::SessionUpdate::ToolCall(tool) = n.update
                    {
                        let flag = tool.meta.as_ref().and_then(|m| m.get("fuigo/screen"));
                        marked = Some(flag == Some(&json!(true)));
                    }
                }
                assert_eq!(marked, Some(enabled));
            }
        })
        .await;
}

#[cfg(not(all(windows, target_arch = "aarch64")))]
#[tokio::test]
async fn clean_browser_asks_once_and_its_refusal_leaves_desktop_available() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut actor, rx) = fixture().await;
            let gateway = actor.notifications.gateway.clone();
            support::install_permission_manager(&mut actor, false, gateway);
            let prepared = support::prepare_call(&actor, call("agent_browser_open"))
                .await
                .unwrap();
            let desktop = support::prepare_call(&actor, call("apps")).await.unwrap();
            let questions = answer_twice(rx);
            let screen = actor.local_screen().unwrap();
            for _ in 0..2 {
                screen
                    .task
                    .lock()
                    .await
                    .authorize(&actor, &prepared, "Provider")
                    .await
                    .unwrap();
            }
            assert_eq!(questions.get(), 1);
            actor.finish_screen(false).await;
            screen.begin_turn();
            let error = screen
                .task
                .lock()
                .await
                .authorize(&actor, &prepared, "Provider")
                .await
                .err()
                .unwrap();
            assert_eq!(error.to_string(), "No");
            let reply = screen.call(&actor, &prepared).await;
            assert!(reply.prompt_text.ends_with("No"));
            screen
                .task
                .lock()
                .await
                .authorize(&actor, &desktop, "Provider")
                .await
                .unwrap();
            let mut tools = Vec::new();
            screen.offer(&mut tools);
            assert!(tools.iter().any(|t| t.name == "apps"));
            assert_eq!(questions.get(), 2);
            assert!(screen.task.lock().await.desktop.is_none());
        })
        .await;
}

#[cfg(not(all(windows, target_arch = "aarch64")))]
#[tokio::test]
async fn turning_off_always_approve_during_download_requires_task_and_step_approval() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut actor, mut rx) = fixture().await;
            let gateway = actor.notifications.gateway.clone();
            support::install_permission_manager(&mut actor, true, gateway);
            let prepared = support::prepare_call(&actor, call("agent_browser_open"))
                .await
                .unwrap();
            let access = actor.screen_access(&prepared, "Provider").await.unwrap();
            assert!(access.mode.is_always_approve());
            let mut task = Task::default();
            let prompt = actor.screen_question(
                &prepared.tool_call_id,
                &mut task.photos[0],
                "Download?".into(),
            );
            let change = async {
                while let Some(message) = rx.recv().await {
                    if let fuigo_acp_lib::AcpClientMessage::RequestPermission(card) = message {
                        actor.permissions.set_yolo_mode(false);
                        answer_card(card, "allow-once");
                        return;
                    }
                }
            };
            assert_eq!(tokio::join!(prompt, change).0.unwrap(), Some(true));
            let questions = answer_twice(rx);
            let access = task.authorize(&actor, &prepared, "Provider").await.unwrap();
            assert_eq!(questions.get(), 1);
            assert!(matches!(
                desktop::permission(&access, "send"),
                desktop::Decision::Ask(_)
            ));
        })
        .await;
}

#[tokio::test]
async fn unattended_rule_check_cannot_open_a_permission_prompt() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut actor, rx) = fixture().await;
            let gateway = actor.notifications.gateway.clone();
            support::install_permission_manager(&mut actor, false, gateway);
            let questions = answer_twice(rx);
            let prepared = support::prepare_call(&actor, call("apps")).await.unwrap();
            actor.attach_non_interactive.set(true);
            let mut task = Task::default();
            assert!(task.authorize(&actor, &prepared, "Provider").await.is_err());
            assert_eq!(questions.get(), 0);
        })
        .await;
}

fn approved_access() -> Access<'static> {
    Access {
        task_yes: true,
        mode: PermissionMode::Ask,
        can_ask: true,
        provider: "Provider",
        app: "",
        window: "",
        control: None,
    }
}

#[tokio::test]
async fn foreground_no_lasts_for_the_task_even_after_switching_apps() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut actor, mut rx) = fixture().await;
            let gateway = actor.notifications.gateway.clone();
            support::install_permission_manager(&mut actor, false, gateway);
            actor.set_client_mcp_seed(
                vec![acp::McpServer::Stdio(acp::McpServerStdio::new(
                    "computer", "fixture",
                ))]
                .into(),
            );
            actor
                .notifications
                .client_caps
                .screen
                .lock()
                .host_owns_screen = Some(false);
            let mut task = Task::default();
            task.target.view = Some(3);
            let access = approved_access();
            let id = acp::ToolCallId::new("view");
            let reject = async {
                while let Some(message) = rx.recv().await {
                    if let fuigo_acp_lib::AcpClientMessage::RequestPermission(card) = message {
                        let title = card.request.tool_call.fields.title.as_deref().unwrap();
                        assert!(title.starts_with(
                            "Let Fuigo bring Notes to the front and use your pointer and keyboard?"
                        ));
                        assert!(title.contains("the rest of the task in every app you allow"));
                        assert!(title.contains("What you type can mix with its input"));
                        assert!(
                            title.contains("Fuigo can touch and show what lies over the window")
                        );
                        answer_card(card, "reject-once");
                        break;
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(3), async {
                let (answer, ()) =
                    tokio::join!(task.lend_front(&actor, &id, &access, "Notes"), reject);
                assert_eq!(answer.unwrap_err().to_string(), "Stay behind or stop.");
                let mut click = json!({"view":3,"actions":[{"click":1}]});
                let error = task.target.prepare_input(&mut click).unwrap_err();
                assert_eq!(
                    error.to_string(),
                    "No actions sent. Observe with {} before acting."
                );
                assert_eq!(
                    task.lend_front(&actor, &id, &access, "Draw")
                        .await
                        .unwrap_err()
                        .to_string(),
                    "Stay behind or stop."
                );
            })
            .await
            .unwrap();
        })
        .await;
}

#[test]
fn a_menu_anywhere_in_a_batch_needs_the_front() {
    let batch = |last: Value| json!({"view":1,"actions":[{"click":{"row":30}}, last]});
    assert!(opens_menu(&batch(json!({"menu":["File","Duplicate"]}))));
    assert!(opens_menu(&batch(json!({"right_click":{"row":30}}))));
    assert!(!opens_menu(&batch(
        json!({"set":{"row":30,"value":"menu"}})
    )));
    assert!(!opens_menu(&json!({})));
}

#[tokio::test]
async fn always_approve_lends_the_front_without_a_card() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, _rx) = fixture().await;
            let mut task = Task::default();
            let mut access = approved_access();
            access.mode = PermissionMode::AlwaysApprove;
            tokio::time::timeout(
                Duration::from_secs(3),
                task.lend_front(&actor, &acp::ToolCallId::new("view"), &access, "Notes"),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(task.front_allowed(&access));
            assert!(!task.front_allowed(&approved_access()));
        })
        .await;
}

#[tokio::test]
async fn unfinished_input_needs_confirmation_unless_always_approved() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, mut rx) = fixture().await;
            let mut task = Task::default();
            let id = acp::ToolCallId::new("view");
            let mut access = approved_access();
            for choice in ["reject-once", "cancel", "allow-once"] {
                task.uncertain = true;
                let respond = async {
                    loop {
                        if let fuigo_acp_lib::AcpClientMessage::RequestPermission(card) =
                            rx.recv().await.unwrap()
                        {
                            assert_eq!(
                                card.request.tool_call.fields.title.as_deref(),
                                Some("The last desktop action may not have ended. Are the mouse buttons and keys free?")
                            );
                            if choice != "cancel" {
                                answer_card(card, choice);
                            }
                            break;
                        }
                    }
                };
                let (result, ()) = tokio::join!(task.confirm_input(&actor, &id, &access), respond);
                match choice {
                    "reject-once" => assert_eq!(result.unwrap_err().to_string(), "No"),
                    "cancel" => assert_eq!(result.unwrap_err().to_string(), "No answer"),
                    _ => result.unwrap(),
                }
                assert!(!task.refreshed);
                assert_eq!(task.uncertain, choice != "allow-once");
            }
            let questions = answer_twice(rx);
            access.can_ask = false;
            let error = task.confirm_input(&actor, &id, &access).await.unwrap_err();
            assert!(error.to_string().contains("Nobody"));
            access.mode = PermissionMode::AlwaysApprove;
            task.confirm_input(&actor, &id, &access).await.unwrap();
            assert!(task.refreshed);
            assert_eq!(questions.get(), 0);
        })
        .await;
}

#[tokio::test]
async fn continuation_is_once_per_task_and_counts_model_steps() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, rx) = fixture().await;
            let screen = actor.local_screen().unwrap();
            let id = acp::ToolCallId::new("view");
            let mut access = approved_access();
            let questions = answer_twice(rx);
            let starting = Cell::new(false);
            let cancel = CancellationToken::new();
            for step in 1..=242 {
                screen.begin_step().await;
                for _ in 0..2 {
                    screen
                        .task
                        .lock()
                        .await
                        .check_turn(&actor, &id, &access, &starting, &cancel)
                        .await
                        .unwrap();
                }
                assert_eq!(questions.get(), usize::from(step > 120));
            }
            actor.finish_screen(false).await;
            screen.begin_turn();
            let mut task = screen.task.lock().await;
            assert_eq!(task.turns, 0);
            task.turns = 120;
            for _ in 0..2 {
                assert_eq!(
                    task.check_turn(&actor, &id, &access, &starting, &cancel)
                        .await
                        .unwrap_err()
                        .to_string(),
                    "No"
                );
            }
            drop(task);
            let mut tools = Vec::new();
            screen.offer(&mut tools);
            assert!(tools.is_empty());
            for mode in [PermissionMode::AlwaysApprove, PermissionMode::Ask] {
                access.mode = mode;
                access.can_ask = mode.is_always_approve();
                let mut task = Task {
                    turns: 120,
                    ..Task::default()
                };
                task.check_turn(&actor, &id, &access, &starting, &cancel)
                    .await
                    .unwrap();
            }
            assert_eq!(questions.get(), 2);
        })
        .await;
}

#[cfg(unix)]
async fn fixture_browser(screen: &Screen, mode: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let driver = dir.path().join("driver");
    std::fs::write(
        &driver,
        include_str!("../../../../fuigo-screen/src/web/fixture.py").replace(
            "    sys.stdout.write",
            r#"    if mode == 'site' and msg['method'] == 'tools/call' and msg['params']['name'] == 'agent_browser_get_url':
        result = {'structuredContent':{'response':{'data':{'url':'https://current.example/path'}}}}
    if msg['method'] == 'tools/call' and msg['params']['name'] == 'agent_browser_press':
        mark('.sent')
    if mode == 'draft' and msg['method'] == 'tools/call':
        tool = msg['params']['name']
        if tool == 'agent_browser_fill':
            mark('.filled')
        if tool == 'agent_browser_get_url' and draft:
            mark('.reading')
            while not (events / 'draft.resume').exists():
                time.sleep(.01)
        if tool == 'agent_browser_read' and draft:
            result['content'][0]['text'] = draft
    if mode in ('timeout', 'stuck') and msg['method'] == 'tools/call':
        result = {'isError':True, 'structuredContent':{'exitCode':None}}
    sys.stdout.write"#,
        ),
    )
    .unwrap();
    std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o700)).unwrap();
    let web = web::Web::start(
        &driver,
        &dir.path().join(mode),
        desktop::consequence(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    screen.task.lock().await.web = Some(web);
    dir
}

#[cfg(unix)]
#[tokio::test]
async fn driver_startup_preserves_provider_prefix() {
    let screen = configured("toolset.screen = true").unwrap();
    let before = payload(Some(&screen));
    let _browser = fixture_browser(&screen, "site").await;
    let dir = desktop_fixture();
    std::fs::write(dir.path().join("idle"), "").unwrap();
    let desktop = Session::start(&dir.path().join("driver"), dir.path(), false)
        .await
        .unwrap();
    screen.task.lock().await.desktop = Some(desktop);
    let after = payload(Some(&screen));
    let task = screen.task.into_inner();
    task.web.unwrap().close().await.unwrap();
    assert!(task.desktop.unwrap().close().await.certain);
    assert!(before == after);
}

#[test]
fn standard_browser_locations_include_32_bit_chrome() {
    assert!(BROWSERS.contains(&r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"));
}

#[cfg(unix)]
#[tokio::test]
async fn browser_card_uses_the_current_site_or_unknown_page() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for (mode, expected) in [("site", "current.example"), ("missing", "unknown page")] {
                let (mut actor, mut rx) = fixture().await;
                let gateway = actor.notifications.gateway.clone();
                support::install_permission_manager(&mut actor, false, gateway);
                let screen = actor.local_screen().unwrap();
                let _dir = fixture_browser(screen, mode).await;
                screen.task.lock().await.browser_approval = Some(Some(true));
                let mut open = call("agent_browser_open");
                open.function.arguments =
                    json!({"url":"https://old.example","consequence":"none"}).to_string();
                let open = support::prepare_call(&actor, open).await.unwrap();
                screen.call(&actor, &open).await;
                let mut send = call("agent_browser_press");
                send.function.arguments = json!({"key":"Enter","consequence":"Send"}).to_string();
                let send = support::prepare_call(&actor, send).await.unwrap();
                let deny = async {
                    while let Some(message) = rx.recv().await {
                        if let fuigo_acp_lib::AcpClientMessage::RequestPermission(card) = message {
                            let title = card.request.tool_call.fields.title.as_deref().unwrap();
                            assert_eq!(title, format!("Send\nBrowser · {expected}"));
                            answer_card(card, "reject-once");
                            return;
                        }
                    }
                };
                let (reply, ()) = tokio::time::timeout(Duration::from_secs(10), async {
                    tokio::join!(screen.call(&actor, &send), deny)
                })
                .await
                .unwrap();
                assert!(reply.prompt_text.ends_with("No"));
                actor.finish_screen(false).await;
            }
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn timed_out_browser_is_released_before_the_next_call() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, mut rx) = fixture().await;
            let screen = actor.local_screen().unwrap();
            screen.task.lock().await.browser_approval = Some(Some(true));
            let dir = fixture_browser(screen, "timeout").await;
            let prepared = support::prepare_call(&actor, call("agent_browser_open"))
                .await
                .unwrap();
            let reply = screen.call(&actor, &prepared).await;
            assert!(reply.prompt_text.contains("uncertain"));
            assert!(!reply.prompt_text.contains("shutdown unconfirmed"));
            assert!(dir.path().join("timeout.close").exists());
            {
                let task = screen.task.lock().await;
                assert!(task.web.is_none() && task.web_driver.is_none());
                assert!(!task.uncertain);
            }
            let fresh = fixture_browser(screen, "fresh").await;
            let reply = screen.call(&actor, &prepared).await;
            assert!(fresh.path().join("fresh.called").exists());
            assert!(reply.prompt_text.contains("untouched"));
            let desktop = desktop_fixture();
            std::fs::write(desktop.path().join("idle"), "").unwrap();
            let session = Session::start(&desktop.path().join("driver"), desktop.path(), false)
                .await
                .unwrap();
            screen.task.lock().await.desktop = Some(session);
            actor.finish_screen(true).await;
            assert!(desktop.path().join("closed").exists());
            assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|message| {
                let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = message else {
                    return false;
                };
                let params: Value = serde_json::from_str(args.request.params.get()).unwrap();
                params["update"]["message"]
                    == "Last action uncertain. Check the screen before continuing."
            }));
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn first_open_after_browser_exit_enters_startup() {
    let Some(_home) = fuigo_test_support::env::fresh_process_home(
        "session::acp_session::screen::tests::first_open_after_browser_exit_enters_startup",
    ) else {
        return;
    };
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, _rx) = fixture().await;
            let screen = actor.local_screen().unwrap();
            let _dir = fixture_browser(screen, "dead").await;
            let open = support::prepare_call(&actor, call("agent_browser_open"))
                .await
                .unwrap();
            screen
                .task
                .lock()
                .await
                .web
                .as_ref()
                .unwrap()
                .close()
                .await
                .unwrap();
            actor.attach_non_interactive.set(true);
            let result = screen.call(&actor, &open).await;
            assert!(result.prompt_text.contains("Install "));
            let task = screen.task.lock().await;
            assert!(task.web.is_none() && task.web_driver.is_none());
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn forced_browser_exit_does_not_block_the_desktop() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut actor, _rx) = fixture().await;
            let gateway = actor.notifications.gateway.clone();
            support::install_permission_manager(&mut actor, true, gateway);
            let screen = actor.local_screen().unwrap();
            let web = fixture_browser(screen, "stuck").await;
            let dir = desktop_fixture();
            std::fs::write(dir.path().join("idle"), "").unwrap();
            let session = Session::start(&dir.path().join("driver"), dir.path(), false)
                .await
                .unwrap();
            screen.task.lock().await.desktop = Some(session);
            screen.task.lock().await.browser_approval = Some(Some(true));
            let open = support::prepare_call(&actor, call("agent_browser_open"))
                .await
                .unwrap();
            assert!(
                screen
                    .call(&actor, &open)
                    .await
                    .prompt_text
                    .contains("uncertain")
            );
            assert!(web.path().join("stuck.close").exists());
            assert!(screen.task.lock().await.web.is_none());
            let mut select = call("apps");
            select.function.arguments = json!({"select":42,"consequence":"none"}).to_string();
            let select = support::prepare_call(&actor, select).await.unwrap();
            assert!(
                screen
                    .call(&actor, &select)
                    .await
                    .prompt_text
                    .contains("Selected Notes")
            );
            actor.finish_screen(false).await;
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn declining_continuation_closes_the_browser_and_continues_chat() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut actor, rx) = fixture().await;
            let gateway = actor.notifications.gateway.clone();
            support::install_permission_manager(&mut actor, false, gateway);
            let questions = answer_twice(rx);
            let prepared = support::prepare_call(&actor, call("agent_browser_open"))
                .await
                .unwrap();
            let screen = actor.local_screen().unwrap();
            let dir = fixture_browser(screen, "hanging").await;
            screen
                .task
                .lock()
                .await
                .authorize(&actor, &prepared, "Provider")
                .await
                .unwrap();
            screen.task.lock().await.turns = 120;
            let run = actor.execute_tool_calls(vec![call("agent_browser_open")]);
            let result = tokio::time::timeout(Duration::from_secs(10), run)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(result, ToolLoop::Continue));
            assert!(dir.path().join("hanging.close").exists());
            assert!(!dir.path().join("hanging.called").exists());
            assert_eq!(questions.get(), 2);
            assert!(
                support::tool_result_text(&actor, "view")
                    .await
                    .ends_with("No")
            );
            assert_eq!(screen.task.lock().await.continuation, Some(Some(false)));
        })
        .await;
}

#[tokio::test]
async fn steer_during_sampling_stops_the_next_screen_call() {
    let Some(home) = fuigo_test_support::env::fresh_process_home(
        "session::acp_session::screen::tests::steer_during_sampling_stops_the_next_screen_call",
    ) else {
        return;
    };
    std::fs::write(
        home.join("config.toml"),
        "[ui]\nfollow_up_behavior = 'steer'\n",
    )
    .unwrap();
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, _rx) = fixture().await;
            let screen = actor.local_screen().unwrap();
            screen.task.lock().await.browser_approval = Some(Some(true));
            let prepared = support::prepare_call(&actor, call("computer"))
                .await
                .unwrap();
            {
                let mut state = actor.state.lock().await;
                state.running_task = Some(support::running_task_stub("task"));
                state.pending_inputs.extend([
                    support::user_item("task", "owner"),
                    support::user_item("correction", "owner"),
                ]);
            }
            let reply = screen.call(&actor, &prepared).await;
            assert!(
                reply
                    .prompt_text
                    .contains("Skipped after a user correction")
            );
            assert_eq!(screen.task.lock().await.turns, 0);
            assert!(actor.drain_pending_interjections().await.unwrap());
            let history = actor.chat_state_handle.get_conversation().await;
            assert!(
                history
                    .last()
                    .unwrap()
                    .text_content()
                    .contains("text for correction")
            );
            assert!(!screen.correction.borrow().is_cancelled());
        })
        .await;
}

async fn correct_card(
    actor: &SessionActor,
    rx: &mut mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
    text: &str,
) -> fuigo_acp_lib::AcpArgs<acp::RequestPermissionRequest> {
    loop {
        if let fuigo_acp_lib::AcpClientMessage::RequestPermission(card) = rx.recv().await.unwrap() {
            actor.buffer_interjection(PendingInterjection {
                text: text.into(),
                ..Default::default()
            });
            return card;
        }
    }
}

#[tokio::test]
async fn correction_dismisses_continue_without_recording_an_answer() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut actor, mut rx) = fixture().await;
            let gateway = actor.notifications.gateway.clone();
            support::install_permission_manager(&mut actor, false, gateway);
            let screen = actor.local_screen().unwrap();
            screen.task.lock().await.turns = 120;
            let prepared = support::prepare_call(&actor, call("computer"))
                .await
                .unwrap();
            let correct = correct_card(&actor, &mut rx, "stay in the background");
            let (reply, late) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(screen.call(&actor, &prepared), correct)
            })
            .await
            .unwrap();
            assert!(reply.prompt_text.ends_with("No answer"));
            assert!(actor.pending_interactions.lock().unwrap().is_empty());
            answer_card(late, "allow-once");
            let task = screen.task.lock().await;
            assert_eq!(task.continuation, None);
            assert_eq!(task.turns, 120);
            assert!(task.desktop.is_none());
            drop(task);
            assert!(actor.drain_pending_interjections().await.unwrap());
        })
        .await;
}

#[tokio::test]
async fn correcting_the_window_question_keeps_the_continue_answer() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, mut rx) = fixture().await;
            let mut task = Task {
                turns: 120,
                ..Default::default()
            };
            let id = acp::ToolCallId::new("view");
            let access = approved_access();
            let starting = Cell::new(false);
            let cancel = CancellationToken::new();
            let yes = async {
                loop {
                    if let fuigo_acp_lib::AcpClientMessage::RequestPermission(card) =
                        rx.recv().await.unwrap()
                    {
                        answer_card(card, "allow-once");
                        break;
                    }
                }
            };
            let check = task.check_turn(&actor, &id, &access, &starting, &cancel);
            tokio::join!(check, yes).0.unwrap();
            task.recheck = true;
            let previous = Target {
                window_id: Some(7),
                ..Default::default()
            };
            task.target.window_id = Some(8);
            let (answer, card) = tokio::join!(
                task.confirm_window(&actor, &id, previous),
                correct_card(&actor, &mut rx, "use the old window")
            );
            assert_eq!(answer.unwrap_err().to_string(), "No answer");
            answer_card(card, "allow-once");
            assert_eq!(task.turns, 121);
            assert_eq!(task.continuation, Some(Some(true)));
            assert!(task.recheck);
            assert_eq!(task.target.window_id, Some(7));
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn browser_correction_before_approval_preserves_the_page() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut actor, mut rx) = fixture().await;
            let gateway = actor.notifications.gateway.clone();
            support::install_permission_manager(&mut actor, false, gateway);
            let screen = actor.local_screen().unwrap();
            let dir = fixture_browser(screen, "draft").await;
            screen.task.lock().await.browser_approval = Some(Some(true));
            let mut send = call("agent_browser_press");
            send.function.arguments = json!({"key":"Enter","consequence":"Send"}).to_string();
            let correct = async {
                let card = correct_card(&actor, &mut rx, "keep the draft").await;
                answer_card(card, "allow-once");
            };
            tokio::time::timeout(Duration::from_secs(10), async {
                let (outcome, ()) = tokio::join!(actor.execute_tool_calls(vec![send]), correct);
                assert!(matches!(outcome.unwrap(), ToolLoop::Continue));
            })
            .await
            .unwrap();
            assert!(
                support::tool_result_text(&actor, "view")
                    .await
                    .ends_with("No answer")
            );
            assert!(!dir.path().join("draft.close").exists());
            assert!(!dir.path().join("draft.sent").exists());
            assert!(screen.task.lock().await.web.is_some());
            let history = actor.chat_state_handle.get_conversation().await;
            assert!(
                history
                    .last()
                    .unwrap()
                    .text_content()
                    .contains("keep the draft")
            );
            actor.finish_screen(false).await;
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn correction_during_site_lookup_keeps_the_unsent_draft() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut actor, _rx) = fixture().await;
            let gateway = actor.notifications.gateway.clone();
            support::install_permission_manager(&mut actor, false, gateway);
            let screen = actor.local_screen().unwrap();
            let dir = fixture_browser(screen, "draft").await;
            screen.task.lock().await.browser_approval = Some(Some(true));
            let mut fill = call("agent_browser_fill");
            fill.function.arguments =
                json!({"selector":"input","text":"unsaved","consequence":"none"}).to_string();
            let fill = support::prepare_call(&actor, fill).await.unwrap();
            screen.call(&actor, &fill).await;
            assert!(dir.path().join("draft.filled").exists());
            let mut send = call("agent_browser_press");
            send.function.arguments = json!({"key":"Enter","consequence":"Send"}).to_string();
            let send = support::prepare_call(&actor, send).await.unwrap();
            let correct = async {
                while !dir.path().join("draft.reading").exists() {
                    sleep(Duration::from_millis(10)).await;
                }
                screen.correct();
            };
            tokio::time::timeout(Duration::from_secs(10), async {
                let (reply, ()) = tokio::join!(screen.call(&actor, &send), correct);
                assert!(reply.prompt_text.ends_with("No answer"));
                assert!(!dir.path().join("draft.close").exists());
                screen.resume_after_correction();
                let read = support::prepare_call(&actor, call("agent_browser_read"))
                    .await
                    .unwrap();
                std::fs::write(dir.path().join("draft.resume"), "").unwrap();
                assert!(
                    screen
                        .call(&actor, &read)
                        .await
                        .prompt_text
                        .contains("unsaved")
                );
                assert!(!dir.path().join("draft.sent").exists());
            })
            .await
            .unwrap();
            actor.finish_screen(false).await;
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn rejecting_send_with_text_skips_the_remaining_calls() {
    use crate::session::prompt_scope::PromptScope;

    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut actor, mut rx) = fixture().await;
            let gateway = actor.notifications.gateway.clone();
            support::install_permission_manager(&mut actor, false, gateway);
            let screen = actor.local_screen().unwrap();
            let dir = fixture_browser(screen, "draft").await;
            screen.task.lock().await.browser_approval = Some(Some(true));
            let mut send = call("agent_browser_press");
            send.function.arguments = json!({"key":"Enter","consequence":"Send"}).to_string();
            let mut fill = call("agent_browser_fill");
            fill.id = "later".into();
            fill.function.arguments =
                json!({"selector":"input","text":"replace","consequence":"none"}).to_string();
            let message = "leave that field alone";
            let reject = async {
                while let Some(event) = rx.recv().await {
                    if let fuigo_acp_lib::AcpClientMessage::RequestPermission(card) = event {
                        let meta = card.request.meta.as_ref().unwrap();
                        assert_eq!(meta.get("fuigo/screen"), Some(&json!(true)));
                        assert_eq!(meta.get("promptId"), Some(&json!("turn")));
                        assert_eq!(meta.get("originPromptId"), Some(&json!("root")));
                        let choice = acp::SelectedPermissionOutcome::new(
                            acp::PermissionOptionId::new("reject-once"),
                        );
                        let reply = acp::RequestPermissionResponse::new(
                            acp::RequestPermissionOutcome::Selected(choice),
                        )
                        .meta(json!({"followup_message":message}).as_object().cloned());
                        let _ = card.response_tx.send(Ok(reply));
                        break;
                    }
                }
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
                let scope = PromptScope::internal("turn", Some("root".into()));
                tokio::join!(
                    scope.scope(actor.execute_tool_calls(vec![send, fill])),
                    reject
                )
            })
            .await
            .unwrap();
            assert_eq!(result.unwrap(), ToolLoop::FollowupMessage(message.into()));
            assert!(
                support::tool_result_text(&actor, "later")
                    .await
                    .contains("followup")
            );
            assert!(!dir.path().join("draft.sent").exists());
            assert!(!dir.path().join("draft.filled").exists());
            actor.finish_screen(false).await;
        })
        .await;
}

#[tokio::test]
async fn correction_during_sampling_skips_the_reply_until_the_words_are_submitted() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, _rx) = fixture().await;
            let screen = actor.local_screen().unwrap();
            screen.task.lock().await.browser_approval = Some(Some(true));
            actor.buffer_interjection(PendingInterjection {
                text: "use the other window".into(),
                ..Default::default()
            });
            screen.begin_step().await;
            assert!(screen.correction.borrow().is_cancelled());
            let prepared = support::prepare_call(&actor, call("computer"))
                .await
                .unwrap();
            let reply = screen.call(&actor, &prepared).await;
            assert!(
                reply
                    .prompt_text
                    .contains("Skipped after a user correction")
            );
            assert_eq!(screen.task.lock().await.turns, 0);
            assert!(actor.drain_pending_interjections().await.unwrap());
            assert!(!screen.correction.borrow().is_cancelled());
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn correction_keeps_browser_while_draining_words_and_skips_siblings() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, _rx) = fixture().await;
            let screen = actor.local_screen().unwrap();
            let dir = fixture_browser(screen, "hanging").await;
            let mut sibling = call("apps");
            sibling.id = "later".into();
            let correct = async {
                while !dir.path().join("hanging.called").exists() {
                    sleep(Duration::from_millis(10)).await;
                }
                actor.buffer_interjection(PendingInterjection {
                    text: "use the other page".into(),
                    ..Default::default()
                });
                assert_eq!(actor.pending_interjections.len(), 1);
            };
            let run = actor.execute_tool_calls(vec![call("agent_browser_open"), sibling]);
            tokio::time::timeout(Duration::from_secs(10), async {
                let (outcome, ()) = tokio::join!(run, correct);
                assert!(matches!(outcome.unwrap(), ToolLoop::Continue));
            })
            .await
            .unwrap();
            assert!(!dir.path().join("hanging.close").exists());
            assert!(screen.task.lock().await.web.as_ref().unwrap().alive());
            let text = support::tool_result_text(&actor, "view").await;
            assert!(text.contains("uncertain") && text.contains("may still be running"));
            assert!(
                support::tool_result_text(&actor, "later")
                    .await
                    .contains("Skipped")
            );
            let history = actor.chat_state_handle.get_conversation().await;
            assert!(
                history
                    .last()
                    .unwrap()
                    .text_content()
                    .contains("use the other page")
            );
            screen.begin_step().await;
            assert!(!screen.correction.borrow().is_cancelled());
            actor.finish_screen(false).await;
            assert!(dir.path().join("hanging.close").exists());
            assert!(screen.task.lock().await.web.is_none());
        })
        .await;
}

#[tokio::test]
async fn busy_window_stops_the_turn_until_new_input() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut actor, _rx) = fixture().await;
            let (tx, mut commands) = mpsc::unbounded_channel();
            actor.screen.as_mut().unwrap().commands = Some(tx.downgrade());
            let screen = actor.local_screen().unwrap();
            screen.task.lock().await.browser_approval = Some(Some(true));
            let reply = desktop::Reply {
                paused: true,
                result: json!({"isError":true,"content":[]}),
                held: Vec::new(),
            };
            assert!(actor.check_desktop_reply(&reply).is_err());
            assert!(actor.local_screen().is_none());
            let SessionCommand::Cancel(options) = commands.try_recv().unwrap() else {
                panic!("expected Stop");
            };
            assert_eq!(
                options.trigger.as_ref().unwrap().kind(),
                crate::session::CancelKind::StopGesture
            );
            actor.finish_screen(true).await;
            assert!(screen.task.lock().await.browser_approval.is_none());
            screen.begin_turn();
            assert!(actor.local_screen().is_some());
        })
        .await;
}

#[cfg(unix)]
fn desktop_fixture() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let driver = dir.path().join("driver");
    std::fs::write(
        &driver,
        r#"#!/usr/bin/env python3
import json, os, sys, time
from pathlib import Path
os.chdir(os.environ['CUA_DRIVER_RS_HOME'])
calls = []
for line in sys.stdin:
    msg = json.loads(line)
    method = msg['method']
    if method == 'notifications/initialized':
        continue
    if method == 'initialize':
        if Path('hang').exists():
            Path('starting').touch()
            time.sleep(20)
        result = {'protocolVersion':'2025-06-18', 'capabilities':{'tools':{}},
                  'serverInfo':{'name':'desktop','version':'0.87.0'},
                  'instructions':'Select a PID with apps, then use computer.'}
    elif method == 'tools/list':
        schema = {'type':'object','properties':{'select':{'type':'integer'}}}
        schema['properties']['actions'] = {'items':{'properties':{'click':{}}}}
        result = {'tools':[{'name':name,'inputSchema':schema} for name in ['apps','computer']]}
    elif method == 'tools/call':
        args = msg['params']['arguments']
        if Path('unanswered').exists():
            continue
        if msg['params']['name'] == 'list_apps':
            result = {'content':[],'structuredContent':{'apps':[{'pid':42,'name':'Notes'}]}}
            print(json.dumps(dict(jsonrpc='2.0', id=msg['id'], result=result)), flush=True)
            continue
        calls.append((msg['params']['name'],args))
        if Path('pending').exists():
            assert args['actions'] == [{'click':1}]
            text = 'Outcome unconfirmed.'
        elif len(calls) == 1:
            assert calls[0] == ('apps',{'select':42})
            text = 'Selected Notes (pid 42). Observe it with computer({}).'
        else:
            assert calls[1] == ('computer',{'format':'jpeg'})
            text = 'Current view 2 · window 7'
        result = {'content':[{'type':'text','text':text}]}
        if len(calls) == 2:
            result['_meta'] = {'ai.cua/live':{'window':7,'view':2}}
        if Path('background').exists():
            result = {'isError':True,'content':[{'type':'text','text':'1. click refused: background_unavailable.'}]}
    else:
        assert method == 'stop' and (len(calls) == 2 or Path('idle').exists())
        Path('closed').touch()
        result = {'stopped':not Path('uncertain').exists()}
    print(json.dumps(dict(jsonrpc='2.0', id=msg['id'], result=result)), flush=True)
    if calls and Path('exit').exists():
        break
"#,
    )
    .unwrap();
    std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

#[cfg(unix)]
#[tokio::test]
async fn desktop_deadline_starts_after_approval() {
    let dir = desktop_fixture();
    for name in ["idle", "unanswered"] {
        std::fs::write(dir.path().join(name), "").unwrap();
    }
    let session = Session::start(&dir.path().join("driver"), dir.path(), false)
        .await
        .unwrap();
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(310),
        session.desktop().call(
            "apps",
            json!({"consequence":"Send"}),
            &mut approved_access(),
            async |_| {
                sleep(Duration::from_secs(180)).await;
                Some(true)
            },
            Pictures::Automatic,
        ),
    )
    .await
    .unwrap();
    assert!(start.elapsed() >= Duration::from_secs(300));
    assert!(result.err().unwrap().to_string().contains("uncertain"));
    assert!(session.is_stopped());
    tokio::time::resume();
    session.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn first_call_after_desktop_exit_enters_startup() {
    let Some(_home) = fuigo_test_support::env::fresh_process_home(
        "session::acp_session::screen::tests::first_call_after_desktop_exit_enters_startup",
    ) else {
        return;
    };
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, _rx) = fixture().await;
            let screen = actor.local_screen().unwrap();
            let dir = desktop_fixture();
            std::fs::write(dir.path().join("exit"), "").unwrap();
            let session = Session::start(&dir.path().join("driver"), dir.path(), true)
                .await
                .unwrap();
            let mut access = approved_access();
            access.mode = PermissionMode::AlwaysApprove;
            session
                .desktop()
                .call(
                    "apps",
                    json!({"select":42,"consequence":"none"}),
                    &mut access,
                    async |_| None,
                    Pictures::Automatic,
                )
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                while !session.exited() {
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            screen.task.lock().await.desktop = Some(session);
            let prepared = support::prepare_call(&actor, call("apps")).await.unwrap();
            actor.attach_non_interactive.set(true);
            let result = screen.call(&actor, &prepared).await;
            assert!(result.prompt_text.contains("Install "));
            let task = screen.task.lock().await;
            assert!(task.desktop.is_none() && task.lock.is_none() && task.uncertain);
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn actions_planned_before_the_first_view_wait_for_the_next_reply() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut actor, _rx) = fixture().await;
            let gateway = actor.notifications.gateway.clone();
            support::install_permission_manager(&mut actor, true, gateway);
            let screen = actor.local_screen().unwrap();
            let dir = desktop_fixture();
            std::fs::write(dir.path().join("idle"), "").unwrap();
            let session = Session::start(&dir.path().join("driver"), dir.path(), true)
                .await
                .unwrap();
            {
                let mut task = screen.task.lock().await;
                task.desktop = Some(session);
            }
            let run = async |name: &str, args: Value| {
                let mut request = call(name);
                request.function.arguments = args.to_string();
                let prepared = support::prepare_call(&actor, request).await.unwrap();
                screen.call(&actor, &prepared).await.prompt_text
            };
            let look = json!({"consequence":"none"});
            let select = json!({"select":42,"consequence":"none"});
            let planned = json!({"view":2,"actions":[{"click":1}],"consequence":"none"});
            screen.begin_step().await;
            run("apps", select.clone()).await;
            assert!(
                run("computer", planned.clone())
                    .await
                    .contains("No actions sent")
            );
            assert!(
                run("computer", look.clone())
                    .await
                    .contains("Current view 2")
            );
            assert!(run("computer", planned.clone()).await.contains("Skipped"));
            screen.begin_step().await;
            assert!(run("computer", look).await.contains("Current view 2"));
            run("apps", select).await;
            assert!(run("computer", planned).await.contains("No actions sent"));
            let session = screen.task.lock().await.desktop.take().unwrap();
            assert!(session.close().await.certain);
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn stop_interrupts_an_unanswered_desktop_handshake() {
    let dir = desktop_fixture();
    let driver = dir.path().join("driver");
    std::fs::write(dir.path().join("hang"), "").unwrap();
    let cancel = CancellationToken::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        let start = Session::start_cancellable(&driver, dir.path(), false, cancel.clone());
        let stop = async {
            while !dir.path().join("starting").exists() {
                sleep(Duration::from_millis(10)).await;
            }
            cancel.cancel();
        };
        let (result, ()) = tokio::join!(start, stop);
        assert!(result.is_err());
    })
    .await
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn continue_closes_the_desktop_before_waiting_and_checks_window_identity() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, mut rx) = fixture().await;
            let dir = desktop_fixture();
            std::fs::write(dir.path().join("idle"), "").unwrap();
            let session = Session::start(&dir.path().join("driver"), dir.path(), false)
                .await
                .unwrap();
            let mut task = Task {
                desktop: Some(session),
                turns: 120,
                ..Default::default()
            };
            let id = acp::ToolCallId::new("view");
            let access = approved_access();
            let starting = Cell::new(false);
            let cancel = CancellationToken::new();
            let decline = async {
                while let Some(message) = rx.recv().await {
                    if let fuigo_acp_lib::AcpClientMessage::RequestPermission(card) = message {
                        assert!(dir.path().join("closed").exists());
                        answer_card(card, "reject-once");
                        return;
                    }
                }
            };
            let (answer, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    task.check_turn(&actor, &id, &access, &starting, &cancel),
                    decline
                )
            })
            .await
            .unwrap();
            assert_eq!(answer.unwrap_err().to_string(), "No");
            assert!(task.desktop.is_none() && task.lock.is_none());
            let mut target = Target {
                pid: Some(42),
                window_id: Some(7),
                ..Default::default()
            };
            assert!(target.same_window(&target));
            target.window = "Draft".into();
            let other = Target {
                pid: Some(42),
                window_id: Some(8),
                window: "Draft".into(),
                ..Default::default()
            };
            assert!(!target.same_window(&other));
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn an_unconfirmed_desktop_stop_reports_uncertainty() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, mut rx) = fixture().await;
            let dir = desktop_fixture();
            for name in ["idle", "uncertain"] {
                std::fs::write(dir.path().join(name), "").unwrap();
            }
            let session = Session::start(&dir.path().join("driver"), dir.path(), false)
                .await
                .unwrap();
            actor.local_screen().unwrap().task.lock().await.desktop = Some(session);
            actor.finish_screen(true).await;
            let mut warned = false;
            while let Ok(message) = rx.try_recv() {
                if let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = message {
                    let params: Value = serde_json::from_str(args.request.params.get()).unwrap();
                    let text = &params["update"]["message"];
                    assert_ne!(text, "Stopped");
                    warned |= text == "Last action uncertain. Check the screen before continuing.";
                }
            }
            assert!(warned);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_confirmed_background_stop_allows_refresh_with_a_missing_receipt() {
    let dir = desktop_fixture();
    for file in ["idle", "pending"] {
        std::fs::write(dir.path().join(file), "").unwrap();
    }
    let session = Session::start(&dir.path().join("driver"), dir.path(), false)
        .await
        .unwrap();
    session
        .desktop()
        .call(
            "computer",
            json!({"actions":[{"click":1}],"consequence":"none"}),
            &mut approved_access(),
            async |_| None,
            Pictures::Automatic,
        )
        .await
        .unwrap();
    let mut task = Task {
        desktop: Some(session),
        ..Default::default()
    };
    task.stop_desktop(&Cell::new(false), &CancellationToken::new())
        .await
        .unwrap();
    assert!(!task.uncertain);
}

#[cfg(unix)]
#[tokio::test]
async fn reselect_only_selects_pid_and_observes() {
    let dir = desktop_fixture();
    let session = Session::start(&dir.path().join("driver"), dir.path(), false)
        .await
        .unwrap();
    let mut target = Target::default();
    let mut access = approved_access();
    access.mode = PermissionMode::AlwaysApprove;
    target
        .reselect(session.desktop(), 42, &access, true, Pictures::Automatic)
        .await
        .unwrap();
    assert_eq!(target.pid, Some(42));
    assert_eq!(target.window, "7");
    assert!(session.close().await.certain);
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_a_turn_stops_a_hanging_browser() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, _rx) = fixture().await;
            let screen = actor.local_screen().unwrap();
            let dir = fixture_browser(screen, "hanging").await;
            let prepared = support::prepare_call(&actor, call("agent_browser_open"))
                .await
                .unwrap();
            {
                let mut state = actor.state.lock().await;
                state.running_task = Some(support::running_task_stub("task"));
                state
                    .pending_inputs
                    .push_back(support::user_item("task", "test"));
            }
            tokio::select! {
                _ = screen.call(&actor, &prepared) => panic!("browser call returned before Stop"),
                _ = sleep(Duration::from_secs(10)) => panic!("Stop did not reach browser"),
                _ = async {
                    while !dir.path().join("hanging.called").exists() {
                        sleep(Duration::from_millis(10)).await;
                    }
                    let _ = actor.cancel_running_task(crate::session::CancelOptions {
                        trigger: Some(crate::session::CancelTrigger::CtrlC),
                        user_initiated: true, ..Default::default()
                    }).await;
                } => {}
            }
            assert!(dir.path().join("hanging.close").exists());
            assert!(screen.task.lock().await.web.is_none());
            assert!(actor.local_screen().is_none());
            screen.begin_turn();
            assert!(actor.local_screen().is_some());
            assert!(!screen.busy());
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn panic_completes_the_turn_and_releases_the_browser() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, _rx) = fixture().await;
            let screen = actor.local_screen().unwrap();
            let dir = fixture_browser(screen, "hanging").await;
            let task = support::running_task_stub("front");
            let identity = task.identity.clone();
            let (front, response) = support::user_item_with_rx("front", "test");
            {
                let mut state = actor.state.lock().await;
                state
                    .pending_inputs
                    .extend([front, support::user_item("next", "test")]);
                state.running_task = Some(task);
            }
            let result = guard_turn(async {
                let _task = screen.task.lock().await;
                panic!("interrupted prompt");
            })
            .await;
            assert!(result.is_err());
            assert!(
                actor
                    .handle_completion(
                        "front".into(),
                        TurnEpoch::default(),
                        &identity,
                        result,
                        Some(0)
                    )
                    .await
            );
            assert!(response.await.unwrap().is_err());
            assert!(dir.path().join("hanging.close").exists());
            assert!(screen.task.lock().await.web.is_none());
            let state = actor.state.lock().await;
            assert!(state.running_task.is_none());
            assert_eq!(state.pending_inputs.front().unwrap().prompt_id, "next");
        })
        .await;
}

#[tokio::test]
async fn host_screen_ownership_gates_spawn_and_resident_dispatch() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let config = crate::agent::config::Config::new_from_toml_cfg(
                &toml::from_str("toolset.screen = true").unwrap(),
            )
            .unwrap();
            let (mut actor, _rx) = fixture().await;
            let caps = actor.notifications.client_caps.clone();
            caps.screen.lock().leader = true;
            actor.screen = Screen::configured(
                &caps,
                ClientType::Generic,
                None,
                &Default::default(),
                &config.toolset,
            );
            let mut tools = Vec::new();
            actor.local_screen().unwrap().offer(&mut tools);
            assert!(tools.iter().any(|t| t.name == "computer"));
            caps.screen.lock().host_owns_screen = Some(true);
            assert!(actor.local_screen().is_none());
            assert!(
                actor
                    .screen_question(
                        &acp::ToolCallId::new("view"),
                        &mut Photos::default(),
                        "Use Notes for this task?".into()
                    )
                    .await
                    .is_err()
            );
            actor.finish_screen(true).await;
            actor.screen.as_ref().unwrap().begin_turn();
            assert!(actor.local_screen().is_none());
            actor.set_client_mcp_seed(
                vec![acp::McpServer::Stdio(acp::McpServerStdio::new(
                    "computer", "fixture",
                ))]
                .into(),
            );
            caps.screen.lock().host_owns_screen = None;
            assert!(actor.local_screen().is_none());
            caps.screen.lock().host_owns_screen = Some(false);
            assert!(actor.local_screen().is_some());
        })
        .await;
}

#[test]
fn a_view_names_the_program_and_window() {
    let reply = |text: &str| json!({"isError":true,"content":[{"type":"text","text":text}]});
    let mut target = Target::default();
    target.observe(&reply(
        "Selected Notes (pid 42). Observe it with computer({}).",
    ));
    target.observe(&reply(r#"Windows: {"7":{"title":"Draft"}}"#));
    let mut view = reply("Current view 3 · window 7\n- [1] Draft");
    view["_meta"]["ai.cua/live"]["window"] = json!(7);
    target.observe(&view);
    assert_eq!(target.pid, Some(42));
    assert_eq!(target.app.as_deref(), Some("Notes"));
    assert_eq!(target.window, "Draft");
}

#[test]
fn trim_only_screen_images_in_groups_of_ten() {
    let screen = configured("toolset.screen = true").unwrap();
    let mut request = ConversationRequest::default();
    for index in 0..22 {
        if index == 21 {
            screen.prepare_request(&mut request);
            assert!(request.items.iter().all(|item| {
                !matches!(item, ConversationItem::ToolResult(r) if r.images.len() != 1)
            }));
        }
        let id = index.to_string();
        request
            .items
            .push(ConversationItem::assistant_tool_calls(vec![
                fuigo_sampling_types::ToolCall {
                    name: (if index == 0 { "read_file" } else { "computer" }).into(),
                    id: id.clone().into(),
                    arguments: "{}".into(),
                },
            ]));
        request
            .items
            .push(ConversationItem::tool_result_with_images(
                id,
                format!("view {index}"),
                vec![ContentPart::Image {
                    url: "image".into(),
                }],
            ));
        if index != 0
            && let Some(ConversationItem::ToolResult(r)) = request.items.last_mut()
        {
            r.keep_screen_local("session".into(), Some("provider".into()));
            r.present_screen("session", "provider");
        }
    }
    screen.prepare_request(&mut request);
    let counts: Vec<_> = request
        .items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(r) => {
                assert_eq!(r.content.as_ref(), format!("view {}", r.tool_call_id));
                Some(r.images.len())
            }
            _ => None,
        })
        .collect();
    assert_eq!(counts, [vec![1], vec![0; 10], vec![1; 11]].concat());
}

#[tokio::test]
async fn photo_record_uses_held_and_returned_views_only_at_milestones() {
    use crate::session::persistence::SCREEN_PHOTOS;
    use base64::Engine as _;
    tokio::task::LocalSet::new().run_until(async {
        let (mut actor, rx) = fixture().await;
        let dir = tempfile::tempdir().unwrap();
        let writer = fuigo_session_writer::SessionWriter::try_claim(
            uuid::Uuid::now_v7().to_string(), dir.path().join("session"),
        ).unwrap();
        Arc::get_mut(&mut actor.rebuild_spec).unwrap().session_writer = Some(writer.clone());
        let questions = answer_twice(rx);
        let mut png = Vec::new();
        image::ImageBuffer::from_pixel(16, 16, image::Rgba([1u8, 2, 3, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let image = json!({"type":"image","data":base64::engine::general_purpose::STANDARD.encode(&png)});
        let screen = actor.local_screen().unwrap();
        let mut task = screen.task.lock().await;
        let photos = &mut task.photos[0];
        photos.opened(&actor, "Notes/One").await;
        let text = json!({"content":[]});
        photos.view(&actor, &text, std::slice::from_ref(&image)).await;
        photos.view(&actor, &text, std::slice::from_ref(&image)).await;
        assert_eq!(actor.screen_question(&acp::ToolCallId::new("view"), photos, "Continue?".into()).await.unwrap(), Some(true));
        assert_eq!(questions.get(), 1);
        photos.view(&actor, &json!({"content":[image]}), &[]).await;
        assert_eq!(text, json!({"content":[]}));
        drop(task);
        actor.finish_screen(false).await;
        let folder = writer.dir().join(SCREEN_PHOTOS);
        let files: Vec<_> = std::fs::read_dir(&folder).unwrap().map(|f| f.unwrap().path()).collect();
        assert_eq!(files.len(), 4);
        for moment in ["first", "before", "after", "last"] {
            let suffix = format!("-NotesOne-{moment}.png");
            let path = files.iter().find(|p| p.to_string_lossy().ends_with(suffix.as_str())).unwrap();
            assert!(std::fs::read(path).unwrap() == png);
        }
        let mut page = Photos::default();
        page.opened(&actor, "example.org").await;
        page.asked = true;
        page.view(&actor, &text, &[]).await;
        let note = std::fs::read_dir(&folder).unwrap().map(|f| f.unwrap().path())
            .find(|p| p.to_string_lossy().ends_with("-example.org-after.txt")).unwrap();
        assert!(std::fs::read_to_string(note).unwrap().contains("no usable image"));
        writer.delete_tree().await.unwrap();
        assert!(!folder.exists());
    }).await;
}

#[tokio::test]
async fn resized_view_maps_input_back_to_the_driver() {
    use base64::Engine as _;
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, _rx) = fixture().await;
            let screen = actor.local_screen().unwrap();
            let mut bytes = std::io::Cursor::new(Vec::new());
            image::RgbImage::new(4000, 1000)
                .write_to(&mut bytes, image::ImageFormat::Png)
                .unwrap();
            let data = base64::engine::general_purpose::STANDARD.encode(bytes.into_inner());
            {
                let mut task = screen.task.lock().await;
                task.photos[0].last = Some(data.clone());
                task.target
                    .observe(&json!({"_meta":{"ai.cua/live":{"view":3,"window":7}}}));
            }
            actor
                .normalize_screen_images(vec![acp::ImageContent::new(data, "image/png")])
                .await;
            let mut args = json!({"view":3,"actions":[
                {"click":{"point":[1000,250]}},{"drag":[20,30,40,50]},
                {"scroll":{"x":200,"y":100,"amount":3,"direction":"up"}},
                {"hover":[50,100]},{"type":{"point":[5,6],"value":"a"}},{"click":{"row":2}},
                {"scroll":["80","25","down",3]},{"double_click":[10,20]}
            ]});
            let task = screen.task.lock().await;
            task.target.prepare_input(&mut args).unwrap();
            let steps = &args["actions"];
            assert_eq!(steps[0]["click"]["point"], json!([2000, 500]));
            assert_eq!(steps[1]["drag"], json!([40, 60, 80, 100]));
            assert_eq!(
                steps[2]["scroll"],
                json!({"x":400,"y":200,"amount":3,"direction":"up"})
            );
            assert_eq!(steps[3]["hover"], json!([100, 200]));
            assert_eq!(steps[4]["type"]["point"], json!([10, 12]));
            assert_eq!(steps[5]["click"]["row"], 2);
            assert_eq!(steps[6]["scroll"], json!([160, 50, "down", 3]));
            assert_eq!(steps[7]["double_click"], json!([20, 40]));
            let mut outside = json!({"view":3,"actions":[{"click":{"point":[2000,0]}}]});
            assert!(task.target.prepare_input(&mut outside).is_err());
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn foreground_refresh_opens_the_same_window() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let driver = dir.path().join("driver");
    std::fs::write(&driver, r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if 'id' not in msg:
        continue
    method = msg['method']
    if method == 'initialize':
        result = {'protocolVersion':msg['params']['protocolVersion'],'capabilities':{'tools':{}},
                  'serverInfo':{'name':'desktop','version':'0.87.0'},
                  'instructions':'Select a PID with apps, then use computer.'}
    elif method == 'tools/list':
        result = {'tools':[{'name':name,'inputSchema':{'type':'object','properties':{key:{}}}}
                           for name,key in [('apps','select'),('computer','window')]]}
    elif method == 'stop':
        result = {'stopped':True}
    elif msg['params']['name'] == 'apps':
        result = {'content':[{'type':'text','text':'Selected Notes (pid 42). Observe it with computer({}).'}]}
    elif msg['params']['name'] == 'list_apps':
        result = {'content':[],'structuredContent':{'apps':[{'pid':42,'name':'Notes'}]}}
    else:
        args = msg['params']['arguments']
        assert 'actions' not in args
        result = {'content':[],'_meta':{'ai.cua/live':{'window':args.get('window',7)}}}
    print(json.dumps(dict(jsonrpc='2.0', id=msg['id'], result=result)), flush=True)
"#).unwrap();
    std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o700)).unwrap();
    let session = Session::start(&driver, dir.path(), true).await.unwrap();
    let mut target = Target {
        pid: Some(42),
        window_id: Some(8),
        ..Default::default()
    };
    let mut access = approved_access();
    access.mode = PermissionMode::AlwaysApprove;
    target
        .reselect(session.desktop(), 42, &access, true, Pictures::Automatic)
        .await
        .unwrap();
    assert_eq!(target.window_id, Some(8));
    // With `computer` switched off, only the selection comes back.
    let reply = target
        .reselect(session.desktop(), 42, &access, false, Pictures::Automatic)
        .await
        .unwrap();
    assert_eq!((target.pid, target.window_id), (Some(42), None));
    assert!(reply.result["_meta"].is_null());
    assert!(session.close().await.certain);
}

#[test]
fn mac_notice_names_only_missing_permissions() {
    let notice = permission_notice(false, true).unwrap();
    assert!(notice.contains("Accessibility") && !notice.contains("Screen Recording"));
    assert!(notice.contains("terminal") && notice.contains("System Settings → Privacy & Security"));
    let notice = permission_notice(true, false).unwrap();
    assert!(notice.contains("Screen Recording") && !notice.contains("Accessibility"));
    assert!(permission_notice(true, true).is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn hung_browser_call_expires_without_manual_stop() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, _rx) = fixture().await;
            let screen = actor.local_screen().unwrap();
            screen.task.lock().await.browser_approval = Some(Some(true));
            let dir = fixture_browser(screen, "hanging").await;
            let mut open = call("agent_browser_open");
            open.function.arguments = json!({"consequence":"none","timeoutMs":200}).to_string();
            let open = support::prepare_call(&actor, open).await.unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(8), screen.call(&actor, &open))
                .await
                .unwrap();
            assert!(reply.prompt_text.contains("uncertain"));
            assert!(dir.path().join("hanging.called").exists());
            assert!(dir.path().join("hanging.close").exists());
            assert!(screen.task.lock().await.web.is_none());
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn stalled_site_lookup_ends_before_the_approval_prompt() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut actor, mut rx) = fixture().await;
            let gateway = actor.notifications.gateway.clone();
            support::install_permission_manager(&mut actor, false, gateway);
            let screen = actor.local_screen().unwrap();
            screen.task.lock().await.browser_approval = Some(Some(true));
            let dir = fixture_browser(screen, "hanging").await;
            let mut send = call("agent_browser_press");
            send.function.arguments =
                json!({"key":"Enter","consequence":"Send","timeoutMs":200}).to_string();
            let send = support::prepare_call(&actor, send).await.unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(8), screen.call(&actor, &send))
                .await
                .unwrap();
            assert!(reply.prompt_text.contains("Browser address uncertain"));
            assert!(dir.path().join("hanging.close").exists());
            while let Ok(message) = rx.try_recv() {
                assert!(!matches!(
                    message,
                    fuigo_acp_lib::AcpClientMessage::RequestPermission(_)
                ));
            }
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_forced_browser_exit_makes_room_without_a_warning() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (actor, _rx) = fixture().await;
            let screen = actor.local_screen().unwrap();
            let dir = fixture_browser(screen, "stuck").await;
            let mut task = screen.task.lock().await;
            task.web.as_ref().unwrap().stop();
            task.discard_dead_browser().await.unwrap();
            assert!(dir.path().join("stuck.close").exists());
            assert!(!task.browser_uncertain && task.web.is_none());
        })
        .await;
}
