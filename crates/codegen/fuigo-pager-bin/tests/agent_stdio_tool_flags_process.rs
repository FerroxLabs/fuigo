//! `fuigo --disallowed-tools X agent stdio` at the PROCESS boundary: the flag was accepted and did nothing. It removes
//! the tool from the model request, together with what `[toolset] disabled` in `FUIGO_CONFIG` removes (R-235).

use std::process::Stdio;
use std::time::Duration;

use fuigo_test_support::{MockInferenceServer, MockModelEntry, TestSandbox, git_workdir};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

fn pager_binary() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("PAGER_BINARY") {
        return std::path::absolute(&p)
            .unwrap_or_else(|e| panic!("failed to absolutize PAGER_BINARY {p}: {e}"));
    }
    option_env!("CARGO_BIN_EXE_fuigo-pager")
        .map(std::path::PathBuf::from)
        .expect("PAGER_BINARY is unset and this build is not `cargo test`")
}

/// The tool names of the first model request of one turn over ACP stdio.
async fn offered(flags: &[&str], overlay: &str) -> Vec<String> {
    let server = MockInferenceServer::start().await.expect("mock server");
    let (_, body) = first_turn(&server, flags, overlay).await;
    tool_names(&body)
}

fn tool_names(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["function"]["name"].as_str().or(t["name"].as_str()))
        .map(str::to_owned)
        .collect()
}

async fn first_turn(server: &MockInferenceServer, flags: &[&str], overlay: &str) -> (Value, Value) {
    first_turn_with(server, flags, &[("FUIGO_CONFIG", overlay)], "").await
}

