//! REM/R3: the phone's verbs through the endpoint and the dashboard's shared cores (W-REMOTE 3.4 and 9).

use super::*;
use crate::phone::endpoint::{DeviceId, Endpoint, Gate, StoreGate, permission_card};
use serde_json::{Value, json};

const DEVICE: DeviceId = [7; 16];
const SESSION: &str = "test-session";

struct Open;

impl Gate for Open {
    fn allows(&mut self, _: &DeviceId) -> bool {
        true
    }
}

fn send(app: &mut AppView, endpoint: &mut Endpoint, message: Value) -> (Vec<Value>, Vec<Effect>) {
    let handled = endpoint.handle(app, &DEVICE, &mut Open, message.to_string().as_bytes());
    (handled.replies, handled.effects)
}

type Response = tokio::sync::oneshot::Receiver<Result<acp::RequestPermissionResponse, acp::Error>>;

/// Queue a permission request with these (id, kind) options and an edit of `diff_bytes` new bytes.
fn queue_permission(
    app: &mut AppView,
    tool_call: &str,
    options: &[(&str, acp::PermissionOptionKind)],
    diff_bytes: usize,
    subagent: Option<&str>,
) -> Response {
    use crate::views::permission_view::{PermissionFocus, PermissionViewState};
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    let (response_tx, response_rx) = tokio::sync::oneshot::channel();
    let request = acp::RequestPermissionRequest::new(
        acp::SessionId::new(Arc::from(subagent.unwrap_or(SESSION))),
        acp::ToolCallUpdate::new(
            acp::ToolCallId::new(Arc::from(tool_call)),
            acp::ToolCallUpdateFields::new()
                .raw_input(Some(json!({ "command": "cargo test" })))
                .content(Some(vec![acp::ToolCallContent::Diff(
                    acp::Diff::new("src/lib.rs", "x".repeat(diff_bytes))
                        .old_text(Some("old\n".to_owned())),
                )])),
        ),
        options
            .iter()
            .map(|(id, kind)| {
                acp::PermissionOption::new(
                    acp::PermissionOptionId::new(Arc::from(*id)),
                    id.to_string(),
                    *kind,
                )
            })
            .collect(),
    );
    let options = request.options.clone();
    let id = agent.permission_queue.len() + 1;
    agent.permission_queue.push_back(PermissionViewState {
        request: fuigo_acp_lib::AcpArgs {
            request,
            response_tx,
        },
        id,
        focus: PermissionFocus::Options,
        options,
        active_idx: 0,
        bash_highlights: None,
        bash_selection_count: 0,
        bash_deny_selection_count: 0,
        bash_command_raw: None,
        mcp_scope: None,
        title: format!("Run {tool_call}"),
        description: vec![],
        args_expanded: false,
        desc_scroll: 0,
        subagent_label: subagent.map(str::to_owned),
        auto_review: None,
        painted_rows: vec![],
        pattern: String::new(),
        options_scroll_offset: 0,
    });
    response_rx
}

const ONCE: &[(&str, acp::PermissionOptionKind)] = &[
    ("allow-once", acp::PermissionOptionKind::AllowOnce),
    (
        "allow-always-command",
        acp::PermissionOptionKind::AllowAlways,
    ),
    ("allow-always-mcp", acp::PermissionOptionKind::AllowAlways),
    (
        "enable-always-approve",
        acp::PermissionOptionKind::AllowOnce,
    ),
    ("reject-once", acp::PermissionOptionKind::RejectOnce),
];

/// The `pending` object the phone was shown for the front request.
fn shown(app: &AppView) -> Value {
    let front = app.agents[&AgentId(0)].permission_queue.front().unwrap();
    permission_card(SESSION, front).pending()
}

fn answer(pending: &Value, choice: &str) -> Value {
    json!({
        "op": "answer",
        "session": SESSION,
        "tool_call_id": pending["tool_call_id"],
        "digest": pending["digest"],
        "choice": { "id": choice },
    })
}

fn selected(response: &mut Response) -> Option<String> {
    match response.try_recv() {
        Ok(Ok(acp::RequestPermissionResponse {
            outcome: acp::RequestPermissionOutcome::Selected(selected),
            ..
        })) => Some(selected.option_id.0.to_string()),
        _ => None,
    }
}

fn prompt(text: &str, id: &str) -> Value {
    json!({ "op": "prompt", "session": SESSION, "text": text, "client_msg_id": id })
}

#[test]
fn a_phone_prompt_is_queued_as_the_users_own_prompt() {
    let mut app = test_app_with_agent();
    let mut endpoint = Endpoint::default();
    let (replies, effects) = send(&mut app, &mut endpoint, prompt("please continue", "m1"));
    assert_eq!(replies, vec![json!({ "op": "ack", "client_msg_id": "m1" })]);
    assert!(matches!(
        effects.as_slice(),
        [Effect::SendPrompt { text, .. }] if text.text == "please continue"
    ));
    assert!(app.agents[&AgentId(0)].session.state.is_turn_running());
    // A running session keeps the next one queued, as typing does.
    let (_, effects) = send(&mut app, &mut endpoint, prompt("after this", "m2"));
    assert!(effects.is_empty());
    assert_eq!(app.agents[&AgentId(0)].session.queue_len(), 1);
}

#[test]
fn slash_commands_shell_lines_and_exit_are_refused_before_the_queue() {
    let mut app = test_app_with_agent();
    let mut endpoint = Endpoint::default();
    for (n, text) in [
        "/compact",
        " /always-approve",
        "exit",
        "!rm -rf build",
        "  !ls",
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("s{n}");
        let (replies, effects) = send(&mut app, &mut endpoint, prompt(text, &id));
        assert_eq!(
            replies,
            vec![json!({ "op": "err", "code": "slash", "client_msg_id": id })],
            "{text}"
        );
        assert!(effects.is_empty(), "{text}");
    }
    let agent = &app.agents[&AgentId(0)];
    assert_eq!(agent.session.queue_len(), 0);
    assert!(agent.session.state.is_idle());
}

#[test]
fn a_repeated_client_msg_id_is_queued_once() {
    let mut app = test_app_with_agent();
    let mut endpoint = Endpoint::default();
    app.agents.get_mut(&AgentId(0)).unwrap().session.state = AgentState::TurnRunning;
    let first = send(&mut app, &mut endpoint, prompt("once", "same"));
    let again = send(&mut app, &mut endpoint, prompt("once", "same"));
    assert_eq!(first.0, again.0, "the repeat gets the original ack");
    assert_eq!(app.agents[&AgentId(0)].session.queue_len(), 1);
    // Another device has its own ids.
    let other = endpoint.handle(
        &mut app,
        &[8; 16],
        &mut Open,
        prompt("once", "same").to_string().as_bytes(),
    );
    assert_eq!(other.replies, first.0);
    assert_eq!(app.agents[&AgentId(0)].session.queue_len(), 2);
}

#[test]
fn screen_questions_are_terminal_only() {
    let mut app = test_app_with_agent();
    let _response = queue_permission(&mut app, "view", ONCE, 10, None);
    let front = agent0(&mut app).permission_queue.front_mut().unwrap();
    front.title = "private window".into();
    front.request.request.meta = json!({"fuigo/screen":true}).as_object().cloned();
    let pending = shown(&app);
    assert_eq!(pending["kind"], "terminal");
    assert_eq!(pending["options"], json!([]));
    assert!(!pending.to_string().contains("private window"));
}

#[test]
fn an_answer_selects_allow_once_on_the_front_request() {
    let mut app = test_app_with_agent();
    let mut endpoint = Endpoint::default();
    let mut response = queue_permission(&mut app, "tc-1", ONCE, 10, None);
    let pending = shown(&app);
    // The phone sees the full command line and diff and only the two once-only options.
    assert!(pending["detail"].as_str().unwrap().contains("cargo test"));
    assert!(pending["diff"].as_str().unwrap().contains("+xxxxxxxxxx"));
    let offered: Vec<&str> = pending["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap())
        .collect();
    assert_eq!(offered, ["allow-once", "reject-once"]);
    let (replies, _) = send(&mut app, &mut endpoint, answer(&pending, "allow-once"));
    assert!(replies.is_empty());
    assert_eq!(selected(&mut response).as_deref(), Some("allow-once"));
    assert!(app.agents[&AgentId(0)].permission_queue.is_empty());
}

#[test]
fn stale_mismatched_and_non_front_answers_are_dropped() {
    let mut app = test_app_with_agent();
    let mut endpoint = Endpoint::default();
    let mut first = queue_permission(&mut app, "tc-1", ONCE, 10, None);
    let mut second = queue_permission(&mut app, "tc-2", ONCE, 10, None);
    let front = shown(&app);
    // The second request is not the front one.
    let behind = permission_card(
        SESSION,
        app.agents[&AgentId(0)].permission_queue.get(1).unwrap(),
    )
    .pending();
    let mut wrong_digest = answer(&front, "allow-once");
    wrong_digest["digest"] = json!(base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        [0u8; 32]
    ));
    let mut wrong_call = answer(&front, "allow-once");
    wrong_call["tool_call_id"] = json!("tc-gone");
    for message in [answer(&behind, "allow-once"), wrong_digest, wrong_call] {
        let (replies, _) = send(&mut app, &mut endpoint, message);
        assert_eq!(replies, vec![json!({ "op": "err", "code": "stale" })]);
    }
    assert_eq!(app.agents[&AgentId(0)].permission_queue.len(), 2);
    assert!(selected(&mut first).is_none() && selected(&mut second).is_none());
    // A changed request behind the same id is stale too: the digest covers the diff.
    app.agents
        .get_mut(&AgentId(0))
        .unwrap()
        .permission_queue
        .front_mut()
        .unwrap()
        .title = "Run something else".to_owned();
    let (replies, _) = send(&mut app, &mut endpoint, answer(&front, "allow-once"));
    assert_eq!(replies, vec![json!({ "op": "err", "code": "stale" })]);
    assert!(selected(&mut first).is_none());
}

#[test]
fn persistent_grants_and_always_approve_are_refused_before_the_selection() {
    let mut app = test_app_with_agent();
    let mut endpoint = Endpoint::default();
    let mut response = queue_permission(&mut app, "tc-1", ONCE, 10, None);
    let pending = shown(&app);
    for choice in [
        "allow-always-command",
        "allow-always-mcp",
        "enable-always-approve",
    ] {
        let (replies, _) = send(&mut app, &mut endpoint, answer(&pending, choice));
        assert_eq!(
            replies,
            vec![json!({ "op": "err", "code": "denied" })],
            "{choice}"
        );
    }
    assert_eq!(app.agents[&AgentId(0)].permission_queue.len(), 1);
    assert!(selected(&mut response).is_none());
    assert!(!app.agents[&AgentId(0)].session.is_yolo());
}

#[test]
fn a_cut_diff_refuses_allow_and_still_accepts_reject() {
    let mut app = test_app_with_agent();
    let mut endpoint = Endpoint::default();
    let mut response = queue_permission(&mut app, "tc-1", ONCE, 300 * 1024, None);
    let pending = shown(&app);
    assert_eq!(pending["truncated"], json!(true));
    assert!(pending["diff"].as_str().unwrap().len() <= 256 * 1024);
    let (replies, _) = send(&mut app, &mut endpoint, answer(&pending, "allow-once"));
    assert_eq!(replies, vec![json!({ "op": "err", "code": "denied" })]);
    assert!(selected(&mut response).is_none());
    send(&mut app, &mut endpoint, answer(&pending, "reject-once"));
    assert_eq!(selected(&mut response).as_deref(), Some("reject-once"));
}

#[test]
fn a_subagent_request_is_answered_through_its_parent() {
    let mut app = test_app_with_agent();
    let mut endpoint = Endpoint::default();
    let mut response = queue_permission(&mut app, "tc-sub", ONCE, 10, Some("child-session"));
    let pending = shown(&app);
    assert_eq!(pending["session"], json!(SESSION));
    send(&mut app, &mut endpoint, answer(&pending, "allow-once"));
    assert_eq!(selected(&mut response).as_deref(), Some("allow-once"));
    // The child's own session id is not a row the phone can drive.
    let (replies, effects) = send(
        &mut app,
        &mut endpoint,
        json!({ "op": "prompt", "session": "child-session", "text": "hi", "client_msg_id": "c1" }),
    );
    assert_eq!(replies[0]["code"], json!("invalid"));
    assert!(effects.is_empty());
}

#[serial_test::serial(FUIGO_AGENT_DASHBOARD)]
#[test]
fn new_copies_the_source_session_and_ignores_the_dashboard_staging() {
    use crate::views::dashboard::DashboardDispatchMode;
    let mut app = test_app_with_two_agents();
    {
        let source = app.agents.get_mut(&AgentId(0)).unwrap();
        source.session.cwd = PathBuf::from("/tmp/phone-source");
        source.session.is_worktree = true;
    }
    open_dashboard(&mut app);
    app.dashboard.as_mut().unwrap().pending_mode = DashboardDispatchMode::AlwaysApprove;
    let view = app.active_view;
    let mut endpoint = Endpoint::default();
    let (replies, effects) = send(
        &mut app,
        &mut endpoint,
        json!({ "op": "new", "source_session": SESSION }),
    );
    assert_eq!(replies[0]["op"], json!("rows"));
    let [
        Effect::CreateSession {
            agent_id,
            cwd,
            permission_mode_override,
            ..
        },
    ] = effects.as_slice()
    else {
        panic!("one CreateSession, got {effects:?}");
    };
    assert_eq!(cwd, &PathBuf::from("/tmp/phone-source"));
    assert_eq!(
        *permission_mode_override,
        Some(crate::app::actions::PermissionModeKind::Ask)
    );
    let created = &app.agents[agent_id];
    assert!(created.session.is_worktree && !created.session.is_yolo());
    assert_eq!(app.active_view, view, "the terminal's view is unchanged");
}

#[test]
fn unknown_ops_and_fields_change_nothing() {
    let mut app = test_app_with_agent();
    let mut endpoint = Endpoint::default();
    let mut response = queue_permission(&mut app, "tc-1", ONCE, 10, None);
    let pending = shown(&app);
    for (message, code) in [
        (
            json!({ "op": "fs/read_file", "path": "/etc/passwd" }),
            "unsupported",
        ),
        (
            json!({ "op": "set_mode", "session": SESSION, "mode": "yolo" }),
            "unsupported",
        ),
        (
            json!({ "op": "terminal/create", "command": "sh" }),
            "unsupported",
        ),
        (json!({ "session": SESSION }), "invalid"),
        (json!({ "op": "list", "extra": 1 }), "invalid"),
    ] {
        let (replies, effects) = send(&mut app, &mut endpoint, message);
        assert_eq!(replies, vec![json!({ "op": "err", "code": code })]);
        assert!(effects.is_empty());
    }
    let mut extra = answer(&pending, "allow-once");
    extra["always"] = json!(true);
    let (replies, _) = send(&mut app, &mut endpoint, extra);
    assert_eq!(replies, vec![json!({ "op": "err", "code": "invalid" })]);
    assert!(selected(&mut response).is_none());
    assert!(!app.agents[&AgentId(0)].session.is_yolo());
    assert_eq!(app.agents[&AgentId(0)].session.queue_len(), 0);
}

