//! R-304 at the PROCESS boundary: `permission.deny` in the `FUIGO_CONFIG` overlay forbids a tool in an always-approve
//! session, for the main agent and a subagent, before any request leaves, also while a shared leader runs; an `allow`
//! there allows nothing; and what the overlay loses is named in one note over ACP, on headless stderr and in
//! `fuigo inspect`.

#![cfg(unix)]

use std::process::Stdio;
use std::time::Duration;

use fuigo_test_support::{
    InferenceEndpoint, InferenceExpectation, InferenceRequestMatcher, LeaderFixture,
    MockInferenceServer, ScriptedResponse, TestSandbox, git_workdir, leader::leader_log,
    run_headless_in_sandbox_borrowed_with_env, spawn_counting_server, sse,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

const DENIED: &str = "Tool `image_gen` was not executed: Denied by permission policy";
const DONE: Option<(&str, &str, Value)> = None;

fn pager_binary() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("PAGER_BINARY") {
        return std::path::absolute(&p)
            .unwrap_or_else(|e| panic!("failed to absolutize PAGER_BINARY {p}: {e}"));
    }
    option_env!("CARGO_BIN_EXE_fuigo-pager")
        .map(std::path::PathBuf::from)
        .expect("PAGER_BINARY is unset and this build is not `cargo test`")
}

fn image_call(id: &str) -> Option<(&str, &str, Value)> {
    Some((id, "image_gen", json!({ "prompt": "a cat" })))
}

/// Script the model's replies, in order, on both wire backends (the resolved model picks one): a tool call as (call id,
/// tool, arguments), or the text "done".
fn script(
    server: &MockInferenceServer,
    replies: Vec<Option<(&str, &str, Value)>>,
) -> Vec<InferenceExpectation> {
    let mut all = Vec::new();
    for reply in replies {
        let (responses, chat) = match reply {
            Some((id, tool, args)) => {
                let args = args.to_string();
                (
                    sse::responses_api_reasoning_then_tool_call_events("", id, tool, &args, "m"),
                    sse::chat_completions_reasoning_then_tool_call_events("", id, tool, &args, "m"),
                )
            }
            None => (
                sse::responses_api_script_exact("done", "m"),
                sse::chat_completion_script_exact("done", "m"),
            ),
        };
        for (endpoint, events) in [
            (InferenceEndpoint::Responses, responses),
            (InferenceEndpoint::ChatCompletions, chat),
        ] {
            all.push(server.expect_response(
                format!("scripted reply {}", all.len()),
                InferenceRequestMatcher::foreground(endpoint),
                ScriptedResponse::sse(events),
            ));
        }
    }
    all
}

struct Seen {
    /// Every line the agent sent to the client.
    lines: String,
    /// The bodies the model received.
    model: Vec<String>,
    /// The number of requests the image API received.
    images: usize,
    /// Whether the running leader saw this session.
    in_leader: bool,
}

