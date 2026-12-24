//! HEADLESS/PARENT (R-188, R-191), at the PROCESS boundary: a subagent's reply is not part of the main answer in any
//! output format, and what the Messages stream prints of it names the tool call that started it.

use fuigo_test_support::{
    HeadlessResult, InferenceEndpoint, InferenceExpectation, InferenceRequestMatcher,
    MockInferenceServer, ScriptedResponse, TestSandbox, run_headless_in_sandbox,
    run_headless_in_sandbox_borrowed, run_headless_in_sandbox_borrowed_with_env, sse,
};
use serde_json::Value;

fn pager_binary() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("PAGER_BINARY") {
        return std::path::absolute(&p)
            .unwrap_or_else(|e| panic!("failed to absolutize PAGER_BINARY {p}: {e}"));
    }
    option_env!("CARGO_BIN_EXE_fuigo-pager")
        .map(std::path::PathBuf::from)
        .expect("PAGER_BINARY is unset and this build is not `cargo test`")
}

/// The next agent turn spawns a subagent with `prompt`, on whichever wire the model uses.
fn script_spawn(
    server: &MockInferenceServer,
    call_id: &str,
    prompt: &str,
) -> Vec<InferenceExpectation> {
    let arguments = serde_json::json!({
        "description": "child",
        "prompt": prompt,
        "subagent_type": "general-purpose",
    })
    .to_string();
    script_call(server, call_id, "spawn_subagent", &arguments)
}

/// The next agent turn calls `tool`, on whichever wire the model uses.
fn script_call(
    server: &MockInferenceServer,
    call_id: &str,
    tool: &str,
    arguments: &str,
) -> Vec<InferenceExpectation> {
    vec![
        server.expect_response(
            format!("{call_id} (responses)"),
            InferenceRequestMatcher::foreground(InferenceEndpoint::Responses),
            ScriptedResponse::sse(sse::responses_api_reasoning_then_tool_call_events(
                "",
                call_id,
                tool,
                arguments,
                "test-model",
            )),
        ),
        server.expect_response(
            format!("{call_id} (chat completions)"),
            InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions),
            ScriptedResponse::sse(sse::chat_completions_reasoning_then_tool_call_events(
                "",
                call_id,
                tool,
                arguments,
                "test-model",
            )),
        ),
    ]
}

/// The main agent spawns one child (and the child another when `nested`). Every other turn gets the mock's default
/// reply, `Echo: <last user text>`.
async fn run(format: &str, nested: bool, extra: &[&str]) -> HeadlessResult {
    let server = MockInferenceServer::start()
        .await
        .expect("start the mock inference server");
    server.preset_allow_access();
    let mut scripted = script_spawn(&server, "call-t", "child-says-hi");
    if nested {
        scripted.extend(script_spawn(&server, "call-n", "grandchild-says-hi"));
    }
    let mut sandbox = TestSandbox::builder().mock_url(server.url()).build();
    sandbox.set_env("FUIGO_SUBAGENTS_MAX_DEPTH", "2");
    let mut cmd = tokio::process::Command::new(pager_binary());
    cmd.args([
        "-p",
        "spawn a subagent",
        "--trust",
        "--yolo",
        "--output-format",
        format,
    ])
    .args(extra)
    .current_dir(sandbox.workspace());
    let result = run_headless_in_sandbox(cmd, sandbox).await;
    // The subagent's own turn, and the main agent's next one with its result
    let with_prompt = server
        .request_bodies()
        .iter()
        .filter(|b| b.to_string().contains("child-says-hi"))
        .count();
    assert!(
        with_prompt >= 2,
        "the subagent never ran:\n{}",
        result.stdout
    );
    result
}