/// A revoke written by another process is seen at the next message, with no watch event: the answer is refused.
#[test]
fn a_revoke_in_another_process_refuses_the_next_answer() {
    use fuigo_shell::phone::devices::{CounterObservation, Device, DeviceStore, PairingCounters};
    use fuigo_shell::phone::keys::{StaticKey, key_id};
    let home = tempfile::tempdir().unwrap();
    let sub = uuid::Uuid::from_u128(42);
    let host = StaticKey::load_or_create(home.path()).unwrap();
    let mut counters = PairingCounters::default();
    assert_eq!(counters.observe(sub, 1), CounterObservation::Increased);
    let phone = [7u8; 32];
    let device = key_id(&phone);
    let device_id =
        base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, device);
    DeviceStore::new(home.path())
        .pair_confirmed(
            Device {
                sub,
                device_id: device_id.clone(),
                name: "Phone".to_owned(),
                x25519_pub: phone,
                pairing_counter: 1,
                paired_unix: 1,
                last_seen_unix: 1,
                push: None,
                confirmation: String::new(),
            },
            &counters,
            &host,
        )
        .unwrap();
    // Remote is off by default: the production gate refuses even a paired phone.
    let sessions = std::sync::Arc::new(fuigo_shell::phone::auth::Sessions::new(home.path()));
    let mut production = StoreGate::production(home.path(), sub, 1, sessions).unwrap();
    let mut app = test_app_with_agent();
    let mut endpoint = Endpoint::default();
    let off = endpoint.handle(&mut app, &device, &mut production, br#"{"op":"list"}"#);
    assert_eq!(off.replies, vec![json!({ "op": "err", "code": "denied" })]);
    let mut gate = StoreGate::new(home.path(), sub, 1, Box::new(|_| true)).unwrap();
    let mut response = queue_permission(&mut app, "tc-1", ONCE, 10, None);
    let pending = shown(&app);
    let list = endpoint.handle(&mut app, &device, &mut gate, br#"{"op":"list"}"#);
    assert_eq!(list.replies[0]["op"], json!("rows"));
    // After Unpair all the relay's counter is higher: the old pairing no longer qualifies.
    let mut raised = StoreGate::new(home.path(), sub, 2, Box::new(|_| true)).unwrap();
    let refused = endpoint.handle(&mut app, &device, &mut raised, br#"{"op":"list"}"#);
    assert_eq!(
        refused.replies,
        vec![json!({ "op": "err", "code": "denied" })]
    );
    // Another process revokes the phone.
    DeviceStore::new(home.path())
        .revoke(sub, &device_id)
        .unwrap();
    let message = answer(&pending, "allow-once").to_string();
    let handled = endpoint.handle(&mut app, &device, &mut gate, message.as_bytes());
    assert_eq!(
        handled.replies,
        vec![json!({ "op": "err", "code": "denied" })]
    );
    assert!(selected(&mut response).is_none());
    assert_eq!(app.agents[&AgentId(0)].permission_queue.len(), 1);
    // Remote turned off or signed out refuses the same way.
    let mut off = StoreGate::new(home.path(), sub, 1, Box::new(|_| false)).unwrap();
    let refused = endpoint.handle(&mut app, &device, &mut off, br#"{"op":"list"}"#);
    assert_eq!(
        refused.replies,
        vec![json!({ "op": "err", "code": "denied" })]
    );
}

/// Review note 3: the card carries the subagent's label and the auto-review reason the terminal shows, and both are
/// part of what an answer's digest covers.
#[test]
fn a_card_shows_the_subagent_label_and_the_auto_review_reason() {
    let mut app = test_app_with_agent();
    let mut endpoint = Endpoint::default();
    let mut response = queue_permission(&mut app, "tc-1", ONCE, 10, None);
    let front = app
        .agents
        .get_mut(&AgentId(0))
        .unwrap()
        .permission_queue
        .front_mut()
        .unwrap();
    front.subagent_label = Some("subagent: worker".into());
    front.auto_review = Some("writes outside the project".into());
    let replies = send(
        &mut app,
        &mut endpoint,
        json!({ "op": "subscribe", "session": SESSION }),
    )
    .0;
    let pending = replies
        .iter()
        .find(|r| r["op"] == json!("pending"))
        .unwrap();
    let detail = pending["detail"].as_str().unwrap();
    assert!(detail.starts_with("subagent: worker\n"), "{detail}");
    assert!(
        detail.ends_with("\nAuto-review: writes outside the project"),
        "{detail}"
    );
    let (replies, _) = send(&mut app, &mut endpoint, answer(pending, "allow-once"));
    assert!(replies.is_empty(), "{replies:?}");
    assert_eq!(selected(&mut response).as_deref(), Some("allow-once"));
}

/// A request whose detail cannot be shown whole is answered in the terminal only. The phone gets a
/// `terminal` card that says so and fits one message; an answer, even with the full card's digest, is refused and the
/// request stays queued for the terminal.
#[test]
fn a_detail_too_long_to_show_is_answered_in_the_terminal_only() {
    let mut app = test_app_with_agent();
    let mut endpoint = Endpoint::default();
    let mut response = queue_permission(&mut app, "tc-1", ONCE, 10, None);
    app.agents
        .get_mut(&AgentId(0))
        .unwrap()
        .permission_queue
        .front_mut()
        .unwrap()
        .description = vec!["x".repeat(70 * 1024)];
    let replies = send(
        &mut app,
        &mut endpoint,
        json!({ "op": "subscribe", "session": SESSION }),
    )
    .0;
    let pending = replies
        .iter()
        .find(|r| r["op"] == json!("pending"))
        .unwrap();
    assert_eq!(pending["kind"], json!("terminal"));
    assert_eq!(pending["options"], json!([]));
    assert!(pending["title"].as_str().unwrap().contains("terminal"));
    assert!(pending.to_string().len() < 8 * 1024);
    let full = shown(&app);
    let (replies, _) = send(&mut app, &mut endpoint, answer(&full, "allow-once"));
    assert_eq!(replies, vec![json!({ "op": "err", "code": "denied" })]);
    assert!(selected(&mut response).is_none());
    assert_eq!(app.agents[&AgentId(0)].permission_queue.len(), 1);
}

// ---- Slice 2: the mirror (peek, subscribe, bounded queue, resync, pending and resolved) ----

fn agent0(app: &mut AppView) -> &mut AgentView {
    app.agents.get_mut(&AgentId(0)).unwrap()
}

/// Append to the newest (streaming) agent message, as the ACP handler does for a text delta.
fn stream_chunk(app: &mut AppView, chunk: &str) {
    let entry = agent0(app).scrollback.last_mut().unwrap();
    let RenderBlock::AgentMessage(message) = &mut entry.block else {
        panic!("not a message")
    };
    message.push_chunk(chunk);
}

fn outgoing(app: &mut AppView, endpoint: &mut Endpoint, room: usize) -> Vec<Value> {
    endpoint.outgoing(app, &DEVICE, &mut Open, room)
}

fn subscribe(app: &mut AppView, endpoint: &mut Endpoint) -> Vec<Value> {
    send(
        app,
        endpoint,
        json!({ "op": "subscribe", "session": SESSION }),
    )
    .0
}

/// W-REMOTE 3.4: `peek` is the last 40 items, each cut at 4 KiB with escapes removed, and pages back by cursor.
#[test]
fn peek_returns_the_last_forty_items_capped_and_pages_back() {
    let mut app = test_app_with_agent();
    let agent = agent0(&mut app);
    for n in 0..45 {
        agent
            .scrollback
            .push_block(RenderBlock::user_prompt(format!("prompt {n}")));
    }
    agent
        .scrollback
        .push_block(RenderBlock::agent_message(format!(
            "\u{1b}[31mred\u{1b}[0m {}",
            "é".repeat(5000)
        )));
    let mut endpoint = Endpoint::default();
    let (replies, effects) = send(
        &mut app,
        &mut endpoint,
        json!({ "op": "peek", "session": SESSION }),
    );
    assert!(effects.is_empty());
    let transcript = &replies[0];
    assert_eq!(transcript["op"], "transcript");
    let items = transcript["items"].as_array().unwrap();
    assert_eq!(items.len(), 40);
    assert_eq!(items[0]["text"], "prompt 6");
    assert_eq!(items[0]["role"], "user");
    let last = items[39]["text"].as_str().unwrap();
    assert_eq!(items[39]["role"], "assistant");
    assert!(
        last.len() <= 4096 && last.starts_with("red é"),
        "{}",
        last.len()
    );
    assert!(!last.contains('\u{1b}'));
    let (older, _) = send(
        &mut app,
        &mut endpoint,
        json!({ "op": "peek", "session": SESSION, "before": transcript["before"] }),
    );
    let older_items = older[0]["items"].as_array().unwrap();
    assert_eq!(older_items.len(), 6);
    assert_eq!(older_items[5]["text"], "prompt 5");
    assert!(older[0].get("before").is_none());
}

/// `subscribe` streams new and grown items, the activity, then `pending` for the front request exactly as the
/// answer checks it, and `resolved` once it is answered (here from the phone, below from the terminal).
#[test]
fn subscribe_streams_updates_pending_and_resolved() {
    let mut app = test_app_with_agent();
    agent0(&mut app)
        .scrollback
        .push_block(RenderBlock::agent_message_streaming());
    let mut endpoint = Endpoint::default();
    assert!(subscribe(&mut app, &mut endpoint).is_empty());
    assert!(outgoing(&mut app, &mut endpoint, 64).is_empty());
    stream_chunk(&mut app, "Hello");
    stream_chunk(&mut app, " world");
    let sent = outgoing(&mut app, &mut endpoint, 64);
    assert_eq!(
        sent,
        vec![json!({ "op": "update", "session": SESSION, "kind": "text", "text": "Hello world" })]
    );
    stream_chunk(&mut app, "!");
    assert_eq!(outgoing(&mut app, &mut endpoint, 64)[0]["text"], "!");

    let mut response = queue_permission(&mut app, "call-1", ONCE, 10, None);
    let sent = outgoing(&mut app, &mut endpoint, 64);
    assert_eq!(
        sent[0],
        json!({ "op": "update", "session": SESSION, "kind": "activity", "text": "NeedsInput" })
    );
    assert_eq!(sent[1], shown(&app));
    assert!(
        outgoing(&mut app, &mut endpoint, 64).is_empty(),
        "sent once"
    );
    // A second subscription gets the open card as its reply.
    let mut other = Endpoint::default();
    assert_eq!(subscribe(&mut app, &mut other), vec![shown(&app)]);

    let (replies, _) = send(&mut app, &mut endpoint, answer(&sent[1], "allow-once"));
    assert!(replies.is_empty());
    assert_eq!(selected(&mut response).as_deref(), Some("allow-once"));
    let sent = outgoing(&mut app, &mut endpoint, 64);
    assert!(
        sent.contains(&json!({ "op": "resolved", "session": SESSION, "tool_call_id": "call-1" }))
    );

    // Answered in the terminal: the phone's copy clears the same way.
    let _response = queue_permission(&mut app, "call-2", ONCE, 10, None);
    assert_eq!(
        outgoing(&mut app, &mut other, 64).last(),
        Some(&shown(&app))
    );
    let agent = agent0(&mut app);
    assert!(crate::app::answer_front_permission(
        agent,
        acp::PermissionOptionId::new(Arc::from("reject-once"))
    ));
    assert!(
        outgoing(&mut app, &mut other, 64)
            .contains(&json!({ "op": "resolved", "session": SESSION, "tool_call_id": "call-2" }))
    );
}

/// A phone that falls behind loses the oldest messages, never more than the bound, and is told to peek again; its
/// open card is offered again after the `resync`.
#[test]
fn a_full_queue_drops_the_oldest_and_resyncs() {
    let mut app = test_app_with_agent();
    agent0(&mut app)
        .scrollback
        .push_block(RenderBlock::agent_message_streaming());
    let mut endpoint = Endpoint::default();
    subscribe(&mut app, &mut endpoint);
    let _response = queue_permission(&mut app, "call-1", ONCE, 10, None);
    for n in 0..=crate::phone::mirror::QUEUE {
        stream_chunk(&mut app, &format!("{n} "));
        assert!(outgoing(&mut app, &mut endpoint, 0).is_empty());
    }
    let sent = outgoing(&mut app, &mut endpoint, usize::MAX);
    assert_eq!(
        sent,
        vec![json!({ "op": "resync", "session": SESSION })],
        "nothing stale after the resync"
    );
    stream_chunk(&mut app, "more");
    let sent = outgoing(&mut app, &mut endpoint, usize::MAX);
    assert!(sent.contains(&shown(&app)), "{sent:?}");
    assert!(sent.len() <= crate::phone::mirror::QUEUE);
}

/// The gate is asked before anything is sent: a phone that is no longer allowed gets nothing and its subscriptions
/// end, so it gets nothing either once allowed again until it subscribes anew.
#[test]
fn a_closed_gate_sends_nothing_and_ends_the_subscriptions() {
    struct Shut;
    impl Gate for Shut {
        fn allows(&mut self, _: &DeviceId) -> bool {
            false
        }
    }
    let mut app = test_app_with_agent();
    let mut endpoint = Endpoint::default();
    subscribe(&mut app, &mut endpoint);
    let _response = queue_permission(&mut app, "call-1", ONCE, 10, None);
    assert!(
        endpoint
            .outgoing(&mut app, &DEVICE, &mut Shut, 64)
            .is_empty()
    );
    assert!(outgoing(&mut app, &mut endpoint, 64).is_empty());
    // The same holds after a lost tunnel.
    subscribe(&mut app, &mut endpoint);
    endpoint.lost(&mut app, &DEVICE);
    agent0(&mut app)
        .scrollback
        .push_block(RenderBlock::user_prompt("next"));
    assert!(outgoing(&mut app, &mut endpoint, 64).is_empty());
}

fn roster_row(session: &str, cwd: &str) -> crate::app::roster::RosterEntry {
    crate::app::roster::RosterEntry {
        session_id: session.into(),
        title: None,
        cwd: cwd.into(),
        is_worktree: false,
        model_id: None,
        yolo: false,
        activity: crate::app::roster::RosterActivity::Idle,
        last_turn_summary: None,
        resident: false,
        last_change_unix_ms: 0,
        origin: Default::default(),
    }
}

/// Only this pager's own sessions are followed: a row of another process is never subscribed, and a session the
/// roster does not list is not read at all.
#[test]
fn other_processes_rows_are_not_mirrored() {
    let mut app = test_app_with_agent();
    app.leader_roster.push(roster_row("elsewhere", "/w/repo"));
    let mut endpoint = Endpoint::default();
    for (message, code) in [
        (
            json!({ "op": "subscribe", "session": "elsewhere" }),
            "invalid",
        ),
        (json!({ "op": "peek", "session": "nowhere" }), "invalid"),
        (
            json!({ "op": "peek", "session": "../elsewhere" }),
            "invalid",
        ),
        (
            json!({ "op": "peek", "session": SESSION, "before": 3 }),
            "invalid",
        ),
    ] {
        let (replies, effects) = send(&mut app, &mut endpoint, message.clone());
        assert_eq!(
            replies,
            vec![json!({ "op": "err", "code": code })],
            "{message}"
        );
        assert!(effects.is_empty(), "{message}");
    }
}

/// `peek` of a row another process lists reads that session's last 40 items from disk off the UI thread,
/// with the roster's directory, at most two at a time per phone; the reply goes only to the phone that asked and
/// only while its tunnel lasts.
#[tokio::test]
#[allow(clippy::disallowed_methods, reason = "test-owned replay fixture")]
async fn peek_of_another_processes_row_reads_its_tail_off_the_ui_thread() {
    // The executor reads under this process's home: a directory of its own there, removed at the end.
    let place = tempfile::tempdir().unwrap();
    let repo = place.path().join("repo").display().to_string();
    let cwd_dir = fuigo_config::sessions_cwd_dir_in(&fuigo_config::fuigo_home(), &repo);
    let dir = cwd_dir.join("elsewhere");
    std::fs::create_dir_all(&dir).unwrap();
    let mut lines: Vec<String> = (0..42)
        .map(|i| {
            json!({ "timestamp": 1, "method": "session/update", "params": { "sessionId": "elsewhere", "update": {
                "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": format!("item {i}") }
            }}})
            .to_string()
        })
        .collect();
    lines.push(
        json!({ "timestamp": 1, "method": "session/update", "params": { "sessionId": "elsewhere", "update": {
            "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Run tests"
        }}})
        .to_string(),
    );
    std::fs::write(dir.join("updates.jsonl"), lines.join("\n")).unwrap();

    let mut app = test_app_with_agent();
    app.leader_roster.push(roster_row("elsewhere", &repo));
    let mut endpoint = Endpoint::default();
    let peek = json!({ "op": "peek", "session": "elsewhere" });
    let mut started = Vec::new();
    for _ in 0..2 {
        let (replies, effects) = send(&mut app, &mut endpoint, peek.clone());
        assert!(replies.is_empty(), "nothing is read on the UI thread");
        let [
            Effect::PhonePeek {
                device,
                session,
                cwd,
                ..
            },
        ] = effects.as_slice()
        else {
            panic!("one disk read: {effects:?}")
        };
        assert_eq!(
            (device, session.as_str(), cwd.as_str()),
            (&DEVICE, "elsewhere", repo.as_str())
        );
        started.extend(effects);
    }
    assert_eq!(
        send(&mut app, &mut endpoint, peek.clone()).0,
        vec![json!({ "op": "err", "code": "too_large" })],
        "a third read waits for the first two"
    );
    // The effect runs in the executor, as the event loop runs it, and comes back as its task result.
    let mut started = started.into_iter();
    let first = run_effect(started.next().unwrap()).await;
    assert!(matches!(first, TaskResult::PhonePeek { .. }));
    let _ = dispatch_task_result(first, &mut app);
    let mut other = Endpoint::default();
    assert!(
        other.outgoing(&mut app, &[9; 16], &mut Open, 64).is_empty(),
        "only the phone that asked"
    );
    let sent = outgoing(&mut app, &mut endpoint, 64);
    assert_eq!(sent.len(), 1);
    let items = sent[0]["items"].as_array().unwrap();
    assert_eq!(sent[0]["op"], "transcript");
    assert_eq!(sent[0]["session"], "elsewhere");
    assert_eq!(items.len(), 40);
    assert_eq!(items[0], json!({ "role": "text", "text": "item 3" }));
    assert_eq!(items[39], json!({ "role": "tool", "text": "Run tests" }));
    assert!(sent[0].get("before").is_none());
    assert_eq!(
        send(
            &mut app,
            &mut endpoint,
            json!({ "op": "peek", "session": "elsewhere", "before": "3" })
        )
        .0,
        vec![json!({ "op": "transcript", "session": "elsewhere", "items": [] })],
        "no older page"
    );
    // A lost tunnel drops the read still running; the reconnected phone is not sent its result.
    endpoint.lost(&mut app, &DEVICE);
    let second = run_effect(started.next().unwrap()).await;
    let _ = dispatch_task_result(second, &mut app);
    assert!(outgoing(&mut app, &mut endpoint, 64).is_empty());
    std::fs::remove_dir_all(&cwd_dir).unwrap();
}

/// One effect through the production executor; its task result.
async fn run_effect(effect: Effect) -> TaskResult {
    let (acp_tx, _acp_rx) = tokio::sync::mpsc::unbounded_channel();
    let (progress_tx, _) = tokio::sync::mpsc::unbounded_channel();
    let mut tasks = tokio::task::JoinSet::new();
    crate::app::effects::execute(
        effect,
        &mut tasks,
        &acp_tx,
        std::path::Path::new("."),
        &crate::app::effects::SessionFlags::default(),
        &progress_tx,
    );
    tasks.join_next().await.unwrap().unwrap()
}

/// A plan review is shown as a `terminal` card and an answer to it is refused; the plan stays open.
#[test]
fn a_plan_review_is_shown_for_the_terminal_and_an_answer_is_refused() {
    let mut app = test_app_with_agent();
    let (tx, _rx) = tokio::sync::oneshot::channel();
    agent0(&mut app).plan_approval_view = Some(
        crate::views::plan_approval_view::PlanApprovalViewState::new(
            crate::views::plan_approval_view::ExitPlanModeExtRequest {
                session_id: SESSION.into(),
                tool_call_id: "plan-1".into(),
                plan_content: Some("# Plan".into()),
            },
            Default::default(),
            tx,
        ),
    );
    let mut endpoint = Endpoint::default();
    let shown = subscribe(&mut app, &mut endpoint);
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0]["kind"], "terminal");
    assert_eq!(shown[0]["title"], "Review the plan in the terminal");
    assert_eq!(shown[0]["options"], json!([]));
    for choice in ["approve", "allow-once"] {
        assert_eq!(
            send(&mut app, &mut endpoint, answer(&shown[0], choice)).0,
            vec![json!({ "op": "err", "code": "denied" })]
        );
    }
    assert!(agent0(&mut app).plan_approval_view.is_some());
}

/// REVIEW-4 item 1: a phone `cancel` or `stop` while a plan review is open (or parked behind another dialog) in a
/// running turn is refused: the review, the notes typed into it and its answer channel stay as they are, and nothing
/// is sent to the shell.
#[test]
fn a_phone_cancel_or_stop_leaves_an_open_plan_review_alone() {
    use crate::views::plan_approval_view::{
        ExitPlanModeExtRequest, PlanApprovalViewState, PlanComment,
    };
    for op in ["cancel", "stop"] {
        let mut app = test_app_with_agent();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let agent = agent0(&mut app);
        agent.session.state = AgentState::TurnRunning;
        let mut review = PlanApprovalViewState::new(
            ExitPlanModeExtRequest {
                session_id: SESSION.into(),
                tool_call_id: "plan-1".into(),
                plan_content: Some("# Plan\nstep one".into()),
            },
            Default::default(),
            tx,
        );
        review.comments.push(PlanComment {
            id: 0,
            line_range: 1..2,
            text: "split this step".into(),
        });
        agent.plan_approval_view = Some(review);
        agent.prompt.set_text("my overall note");

        let (replies, effects) = send(
            &mut app,
            &mut Endpoint::default(),
            json!({ "op": op, "session": SESSION }),
        );
        assert_eq!(
            replies,
            vec![json!({ "op": "err", "code": "denied" })],
            "{op}"
        );
        assert!(effects.is_empty(), "{op}: {effects:?}");
        let agent = agent0(&mut app);
        let review = agent
            .plan_approval_view
            .as_ref()
            .expect("the review stays open");
        assert_eq!(review.comments.len(), 1, "{op}");
        assert_eq!(review.comments[0].text, "split this step");
        assert!(
            review.response_tx.is_some(),
            "{op}: the review was answered"
        );
        assert_eq!(agent.prompt.text(), "my overall note", "{op}");
        assert!(agent.session.state.is_turn_running(), "{op}");
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            "{op}: the shell was answered"
        );
    }

    // A review parked behind another dialog is the terminal's too.
    let mut app = test_app_with_agent();
    let (response_tx, mut rx) = tokio::sync::oneshot::channel();
    let raw = serde_json::value::to_raw_value(&json!({
        "sessionId": SESSION,
        "toolCallId": "plan-2",
        "planContent": "# Plan",
    }))
    .unwrap();
    let agent = agent0(&mut app);
    agent.session.state = AgentState::TurnRunning;
    agent.parked_plan_request = Some(crate::app::agent_view::ParkedPlanRequest {
        tool_call_id: "plan-2".into(),
        ext: fuigo_acp_lib::AcpArgs {
            request: acp::ExtRequest::new("fuigo/exit_plan_mode", raw.into()),
            response_tx,
        },
    });
    let (replies, effects) = send(
        &mut app,
        &mut Endpoint::default(),
        json!({ "op": "cancel", "session": SESSION }),
    );
    assert_eq!(replies, vec![json!({ "op": "err", "code": "denied" })]);
    assert!(effects.is_empty(), "{effects:?}");
    assert!(agent0(&mut app).parked_plan_request.is_some());
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
}