async fn first_turn_with(
    server: &MockInferenceServer,
    flags: &[&str],
    env: &[(&str, &str)],
    requirements: &str,
) -> (Value, Value) {
    server.preset_allow_access();
    let sandbox = TestSandbox::builder().mock_url(server.url()).build();
    if !requirements.is_empty() {
        std::fs::write(sandbox.fuigo_home().join("requirements.toml"), requirements)
            .expect("write the requirements file");
    }
    let work = git_workdir();
    let mut cmd = tokio::process::Command::new(pager_binary());
    sandbox.apply_to_tokio_command(&mut cmd);
    cmd.args(flags)
        .args(["agent", "--no-leader", "stdio"])
        .envs(env.iter().copied())
        .current_dir(work.workspace())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    #[allow(
        clippy::disallowed_methods,
        reason = "kill_on_drop: the child dies with this function, which reads its answers and returns"
    )]
    let mut child = cmd.spawn().expect("spawn fuigo agent stdio");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();

    let mut session = Value::Null;
    let mut mode = Value::Null;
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
            "session/new" => json!({ "cwd": work.workspace(), "mcpServers": [] }),
            _ => json!({ "sessionId": session, "prompt": [{ "type": "text", "text": "hello" }] }),
        };
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .expect("write to the agent");
        let reply = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let line = lines
                    .next_line()
                    .await
                    .expect("read from the agent")
                    .expect("the agent closed stdout");
                let message: Value = serde_json::from_str(&line).expect("json line");
                if message["id"] == json!(id) && message.get("method").is_none() {
                    break message;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{method} got no reply"));
        assert!(reply.get("error").is_none(), "{method}: {reply}");
        if method == "session/new" {
            session = reply["result"]["sessionId"].clone();
            mode = reply["result"]["modes"]["currentModeId"].clone();
        }
    }
    let body = server
        .requests()
        .into_iter()
        .filter(|r| r.header("x-fuigo-turn-idx").is_some())
        .find_map(|r| r.body)
        .unwrap_or_else(|| panic!("no model request: {}", server.request_log_summary()));
    (mode, body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_stdio_refuses_unsupported_permission_modes_instead_of_starting_default() {
    let server = MockInferenceServer::start().await.unwrap();
    let (mode, _) = first_turn(&server, &["--permission-mode", "default"], "").await;
    assert_eq!(mode, "default");

    let work = git_workdir();
    for mode in ["plan", "acceptEdits", "dontAsk"] {
        let sandbox = TestSandbox::builder().mock_url(server.url()).build();
        let mut cmd = tokio::process::Command::new(pager_binary());
        cmd.args(["--permission-mode", mode, "agent", "stdio"])
            .current_dir(work.workspace());
        let result = fuigo_test_support::run_headless_in_sandbox(cmd, sandbox).await;
        assert!(!result.timed_out && !result.status.success(), "{mode}");
        assert!(result.stdout.is_empty());
        assert!(result.stderr.contains(&format!("--permission-mode {mode}")));
        assert!(result.stderr.contains("agent stdio"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_stdio_uses_a_model_selected_before_agent() {
    let server = MockInferenceServer::start().await.unwrap();
    server.set_models(["flux-auto", "chosen"].map(MockModelEntry::new).to_vec());
    let (_, body) = first_turn(&server, &["-m", "chosen"], "").await;
    assert_eq!(body["model"], "chosen");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_stdio_combines_repeated_tool_exclusions() {
    let left = offered(
        &[
            "--disallowed-tools",
            "grep",
            "--disallowed-tools",
            "todo_write",
        ],
        "",
    )
    .await;
    assert!(left.iter().any(|name| name == "read_file"));
    assert!(
        !left
            .iter()
            .any(|name| name == "grep" || name == "todo_write")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tool_flags_and_the_config_list_both_apply_to_agent_stdio() {
    let all = offered(&[], "").await;
    for name in ["grep", "todo_write", "read_file"] {
        assert!(all.iter().any(|n| n == name), "{name}: {all:?}");
    }
    let left = offered(
        &["--disallowed-tools", "grep"],
        r#"{"toolset":{"disabled":["todo_write"]}}"#,
    )
    .await;
    let expected: Vec<String> = all
        .iter()
        .filter(|n| *n != "grep" && *n != "todo_write")
        .cloned()
        .collect();
    assert_eq!(left, expected);
    let only = offered(&["--tools", "read_file,grep"], "").await;
    assert_eq!(only, ["read_file", "grep"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round2_allowlist_with_scheduler_list_starts_agent_stdio() {
    let only = offered(&["--tools", "read_file,scheduler_list"], "").await;
    assert_eq!(only, ["read_file"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round3_read_file_and_its_editor_leave_agent_stdio() {
    let all = offered(&[], "").await;
    for name in ["read_file", "search_replace"] {
        assert!(all.iter().any(|n| n == name), "baseline: {all:?}");
    }
    for config_disabled in [false, true] {
        let left = if config_disabled {
            offered(&[], r#"{"toolset":{"disabled":["read_file"]}}"#).await
        } else {
            offered(&["--disallowed-tools", "read_file"], "").await
        };
        let expected: Vec<_> = all
            .iter()
            .filter(|n| *n != "read_file" && *n != "search_replace")
            .cloned()
            .collect();
        // R2 restores read_file for search_replace in both cases.
        assert_eq!(left, expected);
    }
}

/// A requirements pin holds against the environment in a real `agent stdio` process, not only in the resolver.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_stdio_keeps_a_pinned_switch_off_against_the_environment() {
    const TOOLS: [&str; 3] = ["send_message", "spawn_subagent", "memory_search"];
    let env = [
        ("FUIGO_PEER_MESSAGING", "1"),
        ("FUIGO_SUBAGENTS", "1"),
        ("FUIGO_MEMORY", "1"),
    ];
    let pins = "[features]\npeer_messaging = false\n[subagents]\nenabled = false\n[memory]\nenabled = false\n";
    for (requirements, expected) in [("", &TOOLS[..]), (pins, &[])] {
        let server = MockInferenceServer::start().await.expect("mock server");
        let (_, body) = first_turn_with(&server, &[], &env, requirements).await;
        let names = tool_names(&body);
        assert!(names.iter().any(|name| name == "read_file"), "{names:?}");
        let offered: Vec<&str> = TOOLS
            .into_iter()
            .filter(|tool| names.iter().any(|name| name == tool))
            .collect();
        assert_eq!(offered, expected, "requirements: {requirements:?}");
    }
}