fn lines(result: &HeadlessResult) -> Vec<Value> {
    result
        .stdout
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_answer_is_the_main_agents_only() {
    let plain = run("plain", false, &[]).await.stdout;
    assert!(plain.contains("Echo: "), "{plain}");
    assert!(!plain.contains("child-says-hi"), "{plain}");

    let json = run("json", false, &[]).await;
    let doc: Value = serde_json::from_str(json.stdout.trim()).expect("one JSON document");
    let text = doc["text"].as_str().unwrap();
    assert!(
        text.starts_with("Echo: ") && !text.contains("child-says-hi"),
        "{doc}"
    );

    let text: String = lines(&run("streaming-json", false, &[]).await)
        .iter()
        .filter(|l| l["type"] == "text")
        .map(|l| l["data"].as_str().unwrap())
        .collect();
    assert!(
        text.starts_with("Echo: ") && !text.contains("child-says-hi"),
        "{text}"
    );
}

/// `parent_tool_use_id` of every `assistant` line that carries `reply`.
fn parents_of(lines: &[Value], reply: &str) -> Vec<Value> {
    lines
        .iter()
        .filter(|l| l["message"]["content"][0]["text"] == format!("Echo: {reply}"))
        .map(|l| l["parent_tool_use_id"].clone())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subagents_output_names_the_tool_call_that_started_it() {
    let result = run(
        "streaming-messages-json",
        false,
        &["--include-partial-messages"],
    )
    .await;
    let parents = parents_of(&lines(&result), "child-says-hi");
    assert!(
        !parents.is_empty() && parents.iter().all(|p| p == "call-t"),
        "{parents:?}\n{}",
        result.stdout
    );
    assert!(
        lines(&result)
            .iter()
            .filter(|l| l["type"] == "stream_event")
            .all(|l| l["parent_tool_use_id"].is_null()
                && l["event"]["delta"]["text"] != " child-says-hi"),
        "{}",
        result.stdout
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_nested_subagents_output_names_its_own_parent() {
    let result = run("streaming-messages-json", true, &[]).await;
    let out = lines(&result);
    let parents = parents_of(&out, "grandchild-says-hi");
    assert!(
        !parents.is_empty() && parents.iter().all(|p| p == "call-n"),
        "{parents:?}\n{}",
        result.stdout
    );
    for (agent, [calls, results]) in calls_and_results(&out) {
        assert_eq!(calls, results, "{agent}:\n{}", result.stdout);
    }
    // The child's own call is in the stream, under the main agent's call, so a reader can follow the chain
    assert!(
        out.iter().any(|l| l["parent_tool_use_id"] == "call-t"
            && l["message"]["content"]
                .as_array()
                .is_some_and(|c| c.iter().any(|b| b["id"] == "call-n"))),
        "{}",
        result.stdout
    );
}

/// The sorted `tool_use` and `tool_result` ids of every agent, by `parent_tool_use_id` (`null`: the main agent).
fn calls_and_results(lines: &[Value]) -> std::collections::BTreeMap<String, [Vec<String>; 2]> {
    let mut by_agent = std::collections::BTreeMap::<String, [Vec<String>; 2]>::new();
    for line in lines
        .iter()
        .filter(|l| l["type"] == "assistant" || l["type"] == "user")
    {
        let [calls, results] = by_agent
            .entry(line["parent_tool_use_id"].to_string())
            .or_default();
        for block in line["message"]["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("tool_use") => calls.push(block["id"].to_string()),
                Some("tool_result") => results.push(block["tool_use_id"].to_string()),
                _ => {}
            }
        }
    }
    for ids in by_agent.values_mut().flatten() {
        ids.sort();
    }
    by_agent
}

/// A child's result for a call that is not open is dropped, so a real run must lose none: every call of every agent has
/// exactly one result, and it is the tool's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_tool_call_of_a_child_has_its_result() {
    let server = MockInferenceServer::start().await.unwrap();
    server.preset_allow_access();
    let mut scripted = script_spawn(&server, "call-t", "child-says-hi");
    for id in ["kid-1", "kid-2", "kid-3"] {
        let arguments = serde_json::json!({
            "command": format!("echo ran-{id}"),
            "description": "say it",
        })
        .to_string();
        scripted.extend(script_call(&server, id, "run_terminal_command", &arguments));
    }
    let sandbox = TestSandbox::builder().mock_url(server.url()).build();
    let mut cmd = tokio::process::Command::new(pager_binary());
    cmd.args(["-p", "spawn a subagent", "--trust", "--yolo"])
        .args(["--output-format", "streaming-messages-json"])
        .current_dir(sandbox.workspace());
    let result = run_headless_in_sandbox(cmd, sandbox).await;
    let out = lines(&result);
    let by_agent = calls_and_results(&out);
    for (agent, [calls, results]) in &by_agent {
        assert_eq!(calls, results, "{agent}:\n{}", result.stdout);
    }
    assert_eq!(by_agent["null"][0], ["\"call-t\""], "{}", result.stdout);
    assert_eq!(
        by_agent["\"call-t\""][0],
        ["\"kid-1\"", "\"kid-2\"", "\"kid-3\""],
        "{}",
        result.stdout
    );
    for id in ["kid-1", "kid-2", "kid-3"] {
        let own = out
            .iter()
            .filter_map(|l| l["message"]["content"].as_array())
            .flatten()
            .find(|b| b["tool_use_id"] == id)
            .expect("a result");
        assert!(
            own["content"].to_string().contains(&format!("ran-{id}")) && own["is_error"] == false,
            "{own}"
        );
    }
}

/// The run's own output is found by the id of the session it opened: a resumed and a forked session must stamp exactly that id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_or_forked_run_keeps_its_answer_and_leaves_the_child_out() {
    let server = MockInferenceServer::start().await.unwrap();
    server.preset_allow_access();
    let sandbox = TestSandbox::builder().mock_url(server.url()).build();
    let id = "31b75b60-c03d-4570-9607-0019505fae79";
    let run = async |call: &str, format: &str, flags: &[&str]| {
        let _scripted = script_spawn(&server, call, "child-says-hi");
        let mut cmd = tokio::process::Command::new(pager_binary());
        cmd.args(["-p", "main-prompt", "--trust", "--yolo", "--output-format"])
            .arg(format)
            .args(flags)
            .current_dir(sandbox.workspace());
        let result = run_headless_in_sandbox_borrowed(cmd, &sandbox).await;
        assert!(
            result.status.success(),
            "{flags:?}\n{}\n{}",
            result.stdout,
            result.stderr
        );
        result
    };
    run("first", "json", &["--session-id", id][..]).await;
    for (name, flags) in [
        ("resume", vec!["--resume", id]),
        ("continue", vec!["--continue"]),
        ("fork", vec!["--resume", id, "--fork-session"]),
    ] {
        let json = run(&format!("{name}-json"), "json", &flags[..]).await;
        let doc: Value = serde_json::from_str(json.stdout.trim()).expect("one JSON document");
        assert_eq!(
            doc["sessionId"] == id,
            !flags.contains(&"--fork-session"),
            "{doc}"
        );
        let messages = lines(&run(name, "streaming-messages-json", &flags[..]).await);
        let result = messages.last().expect("a result line");
        for text in [&doc["text"], &result["result"]] {
            let text = text.as_str().unwrap_or_default();
            assert!(
                text.starts_with("Echo: ") && !text.contains("child-says-hi"),
                "{flags:?}: {text:?}"
            );
        }
        assert_eq!(parents_of(&messages, "child-says-hi"), [name], "{flags:?}");
    }
}

/// No tool call starts a workflow's agent: its reply is in no answer, and in the Messages stream not at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_agents_reply_is_not_in_the_answer() {
    for format in ["json", "streaming-json", "streaming-messages-json"] {
        let server = MockInferenceServer::start().await.unwrap();
        server.preset_allow_access();
        let arguments = serde_json::json!({
            "source": {
                "type": "script",
                "script": "let meta = #{ name: \"probe\", description: \"one agent\" };\nlet r = agent(\"workflow-agent-says-hi\");\n\"done\"",
            }
        })
        .to_string();
        let _scripted = [
            server.expect_response(
                "workflow (responses)",
                InferenceRequestMatcher::foreground(InferenceEndpoint::Responses),
                ScriptedResponse::sse(sse::responses_api_reasoning_then_tool_call_events(
                    "",
                    "call-w",
                    "workflow",
                    &arguments,
                    "test-model",
                )),
            ),
            server.expect_response(
                "workflow (chat completions)",
                InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions),
                ScriptedResponse::sse(sse::chat_completions_reasoning_then_tool_call_events(
                    "",
                    "call-w",
                    "workflow",
                    &arguments,
                    "test-model",
                )),
            ),
        ];
        let sandbox = TestSandbox::builder().mock_url(server.url()).build();
        let mut cmd = tokio::process::Command::new(pager_binary());
        cmd.args([
            "-p",
            "run it",
            "--trust",
            "--yolo",
            "--output-format",
            format,
        ])
        .current_dir(sandbox.workspace());
        let result = run_headless_in_sandbox(cmd, sandbox).await;
        // The agent's own request has its prompt as the user's text, not inside the script of the `workflow` call
        let agent_ran = server.request_bodies().iter().any(|b| {
            let b = b.to_string();
            b.contains("workflow-agent-says-hi") && !b.contains("let meta")
        });
        assert!(
            agent_ran,
            "the agent never ran:\n{}\n{}",
            result.stdout, result.stderr
        );
        assert!(
            !result.stdout.contains("Echo: workflow-agent-says-hi"),
            "{format}:\n{}",
            result.stdout
        );
        // `streaming-json` prints the text in pieces, so look at the joined answer
        let answer = match format {
            "json" => {
                let doc: Value = serde_json::from_str(result.stdout.trim()).expect("one document");
                doc["text"].as_str().unwrap().to_owned()
            }
            "streaming-json" => lines(&result)
                .iter()
                .filter(|l| l["type"] == "text")
                .map(|l| l["data"].as_str().unwrap())
                .collect(),
            _ => lines(&result).last().expect("a result line")["result"]
                .as_str()
                .unwrap()
                .to_owned(),
        };
        assert!(
            answer.starts_with("Echo: ") && !answer.contains("workflow-agent-says-hi"),
            "{format}: {answer}"
        );
    }
}