type PlanAnswer = tokio::sync::oneshot::Receiver<Result<acp::ExtResponse, acp::Error>>;

/// Agent 0 with a plan review open, or parked behind another dialog, a note typed into it and text in the composer.
fn open_plan_review(app: &mut AppView, parked: bool) -> PlanAnswer {
    use crate::views::plan_approval_view::{
        ExitPlanModeExtRequest, PlanApprovalViewState, PlanComment,
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let agent = agent0(app);
    if parked {
        let raw = serde_json::value::to_raw_value(&json!({
            "sessionId": SESSION,
            "toolCallId": "plan-2",
            "planContent": "# Plan",
        }))
        .unwrap();
        agent.parked_plan_request = Some(crate::app::agent_view::ParkedPlanRequest {
            tool_call_id: "plan-2".into(),
            ext: fuigo_acp_lib::AcpArgs {
                request: acp::ExtRequest::new("fuigo/exit_plan_mode", raw.into()),
                response_tx: tx,
            },
        });
    } else {
        let mut review = PlanApprovalViewState::new(
            ExitPlanModeExtRequest {
                session_id: SESSION.into(),
                tool_call_id: "plan-1".into(),
                plan_content: Some("# Plan\nstep one".into()),
            },
            Default::default(),
            tx,
        );
        review.comments.push(PlanComment {
            id: 0,
            line_range: 1..2,
            text: "split this step".into(),
        });
        agent.plan_approval_view = Some(review);
    }
    agent.prompt.set_text("my overall note");
    rx
}

/// The review, its note, the composer and its answer channel are as `open_plan_review` left them.
fn assert_review_untouched(app: &mut AppView, parked: bool, rx: &mut PlanAnswer, case: &str) {
    let agent = agent0(app);
    if parked {
        assert!(
            agent.parked_plan_request.is_some(),
            "{case}: parked review dropped"
        );
    } else {
        let review = agent
            .plan_approval_view
            .as_ref()
            .unwrap_or_else(|| panic!("{case}: the review was closed"));
        assert_eq!(review.comments.len(), 1, "{case}");
        assert_eq!(review.comments[0].text, "split this step", "{case}");
        assert!(
            review.response_tx.is_some(),
            "{case}: the review was answered"
        );
    }
    assert_eq!(agent.prompt.text(), "my overall note", "{case}");
    assert!(
        matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ),
        "{case}: the shell was answered"
    );
}

/// REVIEW-5: a phone `prompt` on an idle session with a plan review open (or parked) is refused: no queued row, no
/// turn (whose end would close the review, drop its notes and the composer and start a revise), the review kept. The
/// refusal is not remembered: the same id is taken once the review is closed.
#[test]
fn a_phone_prompt_on_an_idle_session_leaves_an_open_plan_review_alone() {
    for parked in [false, true] {
        let mut app = test_app_with_agent();
        let mut endpoint = Endpoint::default();
        let mut rx = open_plan_review(&mut app, parked);
        assert!(agent0(&mut app).session.state.is_idle());
        let (replies, effects) = send(&mut app, &mut endpoint, prompt("revise it", "p1"));
        assert_eq!(
            replies,
            vec![json!({ "op": "err", "code": "denied", "client_msg_id": "p1" })],
            "parked {parked}"
        );
        assert!(effects.is_empty(), "parked {parked}: {effects:?}");
        assert_eq!(agent0(&mut app).session.queue_len(), 0, "parked {parked}");
        assert!(agent0(&mut app).session.state.is_idle(), "parked {parked}");
        assert_review_untouched(&mut app, parked, &mut rx, &format!("parked {parked}"));

        let agent = agent0(&mut app);
        agent.plan_approval_view = None;
        agent.parked_plan_request = None;
        let (replies, _) = send(&mut app, &mut endpoint, prompt("revise it", "p1"));
        assert_eq!(replies, vec![json!({ "op": "ack", "client_msg_id": "p1" })]);
    }
}

/// REVIEW-5: one boundary. While a plan review is open or parked, every op that changes the session is refused and
/// changes nothing, idle or running; the four reads still answer.
#[test]
fn a_plan_review_leaves_the_phone_read_only() {
    for parked in [false, true] {
        for running in [false, true] {
            for op in ["prompt", "cancel", "stop", "answer", "new"] {
                let case = format!("{op} parked {parked} running {running}");
                let mut app = test_app_with_agent();
                let mut endpoint = Endpoint::default();
                let mut permission = queue_permission(&mut app, "tc-1", ONCE, 10, None);
                let message = match op {
                    "prompt" => prompt("go on", "p1"),
                    "answer" => answer(&shown(&app), "allow-once"),
                    "new" => json!({ "op": "new", "source_session": SESSION }),
                    _ => json!({ "op": op, "session": SESSION }),
                };
                let mut rx = open_plan_review(&mut app, parked);
                if running {
                    agent0(&mut app).session.state = AgentState::TurnRunning;
                }
                let agents = app.agents.len();
                let (replies, effects) = send(&mut app, &mut endpoint, message);
                let denied = if op == "prompt" {
                    json!({ "op": "err", "code": "denied", "client_msg_id": "p1" })
                } else {
                    json!({ "op": "err", "code": "denied" })
                };
                assert_eq!(replies, vec![denied], "{case}");
                assert!(effects.is_empty(), "{case}: {effects:?}");
                assert_eq!(app.agents.len(), agents, "{case}: a session was made");
                let agent = agent0(&mut app);
                assert_eq!(agent.session.queue_len(), 0, "{case}");
                assert_eq!(agent.session.state.is_turn_running(), running, "{case}");
                assert_eq!(agent.permission_queue.len(), 1, "{case}");
                assert_eq!(selected(&mut permission), None, "{case}");
                assert_review_untouched(&mut app, parked, &mut rx, &case);
            }
            let mut app = test_app_with_agent();
            let mut endpoint = Endpoint::default();
            let _rx = open_plan_review(&mut app, parked);
            for message in [
                json!({ "op": "list" }),
                json!({ "op": "peek", "session": SESSION }),
                json!({ "op": "subscribe", "session": SESSION }),
                json!({ "op": "unsubscribe", "session": SESSION }),
            ] {
                let (replies, _) = send(&mut app, &mut endpoint, message.clone());
                assert!(
                    replies.iter().all(|reply| reply["op"] != "err"),
                    "{message}: {replies:?}"
                );
            }
        }
    }
}

/// REVIEW-5, terminal side: a dashboard reply to an idle session with a plan review open waits in the queue (the drain
/// holds it) and the review, its note, the composer and its answer channel are kept. An abandon starts no shell turn,
/// so it drains the row, once; an approve leaves it for the end of the turn the shell starts, which drains it once.
#[test]
fn a_dashboard_reply_waits_behind_an_open_plan_review() {
    use crate::app::app_view::InputOutcome;
    use crate::views::dashboard::DashboardRowId;
    let sends = |effects: &[Effect]| {
        effects
            .iter()
            .filter(|effect| {
                matches!(effect, Effect::SendPrompt { text, .. } if text.text == "after the plan")
            })
            .count()
    };
    for approve in [false, true] {
        let case = if approve { "approve" } else { "abandon" };
        let mut app = test_app_with_agent();
        app.active_view = ActiveView::Agent(AgentId(0));
        let mut rx = open_plan_review(&mut app, false);
        if approve {
            // A review the shell restored: its approve starts the shell's `plan-resume-*` turn.
            agent0(&mut app)
                .plan_approval_view
                .as_mut()
                .unwrap()
                .tool_call_id = fuigo_shell::session::plan_resume_tool_call_id(SESSION);
        }
        let effects = dispatch_dashboard_peek_reply(
            &mut app,
            DashboardRowId::TopLevel(AgentId(0)),
            "after the plan".into(),
            false,
        );
        assert!(effects.is_empty(), "{case}: {effects:?}");
        assert_eq!(agent0(&mut app).session.queue_len(), 1, "{case}");
        assert!(agent0(&mut app).session.state.is_idle(), "{case}");
        assert_review_untouched(&mut app, false, &mut rx, case);

        let agent = agent0(&mut app);
        let outcome = if approve {
            agent.approve_plan()
        } else {
            agent.abandon_plan()
        };
        let actions = match outcome {
            InputOutcome::Action(action) => vec![action],
            InputOutcome::ActionPair(first, second) => vec![first, second],
            _ => Vec::new(),
        };
        let drains = actions
            .iter()
            .filter(|action| matches!(action, Action::DrainQueue))
            .count();
        if approve {
            assert_eq!(drains, 0, "approve: the row went ahead of the shell's turn");
            assert_eq!(agent0(&mut app).session.queue_len(), 1, "{case}");
            // The pane stays idle during the shell's plan turn; no drain sends the row ahead of it.
            let effects =
                crate::app::dispatch::queue::maybe_drain_queue(agent0(&mut app), &mut Vec::new())
                    .effects;
            assert_eq!(
                sends(&effects),
                0,
                "{case}: sent during the plan turn: {effects:?}"
            );
            // That turn's end drains it, once.
            let notif = fuigo_shell::extensions::notification::SessionNotification {
                session_id: acp::SessionId::new(SESSION),
                update: fuigo_shell::extensions::notification::SessionUpdate::TurnCompleted {
                    prompt_id: "plan-resume-1".into(),
                    stop_reason: "end_turn".into(),
                    agent_result: None,
                    error_kind: None,
                    usage: None,
                    elapsed_ms: None,
                    verdicts: None,
                },
                meta: Some(json!({ "isReplay": false })),
            };
            let (tx, _rx) = tokio::sync::oneshot::channel();
            crate::app::acp_handler::handle(
                fuigo_acp_lib::AcpClientMessage::ExtNotification(fuigo_acp_lib::AcpArgs {
                    request: acp::ExtNotification::new(
                        "fuigo/session/update",
                        std::sync::Arc::from(serde_json::value::to_raw_value(&notif).unwrap()),
                    ),
                    response_tx: tx,
                }),
                &mut app,
            );
            let effects: Vec<Effect> = app.pending_effects.drain(..).collect();
            assert_eq!(sends(&effects), 1, "{case}: {effects:?}");
        } else {
            assert_eq!(drains, 1, "abandon: no drain");
            let effects = dispatch(Action::DrainQueue, &mut app);
            assert_eq!(sends(&effects), 1, "{case}: {effects:?}");
        }
        assert_eq!(agent0(&mut app).session.queue_len(), 0, "{case}");
        let again = dispatch(Action::DrainQueue, &mut app);
        assert_eq!(sends(&again), 0, "{case}: sent twice");
    }
}

/// A single question offers its choices with kind `option` (wire: "For a single question use kind option").
#[test]
fn a_single_question_offers_kind_option_and_takes_an_answer() {
    use crate::views::prompt_widget::StashedPrompt;
    use crate::views::question_view::QuestionViewState;
    use fuigo_tools::implementations::fuigo_build::ask_user_question::{
        AskUserQuestionMode, Question, QuestionOption,
    };
    let mut app = test_app_with_agent();
    let opt = |label: &str| QuestionOption {
        label: label.to_string(),
        description: String::new(),
        preview: None,
        id: None,
    };
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    agent0(&mut app).question_view = Some(QuestionViewState::with_response_tx(
        "tc-1".to_string(),
        vec![Question {
            question: "Which DB?".to_string(),
            options: vec![opt("Redis"), opt("Postgres")],
            multi_select: Some(false),
            id: None,
        }],
        StashedPrompt::default(),
        Some(tx),
        AskUserQuestionMode::Default,
    ));
    let mut endpoint = Endpoint::default();
    let shown = subscribe(&mut app, &mut endpoint);
    assert_eq!(shown[0]["kind"], "question");
    assert_eq!(
        shown[0]["options"],
        json!([
            { "id": "0", "kind": "option", "label": "Redis" },
            { "id": "1", "kind": "option", "label": "Postgres" },
        ])
    );
    assert!(
        send(&mut app, &mut endpoint, answer(&shown[0], "1"))
            .0
            .is_empty()
    );
    assert!(rx.try_recv().is_ok());
}

/// The hidden home session nobody used is not listed to the phone; once a phone acts on it (prompt, answer
/// or `new` from it) it is no longer an unused husk, on Welcome and on the dashboard opened from Welcome, so Ctrl+N,
/// resume, load and a worktree session leave it alone. On Welcome it comes on screen.
#[serial_test::serial(FUIGO_AGENT_DASHBOARD)]
#[test]
fn a_session_the_phone_acted_on_is_never_dropped_as_an_unused_husk() {
    use crate::app::dispatch::session::lifecycle::{
        handle_session_created, maybe_create_home_session,
    };
    let leaves: [fn() -> Action; 3] = [
        || Action::NewSession,
        || Action::LoadSession("resume-me".into(), None, false),
        || Action::NewWorktreeSession {
            load_session_id: None,
            label: None,
            git_ref: None,
        },
    ];
    for verb in ["prompt", "answer", "new"] {
        for dashboard in [false, true] {
            for (n, leave) in leaves.iter().enumerate() {
                let case = format!("{verb} dashboard={dashboard} leave={n}");
                let mut app = test_app();
                // Inside the repository, so a worktree session can start.
                app.cwd = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
                app.cwd_has_git_ancestor = true;
                maybe_create_home_session(&mut app);
                let home = app.home_session_agent.expect("home session");
                let _ = handle_session_created(
                    &mut app,
                    home,
                    acp::SessionId::new("home-sid"),
                    None,
                    None,
                );
                let mut endpoint = Endpoint::default();
                let listed = |app: &mut AppView, endpoint: &mut Endpoint| {
                    let (rows, _) = send(app, endpoint, json!({ "op": "list" }));
                    rows[0]["rows"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|row| row["session"] == "home-sid")
                };
                assert!(
                    !listed(&mut app, &mut endpoint),
                    "{case}: unused, not listed"
                );
                if dashboard {
                    let _ = crate::app::dispatch::dashboard::dispatch_open_dashboard(&mut app);
                    assert!(matches!(app.active_view, ActiveView::AgentDashboard));
                }
                let replies = match verb {
                    "prompt" => {
                        send(
                            &mut app,
                            &mut endpoint,
                            json!({ "op": "prompt", "session": "home-sid", "text": "hello", "client_msg_id": "m1" }),
                        )
                        .0
                    }
                    "new" => {
                        send(
                            &mut app,
                            &mut endpoint,
                            json!({ "op": "new", "source_session": "home-sid" }),
                        )
                        .0
                    }
                    _ => {
                        let _response = queue_permission(&mut app, "call-1", ONCE, 10, None);
                        let front = app.agents[&home].permission_queue.front().unwrap();
                        let pending = permission_card("home-sid", front).pending();
                        let mut message = answer(&pending, "allow-once");
                        message["session"] = json!("home-sid");
                        send(&mut app, &mut endpoint, message).0
                    }
                };
                assert!(
                    !replies.iter().any(|reply| reply["op"] == "err"),
                    "{case}: {replies:?}"
                );
                assert_eq!(app.home_session_agent, None, "{case}");
                assert_eq!(app.optimistic_home_husk, None, "{case}");
                if !dashboard {
                    assert!(
                        matches!(app.active_view, ActiveView::Agent(id) if id == home),
                        "{case}: revealed, got {:?}",
                        app.active_view
                    );
                }
                assert!(listed(&mut app, &mut endpoint), "{case}: listed once used");
                let effects = dispatch(leave(), &mut app);
                assert!(app.agents.contains_key(&home), "{case}");
                assert!(
                    !effects.iter().any(|e| matches!(
                        e,
                        Effect::DeleteSession { session_id, .. } if session_id == "home-sid"
                    )),
                    "{case}: {effects:?}"
                );
            }
        }
    }
}

/// A turn of the test session with one running subagent.
fn running_with_a_subagent(app: &mut AppView) {
    let agent = agent0(app);
    agent.session.state = AgentState::TurnRunning;
    agent
        .subagent_sessions
        .insert("child-1".into(), make_test_subagent("child-1", "sa-1"));
}

fn cancel(app: &mut AppView) -> Vec<Effect> {
    let (replies, effects) = send(
        app,
        &mut Endpoint::default(),
        json!({ "op": "cancel", "session": SESSION }),
    );
    assert!(replies.is_empty(), "{replies:?}");
    effects
}

fn cancels_session(effects: &[Effect], stop_subagents: bool) -> bool {
    matches!(
        effects,
        [Effect::CancelTurn { session_id, cancel_subagents, .. }]
            if session_id.0.as_ref() == SESSION && *cancel_subagents == stop_subagents
    )
}

/// The phone's `cancel` never opens the stop-subagents picker: without a saved preference the subagents
/// stop too, with one the preference decides; the terminal's own Esc still asks.
#[test]
fn a_phone_cancel_stops_the_turn_without_the_picker() {
    let mut app = test_app_with_agent();
    running_with_a_subagent(&mut app);
    let effects = cancel(&mut app);
    assert!(cancels_session(&effects, true), "{effects:?}");
    assert!(agent0(&mut app).cancel_turn_view.is_none());
    assert!(agent0(&mut app).session.state.is_cancelling());

    for (saved, stop) in [("always_continue", false), ("always_stop", true)] {
        let mut app = test_app_with_agent();
        app.current_ui.cancel_subagents_on_turn_cancel = Some(saved.into());
        running_with_a_subagent(&mut app);
        let effects = cancel(&mut app);
        assert!(cancels_session(&effects, stop), "{saved}: {effects:?}");
    }

    // The terminal is unchanged: its Esc on the same state opens the picker.
    let mut app = test_app_with_agent();
    running_with_a_subagent(&mut app);
    assert!(dispatch(Action::CancelTurn, &mut app).is_empty());
    assert!(agent0(&mut app).cancel_turn_view.is_some());
}

/// With a subagent's view open or a subagent focused in the terminal, the phone's `cancel` still ends the
/// turn of the session it named, not only that child's turn and not a kill of the child.
#[test]
fn a_phone_cancel_acts_on_the_named_session_whatever_view_is_open() {
    for with_view in [true, false] {
        let mut app = test_app_with_agent();
        running_with_a_subagent(&mut app);
        if with_view {
            let mut child = make_test_agent_session(&app, AgentId(1), "child-1");
            child.state = AgentState::TurnRunning;
            agent0(&mut app).subagent_views.insert(
                "child-1".into(),
                Box::new(AgentView::new(child, ScrollbackState::new())),
            );
        }
        agent0(&mut app).active_subagent = Some("child-1".into());
        let effects = cancel(&mut app);
        assert!(
            cancels_session(&effects, true),
            "view={with_view}: {effects:?}"
        );
        assert!(!agent0(&mut app).subagent_sessions["child-1"].pending_kill);
    }
}

/// `stop` through the endpoint ends the running turn of the named session.
#[test]
fn a_phone_stop_ends_the_running_turn() {
    let mut app = test_app_with_agent();
    agent0(&mut app).session.state = AgentState::TurnRunning;
    let (replies, effects) = send(
        &mut app,
        &mut Endpoint::default(),
        json!({ "op": "stop", "session": SESSION }),
    );
    assert!(replies.is_empty());
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::CancelTurn { session_id, .. } if session_id.0.as_ref() == SESSION)),
        "{effects:?}"
    );
    assert!(agent0(&mut app).session.state.is_cancelling());
}