/// One session over ACP stdio with `overlay` as `FUIGO_CONFIG` and one prompt; every permission request is refused.
/// With `leader`, `[cli] use_leader` is on and a leader without the overlay is already running.
async fn session(
    overlay: &str,
    yolo: bool,
    leader: bool,
    replies: Vec<Option<(&str, &str, Value)>>,
) -> Seen {
    let server = MockInferenceServer::start().await.expect("mock server");
    server.preset_allow_access();
    let _script = script(&server, replies);
    let (image_api, _, image_heads) = spawn_counting_server().await;
    let sandbox = TestSandbox::builder().mock_url(server.url()).build();
    let work = git_workdir();
    let running = if leader {
        std::fs::write(
            sandbox.fuigo_home().join("config.toml"),
            "[cli]\nuse_leader = true\n",
        )
        .expect("write config.toml");
        let binary = pager_binary();
        let fixture =
            LeaderFixture::start_with_binary(&binary, &server, work.workspace(), &sandbox).await;
        Some(fixture.expect("start the leader"))
    } else {
        None
    };
    let mut cmd = tokio::process::Command::new(pager_binary());
    sandbox.apply_to_tokio_command(&mut cmd);
    cmd.args(["agent", "stdio"])
        .env("FUIGO_CONFIG", overlay)
        .env("FUIGO_API_BASE_URL", image_api)
        .env(
            "FUIGO_LEADER_SOCKET",
            sandbox.fuigo_home().join("leader.sock"),
        )
        .current_dir(work.workspace())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    let scope = fuigo_tty_utils::ProcessScope::new();
    let (mut child, _group) = scope.spawn(cmd).expect("spawn fuigo agent stdio");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut out = BufReader::new(child.stdout.take().expect("stdout")).lines();
    let mut lines = String::new();
    let mut session = Value::Null;
    for (id, method) in [
        "initialize",
        "authenticate",
        "session/new",
        "session/prompt",
    ]
    .into_iter()
    .enumerate()
    {
        let params = match method {
            "initialize" => json!({ "protocolVersion": 1, "clientCapabilities": {} }),
            "authenticate" => json!({ "methodId": "fuigo.api_key", "_meta": { "headless": true } }),
            "session/new" => {
                json!({ "cwd": work.workspace(), "mcpServers": [], "_meta": { "yoloMode": yolo } })
            }
            _ => json!({ "sessionId": session, "prompt": [{ "type": "text", "text": "go" }] }),
        };
        let call = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        stdin
            .write_all(format!("{call}\n").as_bytes())
            .await
            .expect("write to the agent");
        let reply = tokio::time::timeout(Duration::from_secs(90), async {
            loop {
                let line = out
                    .next_line()
                    .await
                    .expect("read from the agent")
                    .expect("the agent closed stdout");
                lines.push_str(&line);
                lines.push('\n');
                let message: Value = serde_json::from_str(&line).expect("json line");
                if message.get("method").is_none() && message["id"] == json!(id) {
                    break message;
                }
                if message["method"] == "session/request_permission" {
                    let no = json!({
                        "jsonrpc": "2.0",
                        "id": message["id"],
                        "result": { "outcome": { "outcome": "cancelled" } },
                    });
                    stdin
                        .write_all(format!("{no}\n").as_bytes())
                        .await
                        .expect("answer the agent");
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{method} got no reply\n{}", server.request_log_summary()));
        assert!(reply.get("error").is_none(), "{method}: {reply}");
        if method == "session/new" {
            session = reply["result"]["sessionId"].clone();
        }
    }
    let in_leader = leader_log(sandbox.home()).contains(session.as_str().expect("a session id"));
    if let Some(running) = running {
        let _ = child.kill().await;
        running.close().await.expect("stop the leader");
    }
    let images = image_heads
        .lock()
        .unwrap()
        .iter()
        .filter(|head| head.contains("/images/generations"))
        .count();
    Seen {
        lines,
        model: server
            .request_bodies()
            .iter()
            .map(Value::to_string)
            .collect(),
        images,
        in_leader,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_overlay_deny_holds_in_always_approve_for_the_agent_and_its_subagent() {
    let spawn = json!({
        "description": "probe",
        "prompt": "Make the image.",
        "subagent_type": "general-purpose",
    });
    let seen = session(
        r#"{"permission":{"deny":["image_gen"]}}"#,
        true,
        false,
        vec![
            image_call("call_main"),
            Some(("call_spawn", "spawn_subagent", spawn)),
            image_call("call_child"),
            DONE,
            DONE,
        ],
    )
    .await;
    assert_eq!(seen.images, 0, "a denied call reached the image API");
    let refused = |id: &str, not: &str| {
        seen.model
            .iter()
            .any(|b| b.contains(id) && b.contains(DENIED) && !b.contains(not))
    };
    assert!(
        refused("call_main", "call_child"),
        "the main agent: {:#?}",
        seen.model
    );
    assert!(
        refused("call_child", "call_main"),
        "the subagent: {:#?}",
        seen.model
    );
    assert!(!seen.lines.contains("session/request_permission"));
    assert!(
        !seen.lines.contains("FUIGO_CONFIG"),
        "nothing was lost, so nothing is said: {}",
        seen.lines
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_overlay_deny_keeps_the_session_out_of_a_running_leader() {
    let calls = || vec![image_call("call_main"), DONE];
    let shared = session("", true, true, calls()).await;
    assert!(
        shared.in_leader,
        "control: without a deny this session must run in the leader, or the rest proves nothing"
    );
    assert!(!shared.model.iter().any(|b| b.contains(DENIED)));
    let seen = session(
        r#"{"permission":{"deny":["image_gen"]}}"#,
        true,
        true,
        calls(),
    )
    .await;
    assert!(
        seen.model.iter().any(|b| b.contains(DENIED)),
        "{:#?}",
        seen.model
    );
    assert!(!seen.in_leader);
    assert_eq!(seen.images, 0);
}

#[tokio::test]
async fn inspect_sorts_losses_from_both_overlays_when_inline_wins() {
    let sandbox = git_workdir();
    let path = sandbox.workspace().join("overlay.toml");
    std::fs::write(&path, "[permission]\nallow = ['a-secret']\n").unwrap();
    let inline = r#"{"session":{"title_policy":"host"},"models":{"prompt_cache_key":true},"skills":{"paths":["a-secret"]},"permission":{"deny":[7]}}"#;
    let env = [
        ("FUIGO_CONFIG", inline),
        ("FUIGO_CONFIG_PATH", path.to_str().unwrap()),
    ];
    let mut cmd = tokio::process::Command::new(pager_binary());
    cmd.arg("inspect").current_dir(sandbox.workspace());
    let result = run_headless_in_sandbox_borrowed_with_env(cmd, &sandbox, &env).await;
    assert!(result.status.success());
    assert!(result.stdout.contains(
        "sections: models, session; Config overlay: ignored FUIGO_CONFIG permission.deny[0], \
         FUIGO_CONFIG skills.paths, FUIGO_CONFIG_PATH permission.allow (not allowed"
    ));
    assert!(!result.stdout.contains("a-secret"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_overlay_allow_allows_nothing_and_every_loss_is_named() {
    let overlay = r#"{"permission":{"allow":["image_gen","a-secret"],"deny":["Foo(a-secret)"]}}"#;
    let note = "Config overlay: ignored FUIGO_CONFIG permission.allow, FUIGO_CONFIG permission.deny[0] (not allowed";
    let named = |what: &str, text: &str| {
        assert_eq!(text.matches(note).count(), 1, "{what}\n{text}");
        assert!(!text.contains("a-secret"), "{what}\n{text}");
    };
    let seen = session(overlay, false, false, vec![image_call("call_main"), DONE]).await;
    assert_eq!(seen.images, 0);
    assert!(
        seen.lines.contains("session/request_permission"),
        "the call must still ask: {}",
        seen.lines
    );
    named("acp", &seen.lines);

    let server = MockInferenceServer::start().await.expect("mock server");
    server.preset_allow_access();
    let _script = script(&server, vec![DONE]);
    let sandbox = TestSandbox::builder().mock_url(server.url()).build();
    let work = git_workdir();
    let env = [("FUIGO_CONFIG", overlay)];
    let run = async |args: &[&str]| {
        let mut cmd = tokio::process::Command::new(pager_binary());
        cmd.args(args).current_dir(work.workspace());
        run_headless_in_sandbox_borrowed_with_env(cmd, &sandbox, &env).await
    };
    named("headless", &run(&["-p", "hi", "--trust"]).await.stderr);
    named("inspect", &run(&["inspect"]).await.stdout);

    // What needs a leader says why there is none, and an overridden `--leader` is not silent.
    let why =
        "because FUIGO_CONFIG carries permission.deny rules, which a shared leader would not apply";
    for (args, start) in [
        (
            &["workspace", "start"][..],
            "requires leader mode, which is off ",
        ),
        (
            &["workspace", "resume"],
            "requires leader mode, which is off ",
        ),
        (&["agent", "--leader", "stdio"], "--leader is ignored "),
    ] {
        let stderr = run(args).await.stderr;
        let text = format!("{start}{why}");
        assert_eq!(stderr.matches(&text).count(), 1, "{args:?}\n{stderr}");
    }
}