/// A requirements pin that turns a feature off holds against the environment in `-p`, for the main agent and for a
/// subagent it starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_feature_pinned_off_stays_off_in_print_mode_and_in_its_subagent() {
    let pins = "[features]\npeer_messaging = false\n[memory]\nenabled = false\n";
    // Peer messaging is never offered to a subagent, so the child shows memory only.
    for (requirements, main, child) in [
        (
            "",
            &["send_message", "memory_search"][..],
            &["memory_search"][..],
        ),
        (pins, &[], &[]),
    ] {
        let server = MockInferenceServer::start()
            .await
            .expect("start the mock inference server");
        server.preset_allow_access();
        let _scripted = script_spawn(&server, "call-t", "child-says-hi");
        let sandbox = TestSandbox::builder().mock_url(server.url()).build();
        std::fs::write(sandbox.fuigo_home().join("requirements.toml"), requirements)
            .expect("write the requirements file");
        let mut cmd = tokio::process::Command::new(pager_binary());
        cmd.args(["-p", "parent-asks", "--trust", "--yolo"])
            .current_dir(sandbox.workspace());
        let env = [("FUIGO_PEER_MESSAGING", "1"), ("FUIGO_MEMORY", "1")];
        let result = run_headless_in_sandbox_borrowed_with_env(cmd, &sandbox, &env).await;
        let bodies = server.request_bodies();
        let offered = |of_child: bool| -> Vec<Vec<&str>> {
            bodies
                .iter()
                .filter(|body| body.to_string().contains("parent-asks") != of_child)
                .filter_map(|body| {
                    let names: Vec<&str> = body["tools"]
                        .as_array()?
                        .iter()
                        .filter_map(|t| t["function"]["name"].as_str().or(t["name"].as_str()))
                        .collect();
                    names.contains(&"read_file").then(|| {
                        ["send_message", "memory_search"]
                            .into_iter()
                            .filter(|tool| names.contains(tool))
                            .collect()
                    })
                })
                .collect()
        };
        for (who, turns, expected) in [
            ("main", offered(false), main),
            ("child", offered(true), child),
        ] {
            assert!(
                !turns.is_empty() && turns.iter().all(|tools| tools == expected),
                "{who}, requirements {requirements:?}: {turns:?}\n{}",
                result.stderr
            );
        }
    }
}