/// `unsubscribe` ends the stream of that session: nothing more is sent for it.
#[test]
fn unsubscribe_ends_the_stream() {
    let mut app = test_app_with_agent();
    agent0(&mut app)
        .scrollback
        .push_block(RenderBlock::agent_message_streaming());
    let mut endpoint = Endpoint::default();
    subscribe(&mut app, &mut endpoint);
    stream_chunk(&mut app, "one");
    assert_eq!(outgoing(&mut app, &mut endpoint, 64).len(), 1);
    stream_chunk(&mut app, " two");
    let (replies, _) = send(
        &mut app,
        &mut endpoint,
        json!({ "op": "unsubscribe", "session": SESSION }),
    );
    assert!(replies.is_empty());
    stream_chunk(&mut app, " three");
    let _response = queue_permission(&mut app, "call-1", ONCE, 10, None);
    assert!(outgoing(&mut app, &mut endpoint, 64).is_empty());
}

/// Images of a phone prompt are queued with it; one that is not the image its type says refuses the whole prompt.
#[test]
fn a_phone_prompt_carries_its_images() {
    use base64::Engine as _;
    let png = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nrest");
    let jpeg = base64::engine::general_purpose::STANDARD.encode([0xFF, 0xD8, 0xFF, 0xE0, 1, 2]);
    let mut app = test_app_with_agent();
    let mut endpoint = Endpoint::default();
    send(&mut app, &mut endpoint, prompt("first", "m1"));
    let with_images = |id: &str, images: Value| json!({ "op": "prompt", "session": SESSION, "text": "see these", "client_msg_id": id, "images": images });
    let (replies, _) = send(
        &mut app,
        &mut endpoint,
        with_images(
            "m2",
            json!([{ "mime": "image/png", "data": png }, { "mime": "image/jpeg", "data": jpeg }]),
        ),
    );
    assert_eq!(replies, vec![json!({ "op": "ack", "client_msg_id": "m2" })]);
    let queued = app.agents[&AgentId(0)]
        .session
        .pending_prompts
        .back()
        .unwrap();
    let mimes: Vec<&str> = queued.images.iter().map(|i| i.mime_type.as_str()).collect();
    assert_eq!(mimes, ["image/png", "image/jpeg"]);
    assert_eq!(queued.images[0].byte_len, 12);

    let (replies, _) = send(
        &mut app,
        &mut endpoint,
        with_images("m3", json!([{ "mime": "image/png", "data": jpeg }])),
    );
    assert_eq!(
        replies,
        vec![json!({ "op": "err", "code": "invalid", "client_msg_id": "m3" })]
    );
    assert_eq!(app.agents[&AgentId(0)].session.queue_len(), 1);
}

/// A single question takes a free-text answer from the phone, as the terminal's own text field does.
#[test]
fn a_single_question_takes_a_free_text_answer() {
    use crate::views::prompt_widget::StashedPrompt;
    use crate::views::question_view::QuestionViewState;
    use fuigo_tools::implementations::fuigo_build::ask_user_question::{
        AskUserQuestionMode, Question, QuestionOption,
    };
    let mut app = test_app_with_agent();
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    agent0(&mut app).question_view = Some(QuestionViewState::with_response_tx(
        "tc-1".to_string(),
        vec![Question {
            question: "Which DB?".to_string(),
            options: vec![QuestionOption {
                label: "Redis".to_string(),
                description: String::new(),
                preview: None,
                id: None,
            }],
            multi_select: Some(false),
            id: None,
        }],
        StashedPrompt::default(),
        Some(tx),
        AskUserQuestionMode::Default,
    ));
    let mut endpoint = Endpoint::default();
    let shown = subscribe(&mut app, &mut endpoint);
    let mut message = answer(&shown[0], "unused");
    message["choice"] = json!({ "text": "   " });
    assert_eq!(
        send(&mut app, &mut endpoint, message.clone()).0,
        vec![json!({ "op": "err", "code": "invalid" })],
        "blank text is no answer"
    );
    message["choice"] = json!({ "text": "Use SQLite" });
    assert!(send(&mut app, &mut endpoint, message).0.is_empty());
    let response = format!("{:?}", rx.try_recv().expect("answered"));
    assert!(response.contains("Use SQLite"), "{response}");
}

/// REVIEW-3 item 11: a once-only answer, also the phone's, carries no command words, so nothing that reads the meta
/// later can take it for a standing grant; the two scoped rows keep theirs.
#[test]
fn a_once_only_answer_carries_no_command_words() {
    let mut app = test_app_with_agent();
    for (option, words) in [
        ("allow-once", false),
        ("reject-once", false),
        ("allow-always-command", true),
    ] {
        let mut response = queue_permission(&mut app, "call-1", ONCE, 10, None);
        {
            let front = agent0(&mut app).permission_queue.front_mut().unwrap();
            front.bash_highlights = Some(
                fuigo_workspace::permission::bash_command_splitting::BashCommandHighlights {
                    prefix: vec![],
                    highlighted_words: vec!["cargo".into(), "test".into()],
                    suffix: vec![],
                },
            );
            front.bash_selection_count = 2;
            front.bash_deny_selection_count = 2;
        }
        if option == "allow-always-command" {
            // The terminal's own scoped row: unchanged.
            let agent = agent0(&mut app);
            assert!(crate::app::answer_front_permission(
                agent,
                acp::PermissionOptionId::new(Arc::from(option))
            ));
        } else {
            let pending = shown(&app);
            assert!(
                send(&mut app, &mut Endpoint::default(), answer(&pending, option))
                    .0
                    .is_empty()
            );
        }
        let Ok(Ok(sent)) = response.try_recv() else {
            panic!("{option}: no answer")
        };
        assert_eq!(sent.meta.is_some(), words, "{option}: {:?}", sent.meta);
    }
}

/// Note 1: a transcript item cut at 4 KiB says so at its end; a live reply is streamed whole, in pieces of at most
/// 4 KiB that together are the text.
#[test]
fn cut_items_say_so_and_live_text_is_never_cut() {
    use crate::phone::mirror::{CUT, ITEM_CAP};
    let mut app = test_app_with_agent();
    agent0(&mut app)
        .scrollback
        .push_block(RenderBlock::agent_message_streaming());
    let mut endpoint = Endpoint::default();
    subscribe(&mut app, &mut endpoint);
    stream_chunk(&mut app, "start ");
    assert_eq!(outgoing(&mut app, &mut endpoint, 64)[0]["text"], "start ");
    let long = format!("{}{}end", "é".repeat(3000), "x".repeat(5000));
    stream_chunk(&mut app, &long);
    let sent = outgoing(&mut app, &mut endpoint, 64);
    assert!(sent.len() >= 3, "{}", sent.len());
    let mut whole = String::new();
    for update in &sent {
        assert_eq!(update["op"], "update");
        assert_eq!(update["kind"], "text");
        let text = update["text"].as_str().unwrap();
        assert!(text.len() <= ITEM_CAP);
        whole.push_str(text);
    }
    assert_eq!(whole, long, "streamed whole, in order");
    stream_chunk(&mut app, " more");
    assert_eq!(
        outgoing(&mut app, &mut endpoint, 64),
        vec![json!({ "op": "update", "session": SESSION, "kind": "text", "text": " more" })],
        "growth after a long text"
    );

    let (replies, _) = send(
        &mut app,
        &mut endpoint,
        json!({ "op": "peek", "session": SESSION }),
    );
    let items = replies[0]["items"].as_array().unwrap();
    let last = items.last().unwrap()["text"].as_str().unwrap();
    assert!(last.len() <= ITEM_CAP, "{}", last.len());
    assert!(last.starts_with("start é"));
    assert!(last.ends_with(CUT), "a cut item says so");
}

// ---- Slice 3 parts 3-4: /remote, the footer badge and the event-loop wiring ----

mod wiring {
    use super::*;
    use crate::phone::remote::{self, Account, TEST_WIRING, Wiring};
    use fuigo_shell::phone::devices::{CounterObservation, Device, DeviceStore, PairingCounters};
    use fuigo_shell::phone::frame::{Fragmenter, Reassembler};
    use fuigo_shell::phone::keys::{StaticKey, key_id};
    use fuigo_shell::phone::link::{Event, Handle, Outgoing, Status};
    use fuigo_shell::phone::noise::{Handshake, Transport};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use tokio::sync::{mpsc, watch};

    const SUB: uuid::Uuid = uuid::Uuid::from_u128(42);
    const ME: [u8; 8] = [5; 8];
    const PHONE: [u8; 8] = [6; 8];

    /// The saved Murage login, switched by the test.
    struct Login {
        signed_in: AtomicBool,
        live: AtomicBool,
        generation: std::sync::atomic::AtomicU64,
    }

    impl Account for Login {
        fn signed_in(&self) -> Option<uuid::Uuid> {
            self.signed_in.load(Ordering::SeqCst).then_some(SUB)
        }

        fn live(&self, sub: uuid::Uuid) -> bool {
            sub == SUB && self.live.load(Ordering::SeqCst)
        }

        fn login(&self) -> Option<(uuid::Uuid, u64)> {
            self.signed_in()
                .map(|sub| (sub, self.generation.load(Ordering::SeqCst)))
        }
    }

    /// The test's end of a link the pager made.
    struct LinkEnd {
        _status: watch::Sender<Status>,
        events: mpsc::Sender<Event>,
        sent: mpsc::Receiver<Outgoing>,
        /// What the link observed, set before every `Ready` as the real link does.
        observed: watch::Sender<Option<(uuid::Uuid, u64)>>,
        /// The phone sessions the relay removed.
        blocked: watch::Sender<Vec<[u8; 32]>>,
    }

    struct Fake {
        home: PathBuf,
        available: bool,
        auto_connect: bool,
        login: Arc<Login>,
        links: AtomicUsize,
        end: Mutex<Option<LinkEnd>>,
        /// The offer flag of the last link made.
        offer: Mutex<Option<Arc<AtomicBool>>>,
        /// The last offer shown, as the phone scans it.
        scanned: Mutex<Option<fuigo_shell::phone::offer::Offer>>,
        /// Every push payload, as the phone would decrypt it, and the push service's next answers (then 201).
        pushed: Arc<Mutex<Vec<Value>>>,
        push_answers: Arc<Mutex<std::collections::VecDeque<fuigo_shell::phone::push::Sent>>>,
        /// `remote.push` and `remote.push_preview` as the config says now; `None` for a read that fails.
        push_config: Mutex<Option<(fuigo_shell::phone::PushMode, bool)>>,
    }

    impl Wiring for Fake {
        fn unavailable(&self) -> Option<&'static str> {
            (!self.available).then_some("Remote control is not available in this build.")
        }

        fn auto_connect(&self) -> bool {
            self.auto_connect
        }

        fn home(&self) -> PathBuf {
            self.home.clone()
        }

        fn label(&self) -> String {
            "Desk".into()
        }

        fn account(&self, _: &Path) -> Arc<dyn Account> {
            self.login.clone()
        }

        fn link(&self, _: &Path, _: &str, offer: Arc<AtomicBool>) -> Handle {
            self.links.fetch_add(1, Ordering::SeqCst);
            *self.offer.lock().unwrap() = Some(offer);
            let (status, status_rx) = watch::channel(Status::Connecting);
            let (events, events_rx) = mpsc::channel(64);
            let (send, sent) = mpsc::channel(64);
            let (observed, observed_rx) = watch::channel(None);
            let (blocked, blocked_rx) = watch::channel(Vec::new());
            *self.end.lock().unwrap() = Some(LinkEnd {
                _status: status,
                events,
                sent,
                observed,
                blocked,
            });
            Handle::detached(status_rx, events_rx, send, observed_rx).with_blocked(blocked_rx)
        }

        fn push_config(&self) -> Option<(fuigo_shell::phone::PushMode, bool)> {
            *self.push_config.lock().unwrap()
        }

        fn push(&self) -> crate::phone::push::Settings {
            let (pushed, answers) = (self.pushed.clone(), self.push_answers.clone());
            crate::phone::push::Settings {
                mode: fuigo_shell::phone::PushMode::NeedsInputAndDone,
                preview: true,
                transport: Arc::new(move |_, payload| {
                    pushed
                        .lock()
                        .unwrap()
                        .push(serde_json::from_slice(&payload).unwrap());
                    let sent = answers
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or(fuigo_shell::phone::push::Sent::Delivered);
                    Box::pin(async move { sent })
                }),
            }
        }

        fn offer_link(&self, offer: &fuigo_shell::phone::offer::Offer) -> Option<String> {
            *self.scanned.lock().unwrap() = Some(offer.scanned());
            Some("https://pair.invalid/#pair=AAAA".into())
        }
    }

    impl Fake {
        fn links(&self) -> usize {
            self.links.load(Ordering::SeqCst)
        }

        /// The flag the last link reads: an offer is live, so it may run with no qualifying pairing.
        fn offer_live(&self) -> bool {
            self.offer
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|live| live.load(Ordering::SeqCst))
        }

        async fn event(&self, event: Event) {
            let events = {
                let end = self.end.lock().unwrap();
                let end = end.as_ref().unwrap();
                if matches!(event, Event::Ready(_)) {
                    end.observed.send_replace(Some((SUB, 1)));
                }
                end.events.clone()
            };
            events.send(event).await.unwrap();
        }

        fn sent(&self) -> Vec<Outgoing> {
            let mut end = self.end.lock().unwrap();
            let mut sent = Vec::new();
            while let Ok(frame) = end.as_mut().unwrap().sent.try_recv() {
                sent.push(frame);
            }
            sent
        }
    }

    /// Installs `fake` for this test's thread and removes it at the end.
    struct Installed(Arc<Fake>);

    impl Drop for Installed {
        fn drop(&mut self) {
            TEST_WIRING.with(|wiring| *wiring.borrow_mut() = None);
        }
    }

    impl std::ops::Deref for Installed {
        type Target = Fake;
        fn deref(&self) -> &Fake {
            &self.0
        }
    }

    fn install(home: &Path, available: bool, auto_connect: bool) -> Installed {
        let fake = Arc::new(Fake {
            home: home.to_owned(),
            available,
            auto_connect,
            login: Arc::new(Login {
                signed_in: AtomicBool::new(true),
                live: AtomicBool::new(true),
                generation: Default::default(),
            }),
            links: AtomicUsize::new(0),
            end: Mutex::new(None),
            offer: Mutex::new(None),
            scanned: Mutex::new(None),
            pushed: Arc::default(),
            push_answers: Arc::default(),
            push_config: Mutex::new(Some((
                fuigo_shell::phone::PushMode::NeedsInputAndDone,
                true,
            ))),
        });
        TEST_WIRING.with(|wiring| *wiring.borrow_mut() = Some(fake.clone()));
        Installed(fake)
    }

    fn phone_key() -> StaticKey {
        StaticKey::from_bytes([9; 32])
    }

    /// A home with this machine's key and one phone paired at counter 1.
    fn paired_home() -> (tempfile::TempDir, String) {
        let home = tempfile::tempdir().unwrap();
        let id = pair(home.path(), &phone_key(), "Phone");
        (home, id)
    }

    /// Pair the phone with `key` at counter 1 under this machine's key; its device id.
    fn pair(home: &Path, key: &StaticKey, name: &str) -> String {
        let host = StaticKey::load_or_create(home).unwrap();
        let mut counters = PairingCounters::default();
        assert_eq!(counters.observe(SUB, 1), CounterObservation::Increased);
        let public = key.public();
        let id = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            key_id(&public),
        );
        DeviceStore::new(home)
            .pair_confirmed(
                Device {
                    sub: SUB,
                    device_id: id.clone(),
                    name: name.to_owned(),
                    x25519_pub: public,
                    pairing_counter: 1,
                    paired_unix: 1,
                    // Seen just now: the link unpairs a phone not seen for `remote.device_ttl_days`.
                    last_seen_unix: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs(),
                    push: None,
                    confirmation: String::new(),
                },
                &counters,
                &host,
            )
            .unwrap();
        id
    }

    /// Every file under `root` with its length and contents' modification time.
    fn files(root: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
        let mut out = Vec::new();
        let mut dirs = vec![root.to_owned()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let meta = entry.metadata().unwrap();
                if meta.is_dir() {
                    dirs.push(entry.path());
                }
                out.push((entry.path(), meta.len(), meta.modified().unwrap()));
            }
        }
        out.sort();
        out
    }

    /// The event-loop arm polled once: it must be pending and keep no waker, so nothing can ever wake the loop for it.
    fn arm_sleeps_without_a_waker(app: &mut AppView) {
        struct Count;
        impl std::task::Wake for Count {
            fn wake(self: Arc<Self>) {}
        }
        let count = Arc::new(Count);
        let waker = std::task::Waker::from(count.clone());
        let mut context = std::task::Context::from_waker(&waker);
        {
            let mut next = std::pin::pin!(remote::next(&mut app.phone));
            assert!(next.as_mut().poll(&mut context).is_pending());
        }
        drop(waker);
        assert_eq!(Arc::strong_count(&count), 1, "the arm kept a waker");
    }

    /// Run the event loop's Remote arm until it has been quiet for a moment.
    async fn settle(app: &mut AppView) {
        while let Ok(wake) =
            tokio::time::timeout(Duration::from_millis(100), remote::next(&mut app.phone)).await
        {
            remote::on_wake(app, wake);
        }
    }

    fn remote(app: &mut AppView, args: &str) -> Vec<Effect> {
        dispatch(
            Action::Remote {
                args: args.to_owned(),
            },
            app,
        )
    }

    fn notes(app: &AppView) -> Vec<String> {
        let agent = &app.agents[&AgentId(0)];
        (0..agent.scrollback.len())
            .filter_map(|i| agent.scrollback.get(i))
            .filter_map(|entry| match &entry.block {
                crate::scrollback::block::RenderBlock::System(block) => Some(block.text.clone()),
                _ => None,
            })
            .collect()
    }

    /// Safety bar: with Remote off in any way, the start of the pager, `/remote`, its status and its device list create
    /// no link and no endpoint, write no file, and leave the event loop an arm that never wakes. The last step turns it
    /// on, so the same checks see a link when there is one.
    #[tokio::test]
    async fn remote_off_creates_no_link_or_endpoint_and_its_arm_never_wakes() {
        // The release wiring of a test build: no relay compiled in.
        let mut app = test_app_with_agent();
        crate::phone::remote::at_start(&mut app);
        remote(&mut app, "");
        assert!(!app.phone.running());
        assert_eq!(
            notes(&app).last().map(String::as_str),
            Some("Remote control is not available in this build.")
        );
        arm_sleeps_without_a_waker(&mut app);

        let (home, _) = paired_home();
        let before = files(home.path());
        // Not available (no relay or the feature off): nothing the user can type starts it.
        let fake = install(home.path(), false, true);
        let mut app = test_app_with_agent();
        crate::phone::remote::at_start(&mut app);
        for args in ["", "pair", "devices", "on", "rc"] {
            remote(&mut app, args);
        }
        assert_eq!(fake.links(), 0);
        assert!(!app.phone.running());
        arm_sleeps_without_a_waker(&mut app);
        drop(fake);
        // Available, a phone paired, but `auto_connect = false`: the start opens nothing.
        let fake = install(home.path(), true, false);
        let mut app = test_app_with_agent();
        crate::phone::remote::at_start(&mut app);
        remote(&mut app, "devices");
        assert_eq!(fake.links(), 0);
        assert!(!app.phone.running());
        arm_sleeps_without_a_waker(&mut app);
        assert!(!app.phone.badge());
        drop(fake);
        assert_eq!(files(home.path()), before, "a file changed");
        // Available with no paired phone: no link, and not even the machine key is made.
        let empty = tempfile::tempdir().unwrap();
        let fake = install(empty.path(), true, true);
        let mut app = test_app_with_agent();
        crate::phone::remote::at_start(&mut app);
        assert_eq!(fake.links(), 0);
        assert!(files(empty.path()).is_empty(), "a file was created");
        arm_sleeps_without_a_waker(&mut app);
        drop(fake);
        // `/remote off` holds even with a paired phone.
        let fake = install(home.path(), true, true);
        let mut app = test_app_with_agent();
        remote(&mut app, "off");
        crate::phone::remote::at_start(&mut app);
        assert_eq!(fake.links(), 0);
        // On, with a paired phone: the start makes exactly one link.
        remote(&mut app, "on");
        assert_eq!(fake.links(), 1);
        assert!(app.phone.running());
        remote(&mut app, "off");
        assert!(!app.phone.running());
        let mut app = test_app_with_agent();
        crate::phone::remote::at_start(&mut app);
        assert_eq!(fake.links(), 2);
    }

    /// `/remote` with no phone paired opens the link for the offer only: the QR comes on `Ready`, the screen takes the
    /// keys, Esc burns the offer and the link closes. Signed out, nothing starts.
    #[tokio::test]
    async fn remote_pairs_over_a_link_kept_only_for_the_offer() {
        let home = tempfile::tempdir().unwrap();
        let fake = install(home.path(), true, true);
        fake.login.signed_in.store(false, Ordering::SeqCst);
        let mut app = test_app_with_agent();
        remote(&mut app, "");
        assert_eq!(fake.links(), 0);
        assert!(
            notes(&app)
                .last()
                .unwrap()
                .contains("Run fuigo remote login")
        );
        fake.login.signed_in.store(true, Ordering::SeqCst);
        remote(&mut app, "");
        assert_eq!(fake.links(), 1);
        assert!(!app.phone.pairing_open());
        // Review of 359fb2747, list item 1: the link may run without a pairing only while the offer is wanted or live.
        assert!(fake.offer_live(), "the offer is wanted before Ready");
        fake.event(Event::Ready(ME)).await;
        settle(&mut app).await;
        assert!(app.phone.pairing_open());
        assert!(fake.offer_live(), "the offer is pending");
        let area = ratatui::layout::Rect::new(0, 0, 100, 60);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        crate::phone::remote::render(&app.phone, area, &mut buf);
        let text: String = buf.content().iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("https://pair.invalid/#pair=AAAA"));
        // Typing reaches the screen, not the prompt.
        let typed = crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('x'),
            crossterm::event::KeyModifiers::NONE,
        ));
        app.handle_input(&typed);
        assert_eq!(app.agents[&AgentId(0)].prompt.text(), "");
        assert!(app.esc_owned_before_agent());
        let esc = crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        ));
        app.handle_input(&esc);
        assert!(!app.phone.pairing_open());
        assert!(
            !fake.offer_live(),
            "the cancelled offer still lets the link run"
        );
        assert!(!app.phone.running(), "the offer-only link stayed open");
    }

    /// One phone through the event-loop wiring: KK, `version`, a verb and its encrypted reply; the footer badge while
    /// its tunnel is open; the gate on every message; `/remote revoke` ends the tunnel at once and the next KK is told
    /// to pair again.
    #[tokio::test]
    async fn a_phone_reaches_the_endpoint_through_the_event_loop_and_revoke_ends_it() {
        let (home, id) = paired_home();
        let fake = install(home.path(), true, true);
        let mut app = test_app_with_agent();
        crate::phone::remote::at_start(&mut app);
        assert_eq!(fake.links(), 1);
        fake.event(Event::Ready(ME)).await;
        settle(&mut app).await;
        let host_public = StaticKey::read(home.path()).unwrap().public();

        let mut phone = Phone::connect(&fake, &mut app, &host_public).await;
        assert!(app.phone.badge());
        assert!(badged(&render_footer(&mut app)));
        let rows = phone.ask(&fake, &mut app, br#"{"op":"list"}"#).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["op"], json!("rows"));
        assert!(remote(&mut app, "devices").is_empty());
        assert!(notes(&app).last().unwrap().contains("connected"));

        // Signed out or Remote off in another process: the next message is refused with `denied` and the tunnel ends.
        fake.login.live.store(false, Ordering::SeqCst);
        assert_eq!(
            phone.ask(&fake, &mut app, br#"{"op":"list"}"#).await,
            vec![json!({ "op": "err", "code": "denied" })]
        );
        assert!(
            phone
                .ask(&fake, &mut app, br#"{"op":"list"}"#)
                .await
                .is_empty()
        );
        assert!(!app.phone.badge());
        assert!(!badged(&render_footer(&mut app)));
        // ... and a new KK gets no answer at all.
        fake.event(Event::Peer {
            kind: 13,
            from: PHONE,
            payload: Phone::kk1(&phone_key(), &host_public).1,
        })
        .await;
        settle(&mut app).await;
        assert!(fake.sent().is_empty());
        fake.login.live.store(true, Ordering::SeqCst);

        // Revoke: the open tunnel ends now, the record goes in a blocking task.
        let mut phone = Phone::connect(&fake, &mut app, &host_public).await;
        assert!(app.phone.badge());
        let effects = remote(&mut app, &format!("revoke {id}"));
        assert!(!app.phone.badge());
        let [Effect::PhoneRevoke { home: at, rows }] = effects.as_slice() else {
            panic!("expected one revoke, got {effects:?}");
        };
        assert_eq!(at, home.path());
        assert_eq!(rows, &vec![(SUB, id.clone())]);
        assert!(
            phone
                .ask(&fake, &mut app, br#"{"op":"list"}"#)
                .await
                .is_empty()
        );
        DeviceStore::new(home.path()).revoke(SUB, &id).unwrap();
        fake.event(Event::Peer {
            kind: 13,
            from: PHONE,
            payload: Phone::kk1(&phone_key(), &host_public).1,
        })
        .await;
        settle(&mut app).await;
        let sent = fake.sent();
        assert_eq!(
            sent.iter().map(|f| (f.kind, f.to)).collect::<Vec<_>>(),
            vec![(16, PHONE)]
        );
    }

    fn render_footer(app: &mut AppView) -> String {
        let badge = app.phone.badge();
        let area = ratatui::layout::Rect::new(0, 0, 100, 30);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        let mut scratch = crate::scrollback::render::ScratchBuffer::new();
        app.agents.get_mut(&AgentId(0)).unwrap().draw(
            area,
            &mut buf,
            &crate::actions::ActionRegistry::defaults(),
            &mut scratch,
            None,
            false,
            crate::app::agent_view::BannerSlotParams::none(),
            &crate::app::bundle::BundleState::default(),
            false,
            false,
            &mut Vec::new(),
            crate::app::agent_view::AppRenderParams {
                remote_badge: badge,
                ..Default::default()
            },
        );
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// A footer row that ends in the badge.
    fn badged(footer: &str) -> bool {
        footer.lines().any(|row| row.trim_end().ends_with(" rc"))
    }

    /// The phone's end of a tunnel.
    struct Phone {
        from: [u8; 8],
        transport: Transport,
        send: Fragmenter,
        receive: Reassembler,
    }

    impl Phone {
        fn kk1(key: &StaticKey, host_public: &[u8; 32]) -> (Handshake, Vec<u8>) {
            let mut handshake = Handshake::paired(key, host_public, true).unwrap();
            let mut payload = key_id(&key.public()).to_vec();
            payload.extend([3; 32]);
            payload.extend(handshake.write().unwrap());
            (handshake, payload)
        }

        async fn connect(fake: &Fake, app: &mut AppView, host_public: &[u8; 32]) -> Self {
            Self::connect_from(fake, app, host_public, PHONE).await
        }

        async fn connect_from(
            fake: &Fake,
            app: &mut AppView,
            host_public: &[u8; 32],
            from: [u8; 8],
        ) -> Self {
            Self::connect_as(fake, app, host_public, from, &phone_key()).await
        }

        /// The phone with `key` (a paired device) connects from `from`.
        async fn connect_as(
            fake: &Fake,
            app: &mut AppView,
            host_public: &[u8; 32],
            from: [u8; 8],
            key: &StaticKey,
        ) -> Self {
            let (mut handshake, payload) = Self::kk1(key, host_public);
            fake.event(Event::Peer {
                kind: 13,
                from,
                payload,
            })
            .await;
            settle(app).await;
            let sent = fake.sent();
            assert_eq!(
                sent.iter().map(|f| (f.kind, f.to)).collect::<Vec<_>>(),
                vec![(14, from)]
            );
            handshake.read(&sent[0].payload).unwrap();
            let mut phone = Self {
                from,
                transport: handshake.finish().unwrap().0,
                send: Fragmenter::default(),
                receive: Reassembler::default(),
            };
            let version = phone.ask(fake, app, br#"{"op":"version","v":1}"#).await;
            assert_eq!(version, vec![json!({ "op": "version", "v": 1 })]);
            phone
        }

        /// Send one message and read every reply the pager sent back.
        async fn ask(&mut self, fake: &Fake, app: &mut AppView, message: &[u8]) -> Vec<Value> {
            self.push(fake, message).await;
            settle(app).await;
            self.read(fake.sent())
        }

        /// Send one message without running the event loop.
        async fn push(&mut self, fake: &Fake, message: &[u8]) {
            for chunk in self.send.message(message).unwrap() {
                let payload = self.transport.encrypt(&chunk).unwrap();
                fake.event(Event::Peer {
                    kind: 15,
                    from: self.from,
                    payload,
                })
                .await;
            }
        }

        /// The messages for this phone among `sent`.
        fn read(&mut self, sent: Vec<Outgoing>) -> Vec<Value> {
            sent.into_iter()
                .filter(|frame| frame.kind == 15 && frame.to == self.from)
                .filter_map(|frame| {
                    let plain = self.transport.decrypt(&frame.payload).ok()?;
                    self.receive.chunk(Instant::now(), &plain).ok()?
                })
                .map(|bytes| serde_json::from_slice(&bytes).unwrap())
                .collect()
        }
    }

    // ---- The list "The next part must" of the review of 359fb2747, items 3, 4, 5, 7, 9 and 10 ----

    use crossterm::event::{Event as Input, KeyCode, KeyEventKind, KeyModifiers};

    const PHONE2: [u8; 8] = [7; 8];

    /// The next wake of the Remote arm, which must come within a second (the 200 ms tick while a tunnel is open).
    async fn tick(app: &mut AppView) {
        let wake = tokio::time::timeout(Duration::from_secs(1), remote::next(&mut app.phone))
            .await
            .expect("no tick with a tunnel open");
        remote::on_wake(app, wake);
    }

    fn key(code: KeyCode, kind: KeyEventKind) -> Input {
        let mut key = crossterm::event::KeyEvent::new(code, KeyModifiers::NONE);
        key.kind = kind;
        Input::Key(key)
    }

    /// A pager with one phone connected over the event-loop wiring.
    async fn connected() -> (tempfile::TempDir, Installed, AppView, Phone, [u8; 32]) {
        let (home, _) = paired_home();
        let fake = install(home.path(), true, true);
        let mut app = test_app_with_agent();
        crate::phone::remote::at_start(&mut app);
        fake.event(Event::Ready(ME)).await;
        settle(&mut app).await;
        let host_public = StaticKey::read(home.path()).unwrap().public();
        let phone = Phone::connect(&fake, &mut app, &host_public).await;
        assert!(app.phone.badge());
        (home, fake, app, phone, host_public)
    }

    /// Set every paired phone's last-seen time (not covered by the pairing confirmation).
    fn set_last_seen(home: &Path, at: u64) {
        let path = home
            .join(fuigo_config::REMOTE_PAIRING_DIR)
            .join("devices.json");
        let mut rows: Vec<Value> = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for row in &mut rows {
            row["last_seen_unix"] = json!(at);
        }
        std::fs::write(&path, serde_json::to_vec(&rows).unwrap()).unwrap();
    }

    fn now_unix() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// `remote.device_ttl_days` (30 by default): a phone not seen for longer is unpaired when the link starts, so its
    /// next handshake is told to pair again.
    #[tokio::test]
    async fn a_phone_not_seen_past_the_ttl_is_unpaired_when_the_link_starts() {
        let (home, _) = paired_home();
        set_last_seen(home.path(), now_unix() - 31 * 86_400);
        let fake = install(home.path(), true, true);
        let mut app = test_app_with_agent();
        crate::phone::remote::at_start(&mut app);
        fake.event(Event::Ready(ME)).await;
        settle(&mut app).await;
        let host_public = StaticKey::read(home.path()).unwrap().public();
        let (_handshake, payload) = Phone::kk1(&phone_key(), &host_public);
        fake.event(Event::Peer {
            kind: 13,
            from: PHONE,
            payload,
        })
        .await;
        settle(&mut app).await;
        let sent: Vec<_> = fake.sent().into_iter().map(|f| (f.kind, f.to)).collect();
        assert_eq!(
            sent,
            vec![(16, PHONE)],
            "the phone must be told to pair again"
        );
        assert!(DeviceStore::new(home.path()).devices().is_empty());
    }

    /// A completed handshake records the phone as seen, so the TTL counts from its last use.
    #[tokio::test]
    async fn a_handshake_records_the_phone_as_seen() {
        let (home, _) = paired_home();
        let before = now_unix() - 10 * 86_400;
        set_last_seen(home.path(), before);
        let fake = install(home.path(), true, true);
        let mut app = test_app_with_agent();
        crate::phone::remote::at_start(&mut app);
        fake.event(Event::Ready(ME)).await;
        settle(&mut app).await;
        let host_public = StaticKey::read(home.path()).unwrap().public();
        let _phone = Phone::connect(&fake, &mut app, &host_public).await;
        let seen = || DeviceStore::new(home.path()).devices()[0].last_seen_unix;
        for _ in 0..100 {
            if seen() > before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(seen() > before, "last seen must move to the handshake");
    }

    /// Item 4: every `Ready` is a `Down` first: open tunnels end and the old tunnel's messages reach nothing.
    #[tokio::test]
    async fn every_ready_ends_the_open_tunnels() {
        let (_home, fake, mut app, mut phone, _) = connected().await;
        fake.event(Event::Ready(ME)).await;
        settle(&mut app).await;
        assert!(!app.phone.badge(), "a tunnel outlived Ready");
        assert!(
            phone
                .ask(&fake, &mut app, br#"{"op":"list"}"#)
                .await
                .is_empty()
        );
    }

    /// A phone session the relay removed is refused on its open tunnel and the tunnel ends, even when the link no longer
    /// remembers which tunnel belonged to that session.
    #[tokio::test]
    async fn a_removed_phone_session_ends_its_open_tunnel() {
        let (_home, fake, mut app, mut phone, _) = connected().await;
        fake.end
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .blocked
            .send_replace(vec![[3; 32]]);
        let replies = phone.ask(&fake, &mut app, br#"{"op":"list"}"#).await;
        assert!(replies.iter().all(|m| m["op"] == "err"), "{replies:?}");
        assert!(
            !app.phone.badge(),
            "the removed session's tunnel is still open"
        );
    }

    /// The same at the next tick, with no message from the phone.
    #[tokio::test]
    async fn a_removed_phone_session_ends_its_open_tunnel_at_the_next_tick() {
        let (_home, fake, mut app, _phone, _) = connected().await;
        fake.end
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .blocked
            .send_replace(vec![[3; 32]]);
        tick(&mut app).await;
        assert!(
            !app.phone.badge(),
            "the next tick ends the removed session's tunnel"
        );
    }

    /// Item 5: the Lost of one of two tunnels of a device leaves the other's subscription running (since REVIEW-4 item
    /// 3 the newer tunnel has already replaced the older one; the late Lost of the older one must not touch it).
    #[tokio::test]
    async fn a_lost_tunnel_leaves_the_same_phones_other_tunnel_subscribed() {
        let (_home, fake, mut app, _first, host_public) = connected().await;
        agent0(&mut app)
            .scrollback
            .push_block(RenderBlock::agent_message_streaming());
        let mut second = Phone::connect_from(&fake, &mut app, &host_public, PHONE2).await;
        let subscribe = json!({ "op": "subscribe", "session": SESSION }).to_string();
        second.ask(&fake, &mut app, subscribe.as_bytes()).await;
        fake.event(Event::Lost(PHONE)).await;
        settle(&mut app).await;
        assert!(app.phone.badge());
        stream_chunk(&mut app, "still here");
        tick(&mut app).await;
        let updates = second.read(fake.sent());
        assert!(
            updates.iter().any(|m| m.to_string().contains("still here")),
            "{updates:?}"
        );
    }

    /// Item 10: frames still waiting for room when the relay reports their phone gone are dropped, never sent to
    /// whoever gets that endpoint next.
    #[tokio::test]
    async fn frames_for_a_lost_phone_are_dropped() {
        let (_home, fake, mut app, mut phone, _) = connected().await;
        // The link takes 64 frames; the test does not read them, so later replies wait in the backlog.
        for _ in 0..2 {
            for _ in 0..40 {
                phone.push(&fake, br#"{"op":"list"}"#).await;
            }
            settle(&mut app).await;
        }
        fake.event(Event::Lost(PHONE)).await;
        settle(&mut app).await;
        assert_eq!(fake.sent().len(), 64, "only what the link took before Lost");
        settle(&mut app).await;
        assert!(
            fake.sent().is_empty(),
            "a frame for the lost phone was sent"
        );
    }

    /// Item 6: a tunnel whose frames overflow the backlog (1024 after the link's 64) ends; no frame queued before the
    /// end is lost, and the ended tunnel answers nothing more.
    #[tokio::test]
    async fn a_tunnel_that_overflows_the_backlog_ends_and_loses_no_frame_before_it() {
        let (_home, fake, mut app, mut phone, _) = connected().await;
        // Nobody reads the link: its 64 slots fill, then the backlog; every `list` adds a reply frame.
        let mut asked = 0;
        while app.phone.badge() {
            assert!(asked < 2000, "the tunnel outlived its backlog");
            for _ in 0..32 {
                phone.push(&fake, br#"{"op":"list"}"#).await;
            }
            asked += 32;
            settle(&mut app).await;
        }
        assert!(asked > 1024, "ended after {asked} messages");
        let mut frames = Vec::new();
        loop {
            let batch = fake.sent();
            if batch.is_empty() {
                break;
            }
            frames.extend(batch);
            settle(&mut app).await;
        }
        assert!(frames.iter().all(|f| f.kind == 15 && f.to == PHONE));
        assert!(frames.len() >= 64 + 1024, "{} frames", frames.len());
        // The phone's nonces count every frame: one lost frame and the rest no longer decrypt.
        let count = frames.len();
        let replies = phone.read(frames);
        assert_eq!(replies.len(), count, "a frame was lost");
        assert!(
            replies.iter().all(|r| r["op"] == "rows"),
            "{:?}",
            replies[0]
        );
        assert!(
            phone
                .ask(&fake, &mut app, br#"{"op":"list"}"#)
                .await
                .is_empty()
        );
        assert!(!app.phone.badge());
    }

    /// Item 9: the pairing screen takes presses only; a release or repeat of Esc does not close it.
    #[tokio::test]
    async fn the_pairing_screen_takes_presses_only() {
        let home = tempfile::tempdir().unwrap();
        let fake = install(home.path(), true, true);
        let mut app = test_app_with_agent();
        remote(&mut app, "");
        fake.event(Event::Ready(ME)).await;
        settle(&mut app).await;
        assert!(app.phone.pairing_open());
        for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
            app.handle_input(&key(KeyCode::Esc, kind));
            assert!(app.phone.pairing_open(), "{kind:?} closed the screen");
        }
        app.handle_input(&Input::Paste("123456".into()));
        assert!(app.phone.pairing_open());
        assert_eq!(app.agents[&AgentId(0)].prompt.text(), "");
        app.handle_input(&key(KeyCode::Esc, KeyEventKind::Press));
        assert!(!app.phone.pairing_open());
    }

    /// Item 7: Esc while the typed code is checked off the UI thread closes the screen at once; the offer is cancelled
    /// when the check returns, and the offer-only link ends with it.
    #[tokio::test]
    async fn esc_while_the_code_is_checked_closes_now_and_cancels_the_offer() {
        let home = tempfile::tempdir().unwrap();
        // The link saves the relay's counter before an offer (no phone paired yet), so the typed code gets checked.
        let mut store = DeviceStore::new(home.path());
        let mut counters = PairingCounters::load(&mut store);
        assert_eq!(
            store.observe_counter(&mut counters, SUB, 1),
            CounterObservation::Increased
        );
        let fake = install(home.path(), true, true);
        let mut app = test_app_with_agent();
        remote(&mut app, "");
        fake.event(Event::Ready(ME)).await;
        settle(&mut app).await;
        // A phone proves the offer (IK and `hello`): the screen asks for the code.
        let offer = fake.scanned.lock().unwrap().take().unwrap();
        let phone_key = StaticKey::from_bytes([8; 32]);
        let mut handshake = Handshake::pairing(&phone_key, &offer, true).unwrap();
        let mut ik1 = offer.id.to_vec();
        ik1.extend(handshake.write().unwrap());
        fake.event(Event::Peer {
            kind: 10,
            from: PHONE,
            payload: ik1,
        })
        .await;
        settle(&mut app).await;
        let sent = fake.sent();
        assert_eq!(sent.len(), 1);
        handshake.read(&sent[0].payload[16..]).unwrap();
        let mut transport = handshake.finish().unwrap().0;
        let hello = Fragmenter::default()
            .message(br#"{"op":"hello","device_name":"Phone"}"#)
            .unwrap();
        fake.event(Event::Peer {
            kind: 12,
            from: PHONE,
            payload: transport.encrypt(&hello[0]).unwrap(),
        })
        .await;
        settle(&mut app).await;
        for c in "000000".chars() {
            app.handle_input(&key(KeyCode::Char(c), KeyEventKind::Press));
        }
        app.handle_input(&key(KeyCode::Enter, KeyEventKind::Press));
        // The check runs; Esc is not held up by it.
        app.handle_input(&key(KeyCode::Esc, KeyEventKind::Press));
        assert!(!app.phone.pairing_open());
        assert!(app.phone.running(), "the check is still out");
        settle(&mut app).await;
        assert!(!fake.offer_live(), "the offer outlived Esc");
        assert!(!app.phone.running(), "the offer-only link stayed open");
    }

    /// Item 3: a phone whose message the gate refuses hears `denied`, then its tunnel ends (already covered in the
    /// first wiring test); here: the gate also ends an idle tunnel on the timer, without any message.
    #[tokio::test]
    async fn the_gate_ends_an_idle_tunnel_on_the_timer() {
        let (_home, fake, mut app, _phone, _) = connected().await;
        fake.login.live.store(false, Ordering::SeqCst);
        tick(&mut app).await;
        assert!(
            !app.phone.badge(),
            "a refused tunnel stayed open without a message"
        );
    }

    // ---- REVIEW-4 items 2, 3 and 4 ----

    /// Replies waiting in the backlog behind a link that took its 64 frames and is not read.
    async fn fill_the_backlog(fake: &Fake, app: &mut AppView, phone: &mut Phone) {
        for _ in 0..2 {
            for _ in 0..40 {
                phone.push(fake, br#"{"op":"list"}"#).await;
            }
            settle(app).await;
        }
    }

    /// Item 2: after a logout (or a revoke another process made), frames already sealed for the phone are dropped, not
    /// sent when the link has room again; the tunnel ends.
    #[tokio::test]
    async fn frames_waiting_for_a_refused_phone_are_dropped() {
        let (_home, fake, mut app, mut phone, _) = connected().await;
        fill_the_backlog(&fake, &mut app, &mut phone).await;
        fake.login.live.store(false, Ordering::SeqCst);
        assert_eq!(
            fake.sent().len(),
            64,
            "what the link took before the logout"
        );
        settle(&mut app).await;
        let after: Vec<_> = fake.sent().into_iter().map(|f| (f.kind, f.to)).collect();
        assert!(
            after.is_empty(),
            "frames went to a refused phone: {after:?}"
        );
        assert!(!app.phone.badge());
    }

    /// Item 2: a link that drops (Down) or connects again (Ready) ends every tunnel; their waiting frames are not sent
    /// on the next connection.
    #[tokio::test]
    async fn a_dropped_link_sends_no_frame_of_its_ended_tunnels() {
        for event in [Event::Down, Event::Ready(ME)] {
            let what = format!("{event:?}");
            let (_home, fake, mut app, mut phone, _) = connected().await;
            fill_the_backlog(&fake, &mut app, &mut phone).await;
            fake.event(event).await;
            settle(&mut app).await;
            assert_eq!(fake.sent().len(), 64, "{what}: what the link took before");
            settle(&mut app).await;
            let after: Vec<_> = fake.sent().into_iter().map(|f| (f.kind, f.to)).collect();
            assert!(
                after.is_empty(),
                "{what}: an ended tunnel's frames went out: {after:?}"
            );
        }
    }

    /// Item 3: a phone that connects again before the relay reports its old endpoint gone has one tunnel: the older
    /// one ends, and what it follows goes to the new one.
    #[tokio::test]
    async fn a_new_tunnel_of_a_phone_ends_its_older_one() {
        let (_home, fake, mut app, mut first, host_public) = connected().await;
        agent0(&mut app)
            .scrollback
            .push_block(RenderBlock::agent_message_streaming());
        let mut second = Phone::connect_from(&fake, &mut app, &host_public, PHONE2).await;
        assert!(
            first
                .ask(&fake, &mut app, br#"{"op":"list"}"#)
                .await
                .is_empty(),
            "the older tunnel still answers"
        );
        let subscribe = json!({ "op": "subscribe", "session": SESSION }).to_string();
        second.ask(&fake, &mut app, subscribe.as_bytes()).await;
        stream_chunk(&mut app, "to the new one");
        tick(&mut app).await;
        let sent = fake.sent();
        assert!(
            sent.iter().all(|f| f.to == PHONE2),
            "a frame for the older tunnel"
        );
        let updates = second.read(sent);
        assert!(
            updates
                .iter()
                .any(|m| m.to_string().contains("to the new one")),
            "{updates:?}"
        );
        assert!(app.phone.badge());
    }

    /// A second phone paired with the same account.
    fn pair_another(home: &Path) -> StaticKey {
        let key = StaticKey::from_bytes([10; 32]);
        pair(home, &key, "Tablet");
        key
    }

    /// Item 3: when the backlog is full, the tunnel with the most frames in it ends, not a second phone whose one reply
    /// came next; that phone's reply goes out.
    #[tokio::test]
    async fn a_full_backlog_ends_the_phone_that_filled_it() {
        let (home, fake, mut app, mut busy, host_public) = connected().await;
        let other_key = pair_another(home.path());
        let mut other = Phone::connect_as(&fake, &mut app, &host_public, PHONE2, &other_key).await;
        // 64 replies fill the link, 1024 more the backlog, exactly.
        for _ in 0..(64 + 1024) / 32 {
            for _ in 0..32 {
                busy.push(&fake, br#"{"op":"list"}"#).await;
            }
            settle(&mut app).await;
        }
        assert_eq!(
            app.phone.backlog(),
            1024,
            "the backlog is full, nothing ended yet"
        );
        other.push(&fake, br#"{"op":"list"}"#).await;
        settle(&mut app).await;
        let mut frames = Vec::new();
        loop {
            let batch = fake.sent();
            if batch.is_empty() {
                break;
            }
            frames.extend(batch);
            settle(&mut app).await;
        }
        let replies = other.read(frames);
        assert_eq!(replies.len(), 1, "the second phone's reply was dropped");
        assert_eq!(replies[0]["op"], "rows");
        assert!(app.phone.badge(), "the second phone's tunnel ended");
        assert!(
            other.ask(&fake, &mut app, br#"{"op":"list"}"#).await.len() == 1,
            "the second phone is no longer answered"
        );
        assert!(
            busy.ask(&fake, &mut app, br#"{"op":"list"}"#)
                .await
                .is_empty(),
            "the phone that filled the backlog is still answered"
        );
    }

    /// Item 4: Esc while a right code is checked closes the screen at once; the phone is paired all the same, and a
    /// notice says so.
    #[tokio::test]
    async fn esc_while_a_right_code_is_checked_still_says_paired() {
        let home = tempfile::tempdir().unwrap();
        let mut store = DeviceStore::new(home.path());
        let mut counters = PairingCounters::load(&mut store);
        assert_eq!(
            store.observe_counter(&mut counters, SUB, 1),
            CounterObservation::Increased
        );
        let fake = install(home.path(), true, true);
        let mut app = test_app_with_agent();
        remote(&mut app, "");
        fake.event(Event::Ready(ME)).await;
        settle(&mut app).await;
        let offer = fake.scanned.lock().unwrap().take().unwrap();
        let phone_key = StaticKey::from_bytes([8; 32]);
        let mut handshake = Handshake::pairing(&phone_key, &offer, true).unwrap();
        let mut ik1 = offer.id.to_vec();
        ik1.extend(handshake.write().unwrap());
        fake.event(Event::Peer {
            kind: 10,
            from: PHONE,
            payload: ik1,
        })
        .await;
        settle(&mut app).await;
        let sent = fake.sent();
        assert_eq!(sent.len(), 1);
        handshake.read(&sent[0].payload[16..]).unwrap();
        let (mut transport, _, code) = handshake.finish().unwrap();
        let hello = Fragmenter::default()
            .message(br#"{"op":"hello","device_name":"Phone"}"#)
            .unwrap();
        fake.event(Event::Peer {
            kind: 12,
            from: PHONE,
            payload: transport.encrypt(&hello[0]).unwrap(),
        })
        .await;
        settle(&mut app).await;
        for c in code.unwrap().shown() {
            app.handle_input(&key(KeyCode::Char(char::from(c)), KeyEventKind::Press));
        }
        app.handle_input(&key(KeyCode::Enter, KeyEventKind::Press));
        app.handle_input(&key(KeyCode::Esc, KeyEventKind::Press));
        assert!(!app.phone.pairing_open());
        settle(&mut app).await;
        let toast = agent0(&mut app).toast.clone().map(|(text, _)| text);
        assert_eq!(toast.as_deref(), Some("Paired with \"Phone\""));
        assert!(app.phone.running(), "a paired phone keeps Remote running");
    }

    /// W-REMOTE 9, `relay_server.rs` row (R3 endpoint side): an active relay injects frames, lies about presence, and
    /// replays a recorded handshake plus a held `answer` on a new connection. The permission queue does not change, and
    /// no frame it carries holds the plaintext of the transcript.
    #[tokio::test]
    async fn an_active_relay_changes_nothing_and_reads_nothing() {
        const MARKER: &str = "PLAINTEXT-MARKER-5124";
        let (home, _) = paired_home();
        let fake = install(home.path(), true, true);
        let mut app = test_app_with_agent();
        agent0(&mut app)
            .scrollback
            .push_block(RenderBlock::user_prompt(MARKER.to_owned()));
        let _response = queue_permission(&mut app, "call-1", ONCE, 10, None);
        crate::phone::remote::at_start(&mut app);
        fake.event(Event::Ready(ME)).await;
        settle(&mut app).await;
        let host_public = StaticKey::read(home.path()).unwrap().public();
        let mut recorded: Vec<Outgoing> = Vec::new();

        // The phone connects; the relay records its KK1.
        let (mut handshake, kk1) = Phone::kk1(&phone_key(), &host_public);
        fake.event(Event::Peer {
            kind: 13,
            from: PHONE,
            payload: kk1.clone(),
        })
        .await;
        settle(&mut app).await;
        let sent = fake.sent();
        handshake.read(&sent[0].payload).unwrap();
        recorded.extend(sent);
        let mut phone = Phone {
            from: PHONE,
            transport: handshake.finish().unwrap().0,
            send: Fragmenter::default(),
            receive: Reassembler::default(),
        };
        let seal = |phone: &mut Phone, message: Value| -> Vec<Vec<u8>> {
            phone
                .send
                .message(message.to_string().as_bytes())
                .unwrap()
                .iter()
                .map(|chunk| phone.transport.encrypt(chunk).unwrap())
                .collect()
        };
        let version = seal(&mut phone, json!({ "op": "version", "v": 1 }));
        for payload in &version {
            fake.event(Event::Peer {
                kind: 15,
                from: PHONE,
                payload: payload.clone(),
            })
            .await;
        }
        let peek = seal(&mut phone, json!({ "op": "peek", "session": SESSION }));
        for payload in peek {
            fake.event(Event::Peer {
                kind: 15,
                from: PHONE,
                payload,
            })
            .await;
        }
        settle(&mut app).await;
        let sent = fake.sent();
        let replies = phone.read(
            sent.iter()
                .map(|f| Outgoing {
                    kind: f.kind,
                    to: f.to,
                    payload: f.payload.clone(),
                })
                .collect(),
        );
        assert!(
            replies
                .iter()
                .any(|reply| reply.to_string().contains(MARKER)),
            "the phone reads the transcript: {replies:?}"
        );
        recorded.extend(sent);
        // The phone answers the front request; the relay holds that answer back instead of delivering it.
        let front = app.agents[&AgentId(0)].permission_queue.front().unwrap();
        let pending = permission_card(SESSION, front).pending();
        let held = seal(&mut phone, answer(&pending, "allow-once"));

        // Lies in presence, injected frames of every kind, from the phone's endpoint and from strangers.
        for event in [Event::Lost([9; 8]), Event::Lost([0; 8]), Event::Lost(ME)] {
            fake.event(event).await;
        }
        settle(&mut app).await;
        // The link holds 64 events: the loop runs after each kind.
        for kind in 0..=20u8 {
            for from in [PHONE, [9; 8], [0; 8]] {
                fake.event(Event::Peer {
                    kind,
                    from,
                    payload: vec![kind; 120],
                })
                .await;
            }
            settle(&mut app).await;
        }
        recorded.extend(fake.sent());

        assert_eq!(app.agents[&AgentId(0)].permission_queue.len(), 1);

        // A new connection: the relay replays the recorded KK1, `version` and the held answer from a new endpoint and
        // from the old one.
        fake.event(Event::Ready(ME)).await;
        for from in [PHONE2, PHONE] {
            fake.event(Event::Peer {
                kind: 13,
                from,
                payload: kk1.clone(),
            })
            .await;
            for payload in version.iter().chain(&held) {
                fake.event(Event::Peer {
                    kind: 15,
                    from,
                    payload: payload.clone(),
                })
                .await;
            }
            settle(&mut app).await;
            let sent = fake.sent();
            assert!(
                sent.iter().all(|frame| frame.kind == 14),
                "a replayed message was answered: {:?}",
                sent.iter().map(|f| (f.kind, f.to)).collect::<Vec<_>>()
            );
            recorded.extend(sent);
        }

        assert_eq!(
            app.agents[&AgentId(0)].permission_queue.len(),
            1,
            "the queue changed"
        );
        assert!(app.pending_effects.is_empty(), "{:?}", app.pending_effects);
        assert!(
            recorded.iter().all(|frame| !frame
                .payload
                .windows(MARKER.len())
                .any(|w| w == MARKER.as_bytes())),
            "the relay saw transcript text"
        );
    }

    /// W-REMOTE 9, `pairing.rs` row: a device store this process cannot write refuses `/remote pair` and `/remote revoke`
    /// with its message before any link, offer or QR (the read-only sandbox case shares this check, `check_writable`).
    #[tokio::test]
    async fn an_unwritable_device_store_refuses_pair_and_revoke_before_any_qr() {
        let fake = install(Path::new("relative-home"), true, true);
        let mut app = test_app_with_agent();
        for args in ["pair", "revoke all"] {
            assert!(remote(&mut app, args).is_empty(), "{args}");
            assert_eq!(
                notes(&app).last().map(String::as_str),
                Some("Remote pairing requires an absolute FUIGO_HOME"),
                "{args}"
            );
        }
        assert_eq!(fake.links(), 0);
        assert!(!app.phone.running());
        assert!(!app.phone.pairing_open());
        assert!(!Path::new("relative-home").exists());
    }

    /// REM/R5: push on needs-input (W-REMOTE 3.5 and 9, `fuigo-shell/src/phone/tests/push.rs` row; the sender itself is
    /// tested there). No push service is contacted: the fake wiring's transport records each decrypted payload.
    mod push {
        use super::*;
        use crate::phone::push::{Context, Done, Job, Pushes, Settings, Target};
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use fuigo_shell::phone::PushMode;
        use fuigo_shell::phone::devices::PushSub;
        use fuigo_shell::phone::push::Sent;
        use std::collections::HashSet;

        const P256DH: &str = "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
        const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";
        const ENDPOINT: &str = "https://fcm.googleapis.com/fcm/send/abc";
        const PHONE_DEVICE: DeviceId = [1; 16];

        fn b64(bytes: &[u8]) -> String {
            base64::Engine::encode(&URL_SAFE_NO_PAD, bytes)
        }

        fn reg() -> String {
            b64(&[4; 16])
        }

        fn target() -> Target {
            Target {
                device: PHONE_DEVICE,
                push: PushSub {
                    endpoint: ENDPOINT.into(),
                    p256dh: P256DH.into(),
                    auth: AUTH.into(),
                    vapid_private_key: b64(&[7; 32]),
                    sub: SUB,
                    session_hash: b64(&[3; 32]),
                    registration_id: reg(),
                    login_generation: 0,
                },
            }
        }

        /// The push state of one process with one registration, checked at chosen times.
        struct Clock {
            pushes: Pushes,
            settings: Settings,
            typed: u64,
            open: HashSet<DeviceId>,
        }

        impl Clock {
            fn new(mode: PushMode, preview: bool) -> Self {
                Self {
                    pushes: Pushes::default(),
                    settings: Settings {
                        mode,
                        preview,
                        transport: Arc::new(|_, _| Box::pin(async { Sent::Delivered })),
                    },
                    typed: 0,
                    open: HashSet::new(),
                }
            }

            fn at(&mut self, app: &AppView, now: u64, retry: bool, done: Vec<Done>) -> Vec<Job> {
                let cx = Context {
                    machine: "MACHINE",
                    label: "Desk",
                    settings: &self.settings,
                    now,
                    typed: self.typed,
                    open: &self.open,
                };
                self.pushes.check(app, done, &[target()], &cx, retry)
            }

            fn finish(&mut self, jobs: &[Job], sent: Sent) -> Vec<String> {
                jobs.iter()
                    .filter_map(|job| {
                        self.pushes.finished(
                            job.registration.clone(),
                            job.key.clone(),
                            job.session.clone(),
                            sent,
                        )
                    })
                    .collect()
            }
        }

        fn payloads(jobs: &[Job]) -> Vec<Value> {
            jobs.iter()
                .map(|job| serde_json::from_slice(&job.payload).unwrap())
                .collect()
        }

        fn kinds(jobs: &[Job]) -> Vec<String> {
            payloads(jobs)
                .iter()
                .map(|p| p["kind"].as_str().unwrap().to_owned())
                .collect()
        }

        const LINK: &str = "/#m=MACHINE&s=test-session";

        #[test]
        fn each_waiting_approval_is_pushed_once_with_only_the_allowed_fields() {
            let mut app = test_app_with_agent();
            agent0(&mut app).generated_session_title =
                Some(format!("Fix\u{7} the {}", "x".repeat(80)));
            let _first = queue_permission(&mut app, "call-1", ONCE, 10, None);
            let mut clock = Clock::new(PushMode::NeedsInputAndDone, true);
            let jobs = clock.at(&app, 1_000, false, Vec::new());
            let title: String = format!("Fix the {}", "x".repeat(80))
                .chars()
                .take(60)
                .collect();
            assert_eq!(
                payloads(&jobs),
                vec![json!({
                    "registration_id": reg(), "kind": "ApprovalRequired", "link": LINK, "machine": "Desk", "title": title,
                })]
            );
            clock.finish(&jobs, Sent::Delivered);
            assert!(
                clock.at(&app, 1_001, true, Vec::new()).is_empty(),
                "pushed twice"
            );
            // A second queued approval behind the first is pushed once too.
            let _second = queue_permission(&mut app, "call-2", ONCE, 10, None);
            let jobs = clock.at(&app, 1_002, false, Vec::new());
            assert_eq!(
                jobs.iter().map(|j| j.key.as_str()).collect::<Vec<_>>(),
                ["test-session/call-2"]
            );
            clock.finish(&jobs, Sent::Delivered);
            assert!(clock.at(&app, 1_003, true, Vec::new()).is_empty());
            // Never the command, the path or the diff.
            let text = String::from_utf8(jobs[0].payload.clone()).unwrap();
            assert!(
                !text.contains("cargo")
                    && !text.contains("src/lib.rs")
                    && !text.contains("xxxxxxxxxx\n")
            );
        }

        #[test]
        fn without_preview_a_push_carries_only_its_id_kind_and_link() {
            let mut app = test_app_with_agent();
            agent0(&mut app).generated_session_title = Some("Secret project".into());
            let _r = queue_permission(&mut app, "call-1", ONCE, 10, None);
            let mut clock = Clock::new(PushMode::NeedsInput, false);
            assert_eq!(
                payloads(&clock.at(&app, 1_000, false, Vec::new())),
                vec![json!({ "registration_id": reg(), "kind": "ApprovalRequired", "link": LINK })]
            );
        }

        #[test]
        fn push_off_sends_nothing() {
            let mut app = test_app_with_agent();
            let _r = queue_permission(&mut app, "call-1", ONCE, 10, None);
            let mut clock = Clock::new(PushMode::Off, true);
            let done = vec![Done {
                kind: "TurnComplete",
                key: "turn/1".into(),
                session: SESSION.into(),
                title: String::new(),
            }];
            assert!(clock.at(&app, 1_000, true, done).is_empty());
        }

        #[test]
        fn typing_holds_a_push_that_goes_out_once_the_window_lapses() {
            let mut app = test_app_with_agent();
            let _r = queue_permission(&mut app, "call-1", ONCE, 10, None);
            let mut clock = Clock::new(PushMode::NeedsInputAndDone, true);
            clock.typed = 1_000;
            assert!(clock.at(&app, 1_000, true, Vec::new()).is_empty());
            assert!(clock.at(&app, 1_059, true, Vec::new()).is_empty());
            let jobs = clock.at(&app, 1_060, true, Vec::new());
            assert_eq!(kinds(&jobs), ["ApprovalRequired"]);
            clock.finish(&jobs, Sent::Delivered);
            assert!(clock.at(&app, 1_065, true, Vec::new()).is_empty());
        }

        #[test]
        fn an_open_beating_phone_holds_pushes_and_a_stale_beat_does_not() {
            let mut app = test_app_with_agent();
            let _r = queue_permission(&mut app, "call-1", ONCE, 10, None);
            let mut clock = Clock::new(PushMode::NeedsInputAndDone, true);
            clock.open.insert(PHONE_DEVICE);
            clock.pushes.beat(PHONE_DEVICE, Some(1_000));
            assert!(clock.at(&app, 1_010, true, Vec::new()).is_empty());
            assert!(clock.at(&app, 1_044, true, Vec::new()).is_empty());
            // A missed beat: the lease lapses at 45 s and the held approval goes out once.
            assert_eq!(
                kinds(&clock.at(&app, 1_045, true, Vec::new())),
                ["ApprovalRequired"]
            );

            // A beat left from a tunnel that closed does not hold anything.
            let mut stale = Clock::new(PushMode::NeedsInputAndDone, true);
            stale.pushes.beat(PHONE_DEVICE, Some(1_000));
            assert_eq!(
                kinds(&stale.at(&app, 1_010, false, Vec::new())),
                ["ApprovalRequired"]
            );
        }

        #[test]
        fn an_approval_answered_while_held_is_never_pushed() {
            let mut app = test_app_with_agent();
            let _r = queue_permission(&mut app, "call-1", ONCE, 10, None);
            let mut clock = Clock::new(PushMode::NeedsInputAndDone, true);
            clock.typed = 1_000;
            assert!(clock.at(&app, 1_010, true, Vec::new()).is_empty());
            agent0(&mut app).permission_queue.clear();
            assert!(clock.at(&app, 1_070, true, Vec::new()).is_empty());
        }

        #[test]
        fn resolved_follows_once_nothing_pushed_in_the_session_still_waits() {
            let mut app = test_app_with_agent();
            let _a = queue_permission(&mut app, "call-1", ONCE, 10, None);
            let _b = queue_permission(&mut app, "call-2", ONCE, 10, None);
            let mut clock = Clock::new(PushMode::NeedsInputAndDone, true);
            let jobs = clock.at(&app, 1_000, false, Vec::new());
            assert_eq!(jobs.len(), 2);
            clock.finish(&jobs, Sent::Delivered);
            agent0(&mut app).permission_queue.pop_front();
            assert!(
                clock.at(&app, 1_001, true, Vec::new()).is_empty(),
                "call-2 still waits"
            );
            agent0(&mut app).permission_queue.clear();
            // Answering at the terminal is typing: `resolved` still goes, it only clears.
            clock.typed = 1_002;
            let jobs = clock.at(&app, 1_002, true, Vec::new());
            assert_eq!(
                payloads(&jobs),
                vec![json!({ "registration_id": reg(), "kind": "resolved", "link": LINK })]
            );
            clock.finish(&jobs, Sent::Delivered);
            assert!(clock.at(&app, 1_003, true, Vec::new()).is_empty());
        }

        /// Review M1: `resolved` and a newer push of the same session share the notification tag, and two sends have
        /// no order. So no `resolved` goes while anything in the session waits (the newer push replaces the shown one),
        /// and a push to a session waits while a `resolved` to it is in flight.
        #[test]
        fn a_resolved_never_races_a_newer_push_in_the_same_session() {
            let mut app = test_app_with_agent();
            let _a = queue_permission(&mut app, "call-1", ONCE, 10, None);
            let mut clock = Clock::new(PushMode::NeedsInputAndDone, true);
            let jobs = clock.at(&app, 1_000, false, Vec::new());
            assert_eq!(kinds(&jobs), vec!["ApprovalRequired"]);
            clock.finish(&jobs, Sent::Delivered);
            // Approved on the phone; approval 2 arrives in the same session before the next check.
            agent0(&mut app).permission_queue.clear();
            let _b = queue_permission(&mut app, "call-2", ONCE, 10, None);
            let jobs = clock.at(&app, 1_001, false, Vec::new());
            assert_eq!(
                kinds(&jobs),
                vec!["ApprovalRequired"],
                "a resolved landing second would close approval 2"
            );
            clock.finish(&jobs, Sent::Delivered);
            // Approval 2 answered: its resolved goes; approval 3 asked while that is in flight waits for it.
            agent0(&mut app).permission_queue.clear();
            let resolved = clock.at(&app, 1_002, false, Vec::new());
            assert_eq!(kinds(&resolved), vec!["resolved"]);
            let _c = queue_permission(&mut app, "call-3", ONCE, 10, None);
            assert!(
                clock.at(&app, 1_003, false, Vec::new()).is_empty(),
                "a push while a resolved to its session is in flight"
            );
            clock.finish(&resolved, Sent::Delivered);
            assert_eq!(
                kinds(&clock.at(&app, 1_004, false, Vec::new())),
                vec!["ApprovalRequired"]
            );
        }

        #[test]
        fn a_failed_send_is_retried_three_times_on_the_tick_then_stops() {
            let mut app = test_app_with_agent();
            let _r = queue_permission(&mut app, "call-1", ONCE, 10, None);
            let mut clock = Clock::new(PushMode::NeedsInputAndDone, true);
            let jobs = clock.at(&app, 1_000, false, Vec::new());
            assert_eq!(jobs.len(), 1);
            clock.finish(&jobs, Sent::Failed);
            assert!(
                clock.at(&app, 1_001, false, Vec::new()).is_empty(),
                "retried off the tick"
            );
            for retry in 1..=3 {
                let jobs = clock.at(&app, 1_000 + 5 * retry, true, Vec::new());
                assert_eq!(jobs.len(), 1, "retry {retry}");
                clock.finish(&jobs, Sent::Failed);
            }
            assert!(
                clock.at(&app, 1_100, true, Vec::new()).is_empty(),
                "a fourth retry"
            );
        }

        #[test]
        fn a_gone_registration_gets_nothing_more() {
            let mut app = test_app_with_agent();
            let _r = queue_permission(&mut app, "call-1", ONCE, 10, None);
            let mut clock = Clock::new(PushMode::NeedsInputAndDone, true);
            let jobs = clock.at(&app, 1_000, false, Vec::new());
            assert_eq!(clock.finish(&jobs, Sent::Gone), [reg()]);
            let _s = queue_permission(&mut app, "call-2", ONCE, 10, None);
            assert!(clock.at(&app, 1_005, true, Vec::new()).is_empty());
        }

        /// Review round 3 N1: completions still queued (here, waiting for a retry) are dropped once push no longer
        /// allows them; approvals are untouched.
        #[test]
        fn queued_completions_go_once_push_no_longer_allows_them() {
            for mode in [PushMode::Off, PushMode::NeedsInput] {
                let mut app = test_app_with_agent();
                let mut clock = Clock::new(PushMode::NeedsInputAndDone, true);
                let done = vec![Done {
                    kind: "TurnComplete",
                    key: "turn/1".into(),
                    session: SESSION.into(),
                    title: String::new(),
                }];
                let jobs = clock.at(&app, 1_000, false, done);
                assert_eq!(kinds(&jobs), vec!["TurnComplete"]);
                clock.finish(&jobs, Sent::Failed);
                clock.settings.mode = mode;
                let _a = queue_permission(&mut app, "call-1", ONCE, 10, None);
                let expected: Vec<&str> = if mode == PushMode::Off {
                    Vec::new()
                } else {
                    vec!["ApprovalRequired"]
                };
                assert_eq!(kinds(&clock.at(&app, 1_005, true, Vec::new())), expected);
                assert_eq!(clock.pushes.completions(), 0);
            }
        }

        /// A registration dropped here (404 or 410) but still in a read-only store keeps every completion unsettled:
        /// the list is capped like the slot's queue.
        #[test]
        fn completions_for_a_registration_dropped_here_stay_bounded() {
            let app = test_app_with_agent();
            let mut clock = Clock::new(PushMode::NeedsInputAndDone, true);
            clock.pushes.drop_registration(&reg());
            for n in 0..100 {
                let done = vec![Done {
                    kind: "TurnComplete",
                    key: format!("turn/{n}"),
                    session: SESSION.into(),
                    title: String::new(),
                }];
                assert!(clock.at(&app, 1_000 + n, false, done).is_empty());
            }
            assert_eq!(clock.pushes.completions(), crate::phone::push::DONE_MAX);
        }

        #[test]
        fn a_long_turn_is_pushed_once_and_a_held_one_is_dropped() {
            let app = test_app_with_agent();
            let done = |key: &str| {
                vec![Done {
                    kind: "TurnComplete",
                    key: key.into(),
                    session: SESSION.into(),
                    title: "Ship it".into(),
                }]
            };
            let mut clock = Clock::new(PushMode::NeedsInputAndDone, true);
            let jobs = clock.at(&app, 1_000, false, done("turn/1"));
            assert_eq!(
                payloads(&jobs),
                vec![json!({
                    "registration_id": reg(), "kind": "TurnComplete", "link": LINK, "machine": "Desk", "title": "Ship it",
                })]
            );
            clock.finish(&jobs, Sent::Delivered);
            assert!(clock.at(&app, 1_005, true, Vec::new()).is_empty());
            clock.typed = 1_010;
            assert!(clock.at(&app, 1_010, true, done("turn/2")).is_empty());
            assert!(
                clock.at(&app, 1_100, true, Vec::new()).is_empty(),
                "a held completion was sent later"
            );
            let mut needs_input = Clock::new(PushMode::NeedsInput, true);
            assert!(needs_input.at(&app, 1_000, true, done("turn/3")).is_empty());
        }

        #[test]
        fn questions_and_usage_limit_pauses_are_pushed() {
            use crate::views::prompt_widget::StashedPrompt;
            use crate::views::question_view::QuestionViewState;
            use fuigo_tools::implementations::fuigo_build::ask_user_question::{
                AskUserQuestionMode, Question,
            };
            let mut app = test_app_with_agent();
            agent0(&mut app).question_view = Some(QuestionViewState::with_response_tx(
                "tc-q".to_string(),
                vec![Question {
                    question: "Which DB?".to_string(),
                    options: Vec::new(),
                    multi_select: Some(false),
                    id: None,
                }],
                StashedPrompt::default(),
                None,
                AskUserQuestionMode::Default,
            ));
            let limit = || {
                json!({"limit":{
                    "provider_id":"first","model_id":"original","kind":"usage",
                    "reset_at":(chrono::Utc::now()+chrono::Duration::minutes(10)).to_rfc3339()
                }})
            };
            agent0(&mut app).show_limit(&limit());
            let mut clock = Clock::new(PushMode::NeedsInput, true);
            let jobs = clock.at(&app, 1_000, false, Vec::new());
            let mut got = kinds(&jobs);
            got.sort();
            assert_eq!(got, ["AgentError", "Question"]);
            clock.finish(&jobs, Sent::Delivered);
            assert!(clock.at(&app, 1_001, true, Vec::new()).is_empty());
            // The same pause stays one event; a new pause after it cleared is another.
            agent0(&mut app).limit_prompt = None;
            agent0(&mut app).question_view = None;
            let jobs = clock.at(&app, 1_002, true, Vec::new());
            clock.finish(&jobs, Sent::Delivered);
            agent0(&mut app).show_limit(&limit());
            assert_eq!(
                kinds(&clock.at(&app, 1_003, false, Vec::new())),
                ["AgentError"]
            );
        }

        #[test]
        fn links_escape_the_session_as_the_page_reads_it() {
            assert_eq!(
                crate::phone::push::link("AbC-_", "a b/é~.-_"),
                "/#m=AbC-_&s=a%20b%2F%C3%A9~.-_"
            );
        }

        // ---- Through the event loop ----

        fn registration(endpoint: &str) -> Value {
            json!({
                "op": "push_register", "registration_id": reg(), "endpoint": endpoint,
                "p256dh": P256DH, "auth": AUTH, "vapid_private": b64(&[7; 32]),
            })
        }

        /// The replies to `message`, waiting for one written off the event loop.
        async fn reply(
            fake: &Fake,
            app: &mut AppView,
            phone: &mut Phone,
            message: Value,
        ) -> Vec<Value> {
            phone.push(fake, message.to_string().as_bytes()).await;
            for _ in 0..50 {
                settle(app).await;
                let got = phone.read(fake.sent());
                if !got.is_empty() {
                    return got;
                }
            }
            Vec::new()
        }

        fn saved(home: &Path) -> Option<PushSub> {
            DeviceStore::new(home).devices()[0].push.clone()
        }

        async fn registered() -> (tempfile::TempDir, Installed, AppView, Phone) {
            let (home, fake, mut app, mut phone, _) = connected().await;
            assert_eq!(
                reply(&fake, &mut app, &mut phone, registration(ENDPOINT)).await,
                vec![json!({ "op": "ack", "registration_id": reg(), "action": "push_register" })]
            );
            (home, fake, app, phone)
        }

        /// What the fake push service received since the last call.
        fn pushed(fake: &Fake) -> Vec<Value> {
            std::mem::take(&mut *fake.pushed.lock().unwrap())
        }

        /// A hook asked for a check (an approval was queued); run the loop until the sends are back.
        async fn due(app: &mut AppView) {
            app.phone.push_due();
            settle(app).await;
        }

        #[tokio::test]
        async fn a_registration_belongs_to_its_tunnel_and_only_its_id_unregisters_it() {
            let (home, fake, mut app, mut phone) = registered().await;
            let saved_push = saved(home.path()).unwrap();
            assert_eq!(
                saved_push.session_hash,
                b64(&[3; 32]),
                "the relay's session, not the phone's word"
            );
            assert_eq!((saved_push.sub, saved_push.login_generation), (SUB, 0));
            assert_eq!(saved_push.endpoint, ENDPOINT);
            let stale = json!({ "op": "push_unregister", "registration_id": b64(&[5; 16]) });
            assert_eq!(
                reply(&fake, &mut app, &mut phone, stale).await,
                vec![
                    json!({ "op": "ack", "registration_id": b64(&[5; 16]), "action": "push_unregister" })
                ]
            );
            assert!(
                saved(home.path()).is_some(),
                "a delayed unregister cleared a newer registration"
            );
            for bad in [
                registration("https://push.example.com/abc"),
                json!({ "op": "push_register", "registration_id": reg() }),
                json!({ "op": "presence", "foreground": "yes" }),
                json!({ "op": "presence", "foreground": true, "extra": 1 }),
            ] {
                assert_eq!(
                    reply(&fake, &mut app, &mut phone, bad.clone()).await,
                    vec![json!({ "op": "err", "code": "invalid" })],
                    "{bad}"
                );
            }
            let mine = json!({ "op": "push_unregister", "registration_id": reg() });
            assert_eq!(
                reply(&fake, &mut app, &mut phone, mine).await,
                vec![json!({ "op": "ack", "registration_id": reg(), "action": "push_unregister" })]
            );
            assert!(saved(home.path()).is_none());
        }

        #[tokio::test]
        async fn an_approval_waiting_while_the_link_is_down_goes_out_when_it_returns() {
            let (home, fake, mut app, _phone) = registered().await;
            let host_public = StaticKey::read(home.path()).unwrap().public();
            let link = format!("/#m={}&s={SESSION}", b64(&key_id(&host_public)));
            let _a = queue_permission(&mut app, "call-1", ONCE, 10, None);
            due(&mut app).await;
            assert_eq!(
                pushed(&fake),
                vec![
                    json!({ "registration_id": reg(), "kind": "ApprovalRequired", "link": link, "machine": "Desk" })
                ]
            );
            due(&mut app).await;
            assert!(pushed(&fake).is_empty(), "pushed twice");
            fake.event(Event::Down).await;
            settle(&mut app).await;
            let _b = queue_permission(&mut app, "call-2", ONCE, 10, None);
            due(&mut app).await;
            assert!(pushed(&fake).is_empty(), "a push without a ready link");
            // The phone is away: no tunnel and no new registration, and the approval still reaches it.
            fake.event(Event::Ready(ME)).await;
            settle(&mut app).await;
            let got = pushed(&fake);
            assert_eq!(got.len(), 1, "{got:?}");
            assert_eq!(got[0]["kind"], "ApprovalRequired");
        }

        #[tokio::test]
        async fn a_removed_phone_session_gets_no_push() {
            let (_home, fake, mut app, _phone) = registered().await;
            fake.end
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .blocked
                .send_replace(vec![[3; 32]]);
            let _a = queue_permission(&mut app, "call-1", ONCE, 10, None);
            due(&mut app).await;
            assert!(pushed(&fake).is_empty());
        }

        #[tokio::test]
        async fn a_visible_phone_holds_pushes_until_it_hides() {
            let (_home, fake, mut app, mut phone) = registered().await;
            phone
                .ask(&fake, &mut app, br#"{"op":"presence","foreground":true}"#)
                .await;
            let _a = queue_permission(&mut app, "call-1", ONCE, 10, None);
            due(&mut app).await;
            assert!(pushed(&fake).is_empty(), "pushed to a phone in use");
            phone
                .ask(&fake, &mut app, br#"{"op":"presence","foreground":false}"#)
                .await;
            remote::on_wake(&mut app, remote::Wake::PushTick);
            settle(&mut app).await;
            assert_eq!(pushed(&fake).len(), 1);
        }

        /// The hook in the ACP permission handler, outside the terminal's once-per-queue guard: the second request of
        /// a queue, which rings no bell, is pushed too.
        #[tokio::test]
        async fn every_approval_the_agent_asks_for_is_pushed_through_the_handler() {
            let (_home, fake, mut app, _phone) = registered().await;
            for call in ["call-1", "call-2"] {
                let (response_tx, _response) = tokio::sync::oneshot::channel();
                let request = acp::RequestPermissionRequest::new(
                    acp::SessionId::new(Arc::from(SESSION)),
                    acp::ToolCallUpdate::new(
                        acp::ToolCallId::new(Arc::from(call)),
                        acp::ToolCallUpdateFields::new(),
                    ),
                    vec![acp::PermissionOption::new(
                        acp::PermissionOptionId::new(Arc::from("allow-once")),
                        "Allow",
                        acp::PermissionOptionKind::AllowOnce,
                    )],
                );
                crate::app::acp_handler::handle(
                    fuigo_acp_lib::AcpClientMessage::RequestPermission(fuigo_acp_lib::AcpArgs {
                        request,
                        response_tx,
                    }),
                    &mut app,
                );
                settle(&mut app).await;
                let got = pushed(&fake);
                assert_eq!(got.len(), 1, "{call}: {got:?}");
                assert_eq!(got[0]["kind"], "ApprovalRequired");
            }
        }

        /// A key pressed in the terminal holds the push.
        #[tokio::test]
        async fn a_key_in_the_terminal_holds_pushes() {
            let (_home, fake, mut app, _phone) = registered().await;
            app.handle_input(&key(KeyCode::Char('a'), KeyEventKind::Press));
            let _a = queue_permission(&mut app, "call-1", ONCE, 10, None);
            due(&mut app).await;
            assert!(pushed(&fake).is_empty());
        }

        /// The end of a turn of 2 minutes or more is pushed; a shorter one is not.
        /// The turn of the first agent, started `minutes` ago, ends.
        fn long_turn_ends(app: &mut AppView, minutes: u64) {
            let agent = agent0(app);
            agent.session.state = AgentState::TurnRunning;
            agent.turn_started_at = Some(Instant::now() - Duration::from_secs(60 * minutes));
            agent.turn_start_ms =
                Some(chrono::Utc::now().timestamp_millis() - 60_000 * minutes as i64);
            dispatch(
                Action::TaskComplete(TaskResult::PromptResponse {
                    agent_id: AgentId(0),
                    result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
                    http_status: None,
                    verdicts: None,
                    prompt_id: None,
                }),
                app,
            );
        }

        #[tokio::test]
        async fn a_turn_of_two_minutes_or_more_is_pushed_when_it_ends() {
            let (_home, fake, mut app, _phone) = registered().await;
            for (minutes, expected) in [(1_u64, 0_usize), (3, 1)] {
                long_turn_ends(&mut app, minutes);
                settle(&mut app).await;
                let got = pushed(&fake);
                assert_eq!(got.len(), expected, "{minutes} min: {got:?}");
                assert!(got.iter().all(|push| push["kind"] == "TurnComplete"));
            }
        }

        /// Who may get a push (W-REMOTE 3.5): nobody once signed out, once the login generation changed, or once the
        /// pairing stops qualifying (a raised pairing mark, as after Unpair all phones).
        async fn nothing_is_pushed_after(case: &str) {
            let (home, fake, mut app, _phone) = registered().await;
            retire(case, home.path(), &fake);
            let _a = queue_permission(&mut app, "call-1", ONCE, 10, None);
            due(&mut app).await;
            assert!(pushed(&fake).is_empty(), "{case}");
        }

        /// After a new login on the computer the earlier login's registration gets no push (W-REMOTE 3.5). The phone's
        /// next presence beat is told so by an ack of `push_unregister`, so it can opt in afresh; the row stays until
        /// the phone's own unregister clears it.
        #[tokio::test]
        async fn a_registration_of_an_earlier_login_is_reported_retired_on_the_next_beat() {
            let (home, fake, mut app, mut phone) = registered().await;
            let beat = json!({ "op": "presence", "foreground": true });
            let retired =
                vec![json!({ "op": "ack", "registration_id": reg(), "action": "push_unregister" })];
            assert!(
                reply(&fake, &mut app, &mut phone, beat.clone())
                    .await
                    .is_empty(),
                "a current registration was reported retired"
            );
            fake.login.generation.store(1, Ordering::SeqCst);
            assert_eq!(reply(&fake, &mut app, &mut phone, beat).await, retired);
            assert!(saved(home.path()).is_some());
            let mine = json!({ "op": "push_unregister", "registration_id": reg() });
            assert_eq!(reply(&fake, &mut app, &mut phone, mine).await, retired);
            assert!(saved(home.path()).is_none());
        }

        fn retire(case: &str, home: &Path, fake: &Fake) {
            match case {
                "signed out" => fake.login.live.store(false, Ordering::SeqCst),
                "new login" => fake.login.generation.store(1, Ordering::SeqCst),
                "unpaired" => {
                    let marks = home
                        .join(fuigo_config::REMOTE_PAIRING_DIR)
                        .join("pairing_marks.json");
                    std::fs::write(&marks, format!(r#"{{"{SUB}":"2"}}"#)).unwrap();
                }
                "removed" => {
                    fake.end
                        .lock()
                        .unwrap()
                        .as_ref()
                        .unwrap()
                        .blocked
                        .send_replace(vec![[3; 32]]);
                }
                _ => {}
            }
        }

        /// A send already started checks the retirement rules again right before it leaves (W-REMOTE 3.5): a logout,
        /// new login, Unpair or removed phone session landing between the check and the send stops it.
        #[tokio::test]
        async fn a_started_send_checks_retirement_again_before_it_leaves() {
            for (case, expected) in [
                ("kept", 1),
                ("signed out", 0),
                ("new login", 0),
                ("unpaired", 0),
                ("removed", 0),
            ] {
                let (home, fake, mut app, _phone) = registered().await;
                let _a = queue_permission(&mut app, "call-1", ONCE, 10, None);
                remote::on_wake(&mut app, remote::Wake::PushDue);
                retire(case, home.path(), &fake);
                settle(&mut app).await;
                assert_eq!(pushed(&fake).len(), expected, "{case}");
            }
        }

        /// A long turn that ends while the link is down goes out once it is ready again (W-REMOTE 3.5 "Continuity").
        #[tokio::test]
        async fn a_long_turn_that_ends_while_the_link_is_down_goes_out_when_it_returns() {
            let (_home, fake, mut app, _phone) = registered().await;
            fake.event(Event::Down).await;
            settle(&mut app).await;
            long_turn_ends(&mut app, 3);
            settle(&mut app).await;
            assert!(pushed(&fake).is_empty(), "a push without a ready link");
            fake.event(Event::Ready(ME)).await;
            settle(&mut app).await;
            let got = pushed(&fake);
            assert_eq!(got.len(), 1, "{got:?}");
            assert_eq!(got[0]["kind"], "TurnComplete");
        }

        /// `remote.push` and `remote.push_preview` changed while Remote runs take effect at the next push.
        #[tokio::test]
        async fn push_settings_changed_while_remote_runs_apply_at_the_next_push() {
            let (_home, fake, mut app, _phone) = registered().await;
            *fake.push_config.lock().unwrap() = Some((PushMode::NeedsInputAndDone, false));
            let _a = queue_permission(&mut app, "call-1", ONCE, 10, None);
            due(&mut app).await;
            let got = pushed(&fake);
            assert_eq!(got.len(), 1, "{got:?}");
            assert!(
                got[0].get("machine").is_none() && got[0].get("title").is_none(),
                "a preview after push_preview = false: {got:?}"
            );
            *fake.push_config.lock().unwrap() = Some((PushMode::Off, false));
            let _b = queue_permission(&mut app, "call-2", ONCE, 10, None);
            due(&mut app).await;
            assert!(pushed(&fake).is_empty(), "a push after push = off");
        }

        /// Review M1: a config read that fails (a typo, a half-written file) keeps the last good push settings; it never
        /// turns push or previews back on.
        #[tokio::test]
        async fn a_config_that_fails_to_read_keeps_the_last_push_settings() {
            let (_home, fake, mut app, _phone) = registered().await;
            *fake.push_config.lock().unwrap() = Some((PushMode::Off, false));
            let _a = queue_permission(&mut app, "call-1", ONCE, 10, None);
            due(&mut app).await;
            assert!(pushed(&fake).is_empty(), "a push after push = off");
            *fake.push_config.lock().unwrap() = None;
            let _b = queue_permission(&mut app, "call-2", ONCE, 10, None);
            due(&mut app).await;
            assert!(pushed(&fake).is_empty(), "a broken config turned push on");
            *fake.push_config.lock().unwrap() = Some((PushMode::NeedsInput, false));
            due(&mut app).await;
            assert_eq!(pushed(&fake).len(), 2);
            *fake.push_config.lock().unwrap() = None;
            let _c = queue_permission(&mut app, "call-3", ONCE, 10, None);
            due(&mut app).await;
            let got = pushed(&fake);
            assert_eq!(got.len(), 1, "{got:?}");
            assert!(
                got[0].get("machine").is_none() && got[0].get("title").is_none(),
                "a broken config turned previews on: {got:?}"
            );
        }

        /// Review M1: with no good read since Remote started, push and previews are off until one.
        #[tokio::test]
        async fn push_is_off_until_the_config_reads_when_the_first_read_fails() {
            let (home, _) = paired_home();
            let fake = install(home.path(), true, true);
            *fake.push_config.lock().unwrap() = None;
            let mut app = test_app_with_agent();
            crate::phone::remote::at_start(&mut app);
            fake.event(Event::Ready(ME)).await;
            settle(&mut app).await;
            let host_public = StaticKey::read(home.path()).unwrap().public();
            let mut phone = Phone::connect(&fake, &mut app, &host_public).await;
            assert_eq!(
                reply(&fake, &mut app, &mut phone, registration(ENDPOINT)).await,
                vec![json!({ "op": "ack", "registration_id": reg(), "action": "push_register" })]
            );
            let _a = queue_permission(&mut app, "call-1", ONCE, 10, None);
            due(&mut app).await;
            assert!(pushed(&fake).is_empty(), "a push before any good read");
            *fake.push_config.lock().unwrap() = Some((PushMode::NeedsInput, true));
            due(&mut app).await;
            assert_eq!(pushed(&fake).len(), 1);
        }

        /// Review M1: what counts as a failed read of `config.toml`; no `[remote]` table is the defaults.
        #[test]
        fn push_settings_of_a_broken_config_are_none() {
            use crate::phone::remote::push_settings_from;
            let parse = |text: &str| push_settings_from(Ok(toml::from_str(text).unwrap()));
            assert!(push_settings_from(Err(std::io::Error::other("syntax"))).is_none());
            assert!(parse("[remote]\npush = \"of\"\n").is_none());
            assert!(parse("remote = 1\n").is_none());
            assert!(
                parse("[remote]\npush = \"off\"\npush_preview = false\n")
                    == Some((PushMode::Off, false))
            );
            assert!(parse("") == Some((PushMode::NeedsInputAndDone, true)));
        }

        /// Queued completions go with `/remote off`: they never go out after `/remote on`.
        #[tokio::test]
        async fn remote_off_clears_the_queued_completions() {
            let (_home, fake, mut app, _phone) = registered().await;
            fake.event(Event::Down).await;
            settle(&mut app).await;
            long_turn_ends(&mut app, 3);
            settle(&mut app).await;
            assert_eq!(app.phone.queued(), 1);
            remote(&mut app, "off");
            assert_eq!(app.phone.queued(), 0, "kept past /remote off");
            remote(&mut app, "on");
            fake.event(Event::Ready(ME)).await;
            settle(&mut app).await;
            assert!(
                pushed(&fake).is_empty(),
                "a completion from before /remote off"
            );
        }

        /// Review round 3 M1: a completion of the earlier login still retrying in the push queue never reaches the new
        /// login's registration, even when a turn ending under the new login is recorded before the link is ready.
        #[tokio::test]
        async fn a_retrying_completion_of_the_earlier_login_never_reaches_the_new_one() {
            let (home, fake, mut app, _phone) = registered().await;
            fake.push_answers.lock().unwrap().push_back(Sent::Failed);
            long_turn_ends(&mut app, 3);
            settle(&mut app).await;
            assert_eq!(
                pushed(&fake).len(),
                1,
                "the first login's completion was tried"
            );
            fake.event(Event::Down).await;
            settle(&mut app).await;
            // A new login with its own registration on the same phone.
            fake.login.generation.store(1, Ordering::SeqCst);
            let mut current = saved(home.path()).unwrap();
            current.login_generation = 1;
            current.registration_id = b64(&[6; 16]);
            DeviceStore::new(home.path())
                .register_push(&key_id(&phone_key().public()), current)
                .unwrap();
            long_turn_ends(&mut app, 3);
            settle(&mut app).await;
            fake.event(Event::Ready(ME)).await;
            settle(&mut app).await;
            let got = pushed(&fake);
            assert_eq!(
                got.len(),
                1,
                "a completion of the earlier login went out: {got:?}"
            );
            assert_eq!(got[0]["registration_id"], b64(&[6; 16]));
        }

        /// Completions queued under one login never reach the phones of the next (an account switch, a logout and a new
        /// login).
        #[tokio::test]
        async fn queued_completions_of_another_login_never_go_out() {
            for case in ["new login", "signed out"] {
                let (home, fake, mut app, _phone) = registered().await;
                fake.event(Event::Down).await;
                settle(&mut app).await;
                long_turn_ends(&mut app, 3);
                settle(&mut app).await;
                if case == "signed out" {
                    fake.login.signed_in.store(false, Ordering::SeqCst);
                    fake.event(Event::Ready(ME)).await;
                    settle(&mut app).await;
                    fake.event(Event::Down).await;
                    settle(&mut app).await;
                    fake.login.signed_in.store(true, Ordering::SeqCst);
                }
                // The new login's own registration on the same phone.
                fake.login.generation.store(1, Ordering::SeqCst);
                let mut current = saved(home.path()).unwrap();
                current.login_generation = 1;
                DeviceStore::new(home.path())
                    .register_push(&key_id(&phone_key().public()), current)
                    .unwrap();
                fake.event(Event::Ready(ME)).await;
                settle(&mut app).await;
                assert!(pushed(&fake).is_empty(), "{case}");
                // The new login's own completions do go.
                long_turn_ends(&mut app, 3);
                settle(&mut app).await;
                assert_eq!(pushed(&fake).len(), 1, "{case}");
            }
        }

        #[tokio::test]
        async fn no_push_once_signed_out() {
            nothing_is_pushed_after("signed out").await;
        }

        #[tokio::test]
        async fn no_push_to_a_registration_of_an_earlier_login() {
            nothing_is_pushed_after("new login").await;
        }

        #[tokio::test]
        async fn no_push_to_a_pairing_that_no_longer_qualifies() {
            nothing_is_pushed_after("unpaired").await;
        }

        /// A phone session the relay removed stops its own registration only; another phone's still gets the push.
        #[tokio::test]
        async fn a_removed_session_stops_only_its_own_registration() {
            let (home, fake, mut app, _phone) = registered().await;
            let tablet = pair_another(home.path());
            let mut other = saved(home.path()).unwrap();
            other.session_hash = b64(&[8; 32]);
            other.registration_id = b64(&[6; 16]);
            DeviceStore::new(home.path())
                .register_push(&key_id(&tablet.public()), other)
                .unwrap();
            fake.end
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .blocked
                .send_replace(vec![[3; 32]]);
            let _a = queue_permission(&mut app, "call-1", ONCE, 10, None);
            due(&mut app).await;
            let got = pushed(&fake);
            assert_eq!(got.len(), 1, "{got:?}");
            assert_eq!(got[0]["registration_id"], b64(&[6; 16]));
        }

        /// A background task or monitor (`fuigo/task_completed`) that ran 2 minutes or more is pushed once when it ends,
        /// by task id; a shorter one or one the user stopped is not.
        #[tokio::test]
        async fn a_background_task_of_two_minutes_or_more_is_pushed_when_it_ends() {
            use fuigo_shell::extensions::notification::{SessionNotification, SessionUpdate};
            let (_home, fake, mut app, _phone) = registered().await;
            let ended = |task: &str, minutes: u64, killed: bool| {
                let now = std::time::SystemTime::now();
                let notif = SessionNotification {
                    session_id: acp::SessionId::new(SESSION),
                    update: SessionUpdate::TaskCompleted {
                        task_snapshot: fuigo_tools::types::TaskSnapshot {
                            task_id: task.into(),
                            command: "cargo build".into(),
                            display_command: None,
                            cwd: "/tmp".into(),
                            start_time: now - Duration::from_secs(60 * minutes),
                            end_time: Some(now),
                            output: String::new(),
                            output_file: "/tmp/out.log".into(),
                            truncated: false,
                            exit_code: Some(0),
                            signal: None,
                            completed: true,
                            kind: Default::default(),
                            block_waited: false,
                            explicitly_killed: killed,
                            kill_result_delivered: false,
                            owner_session_id: None,
                            description: None,
                            is_backgrounded: false,
                            output_total_bytes: 0,
                        },
                        will_wake: false,
                    },
                    meta: None,
                };
                let raw = serde_json::value::to_raw_value(&notif).unwrap();
                acp::ExtNotification::new("fuigo/task_completed", Arc::from(raw))
            };
            for (task, minutes, killed, expected) in [
                ("t1", 1, false, 0_usize),
                ("t2", 3, true, 0),
                ("t3", 3, false, 1),
                ("t3", 3, false, 0),
            ] {
                let (response_tx, _response) = tokio::sync::oneshot::channel();
                crate::app::acp_handler::handle(
                    fuigo_acp_lib::AcpClientMessage::ExtNotification(fuigo_acp_lib::AcpArgs {
                        request: ended(task, minutes, killed),
                        response_tx,
                    }),
                    &mut app,
                );
                settle(&mut app).await;
                let got = pushed(&fake);
                assert_eq!(
                    got.len(),
                    expected,
                    "{task} {minutes} min killed={killed}: {got:?}"
                );
                assert!(got.iter().all(|push| push["kind"] == "TaskComplete"));
            }
        }

        #[tokio::test]
        async fn a_subscription_the_push_service_ended_leaves_the_store() {
            let (home, fake, mut app, _phone) = registered().await;
            fake.push_answers.lock().unwrap().push_back(Sent::Gone);
            let _a = queue_permission(&mut app, "call-1", ONCE, 10, None);
            due(&mut app).await;
            assert_eq!(pushed(&fake).len(), 1);
            for _ in 0..50 {
                if saved(home.path()).is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(saved(home.path()).is_none());
            let _b = queue_permission(&mut app, "call-2", ONCE, 10, None);
            due(&mut app).await;
            assert!(pushed(&fake).is_empty());
        }
    }
}
