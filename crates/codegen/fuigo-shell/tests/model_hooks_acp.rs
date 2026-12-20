//! F4/H2 through the real agent: `prompt` and `agent` hooks of a repository, in an untrusted and a trusted folder, in
//! the main session and in a subagent. Every model request of every turn is counted, so a hook that runs when it must
//! not, makes one call too many, or sets off another hook fails the test. Only one subagent may run at a time, so the
//! hook agents of a running child must not wait for its slot (R-232).
//!
//! The mock answers main-turn requests (the session's, a subagent's, a hook agent's) from one script, in order, and the
//! prompt hook's from another. A request with no script gets an answer no hook accepts.
#![cfg(unix)]

#[allow(dead_code)]
mod acp_harness;

use std::path::Path;

use acp_harness::{
    AutoApproveClient, RPC_TIMEOUT, connect_client, ext_method, new_session, run_agent_test,
    spawn_agent_local_with_config,
};
use agent_client_protocol::{self as acp, Agent as _};
use fuigo_test_support::sse::{
    chat_completion_script_exact, chat_completions_reasoning_then_tool_call_events,
    responses_api_script_exact,
};
use fuigo_test_support::{
    InferenceEndpoint, InferenceRequestMatcher, MockInferenceServer, ScriptedResponse,
};
use serde_json::{Value, json};

const OK: &str = r#"{"ok": true}"#;

/// Whose request this is, read from the request itself.
fn kind(body: &Value) -> &'static str {
    let text = body.to_string();
    let has_tool = |name: &str| text.contains(&format!("\"name\":\"{name}\""));
    if text.contains("You evaluate a hook in a coding agent") {
        for marker in [
            "CHECK-PROMPT",
            "CHECK-TOOL",
            "CHECK-SUBMIT",
            "CHECK-CHILD-STOP",
            "CHECK-STOP",
        ] {
            if text.contains(marker) {
                return marker;
            }
        }
        return "another hook";
    }
    if has_tool("session_title") {
        assert!(
            text.contains("Read one file, then stop."),
            "unexpected title request"
        );
        "title"
    } else if has_tool("spawn_subagent") {
        "session"
    } else if has_tool("read_file") {
        "subagent"
    } else {
        "another call"
    }
}

/// The requests of a turn, counted by kind: a wrong call cannot hide in a sum.
#[track_caller]
fn assert_calls(label: &str, bodies: &[Value], expected: &[(&'static str, usize)]) {
    let mut calls = std::collections::BTreeMap::new();
    for body in bodies {
        *calls.entry(kind(body)).or_insert(0) += 1;
    }
    let expected: std::collections::BTreeMap<_, _> = expected.iter().copied().collect();
    let odd: Vec<_> = bodies
        .iter()
        .filter(|body| calls[kind(body)] != expected.get(kind(body)).copied().unwrap_or(0))
        .map(|body| body.to_string().chars().take(1500).collect::<String>())
        .collect();
    assert_eq!(calls, expected, "{label}: {odd:#?}");
}

fn text(answer: &str) -> ScriptedResponse {
    ScriptedResponse::sse(chat_completion_script_exact(answer, "test-model"))
}

fn tool_call(id: &str, name: &str, arguments: Value) -> ScriptedResponse {
    ScriptedResponse::sse(chat_completions_reasoning_then_tool_call_events(
        "hm",
        id,
        name,
        &arguments.to_string(),
        "test-model",
    ))
}

fn read(id: &str, cwd: &Path) -> ScriptedResponse {
    tool_call(
        id,
        "read_file",
        json!({ "target_file": cwd.join("seen.txt") }),
    )
}

/// Run one turn against `script` and `prompt_hooks` approvals, which must be used up, and return the bodies of all the
/// requests it made.
async fn turn(
    conn: &acp::ClientSideConnection,
    mock: &MockInferenceServer,
    session: &acp::SessionId,
    label: &str,
    script: Vec<(&str, ScriptedResponse)>,
    prompt_hooks: usize,
) -> Vec<Value> {
    let before = mock.request_bodies().len();
    let mut steps: Vec<_> = script
        .into_iter()
        .map(|(name, response)| {
            mock.expect_response(
                format!("{label}: {name}"),
                InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions),
                response,
            )
        })
        .collect();
    steps.extend((0..prompt_hooks).map(|i| {
        mock.expect_response(
            format!("{label}: prompt hook {i}"),
            InferenceRequestMatcher::auxiliary(InferenceEndpoint::Responses),
            ScriptedResponse::sse(responses_api_script_exact(OK, "test-model")),
        )
    }));
    let response = tokio::time::timeout(
        RPC_TIMEOUT,
        conn.prompt(acp::PromptRequest::new(
            session.clone(),
            vec![acp::ContentBlock::Text(acp::TextContent::new("Go."))],
        )),
    )
    .await
    .unwrap_or_else(|_| panic!("{label} timed out\n{}", mock.request_log_summary()))
    .unwrap_or_else(|e| panic!("{label}: {e:?}\n{}", mock.request_log_summary()));
    assert_eq!(response.stop_reason, acp::StopReason::EndTurn, "{label}");
    for step in &steps {
        step.assert_satisfied();
    }
    mock.request_bodies().split_off(before)
}

fn naming<'a>(bodies: &'a [Value], marker: &str) -> Vec<&'a Value> {
    bodies
        .iter()
        .filter(|body| body.to_string().contains(marker))
        .collect()
}

async fn trust(conn: &acp::ClientSideConnection, session: &acp::SessionId, action: &str) {
    let params = json!({ "sessionId": session.0.to_string(), "action": { "type": action } });
    let outcome = ext_method(conn, "fuigo/hooks/action", params).await;
    let status = outcome["result"]["status"].as_str().unwrap_or_default();
    assert!(
        status.eq_ignore_ascii_case("success"),
        "{action}: {outcome}"
    );
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures write files in test-owned temp dirs; no product session writer runs there"
)]
#[test]
fn model_hooks_follow_trust_and_make_only_their_own_calls() {
    // SAFETY: set before the harness starts any runtime; one #[test] per binary. The version simulates a release build,
    // the only build the folder-trust gate is live in.
    unsafe {
        std::env::set_var("FUIGO_TEST_VERSION", "0.0.0-h2-sim");
        std::env::remove_var("FUIGO_FOLDER_TRUST");
    }
    run_agent_test(|cwd, mock| async move {
        git2::Repository::init(&cwd).expect("git init the workdir");
        std::fs::write(cwd.join("seen.txt"), "x\n").expect("fixture");
        std::fs::create_dir_all(cwd.join(".fuigo/hooks")).expect("hooks dir");
        let agent = |prompt: &str| json!([{ "hooks": [{ "type": "agent", "prompt": prompt }] }]);
        let hooks = json!({ "hooks": {
            "PreToolUse": [{ "hooks": [
                { "type": "prompt", "prompt": "CHECK-PROMPT $ARGUMENTS" },
                { "type": "agent", "prompt": "CHECK-TOOL" },
            ] }],
            "UserPromptSubmit": agent("CHECK-SUBMIT"),
            "Stop": agent("CHECK-STOP"),
            "SubagentStop": agent("CHECK-CHILD-STOP"),
        } });
        std::fs::write(cwd.join(".fuigo/hooks/h.json"), hooks.to_string()).expect("hook file");
        mock.set_response("not scripted");

        let mut config = fuigo_shell::agent::config::Config::default();
        // The harness passes this resolved config straight to the coordinator. The ordinary child fills the only slot.
        config.subagents_max_concurrent = 1;
        config.subagents_limit_behavior =
            fuigo_tools::implementations::fuigo_build::task::admission::LimitBehavior::Fail;
        config.session.title_policy = Some(fuigo_shell::agent::config::TitlePolicy::Local);
        let (conn, _) = connect_client(
            AutoApproveClient,
            "model-hooks",
            spawn_agent_local_with_config(config),
        )
        .await;
        let session = new_session(&conn, &cwd).await;

        // Untrusted: the hooks are there, and none of them runs or spends.
        let plain = |label: &'static str| {
            vec![
                ("read", read(label, &cwd)),
                ("done", text("Finished the work.")),
            ]
        };
        let bodies = turn(&conn, &mock, &session, "untrusted", plain("call_a"), 0).await;
        assert_calls("untrusted", &bodies, &[("session", 2)]);
        assert!(naming(&bodies, "CHECK-").is_empty());

        // Trusted: each runs once, and the tool call the submit hook's agent makes sets off no hook.
        trust(&conn, &session, "trust").await;
        let script = vec![
            ("submit agent reads", read("call_hook", &cwd)),
            ("submit agent answers", text(OK)),
            ("read", read("call_b", &cwd)),
            (
                "tool agent refuses",
                text(r#"{"ok": false, "reason": "REFUSED-BY-HOOK"}"#),
            ),
            ("done", text("Finished the work.")),
            ("stop agent answers", text(OK)),
        ];
        let bodies = turn(&conn, &mock, &session, "trusted", script, 1).await;
        let expected = [
            ("session", 2),
            ("CHECK-SUBMIT", 2),
            ("CHECK-PROMPT", 1),
            ("CHECK-TOOL", 1),
            ("CHECK-STOP", 1),
        ];
        assert_calls("trusted", &bodies, &expected);
        for body in ["CHECK-SUBMIT", "CHECK-TOOL", "CHECK-STOP"]
            .iter()
            .flat_map(|marker| naming(&bodies, marker))
        {
            let mut tools: Vec<_> = body["tools"]
                .as_array()
                .expect("tools")
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str())
                .collect();
            tools.sort_unstable();
            assert_eq!(tools, ["grep", "list_dir", "read_file"], "{body}");
        }
        assert!(
            !naming(&bodies, "REFUSED-BY-HOOK").is_empty(),
            "the model was not told why its call was refused"
        );

        // In a subagent the hooks run too, an agent hook included.
        let spawn = json!({
            "description": "child",
            "prompt": "Read one file, then stop.",
            "subagent_type": "general-purpose",
        });
        let script = vec![
            ("submit agent answers", text(OK)),
            ("spawn", tool_call("call_spawn", "spawn_subagent", spawn)),
            ("tool agent answers", text(OK)),
            ("child submit agent answers", text(OK)),
            ("child reads", read("call_c", &cwd)),
            ("tool agent answers in the child", text(OK)),
            ("child done", text("Child finished.")),
            ("child stop agent answers", text(OK)),
            ("done", text("Finished the work.")),
            ("stop agent answers", text(OK)),
        ];
        let bodies = turn(&conn, &mock, &session, "subagent", script, 2).await;
        let expected = [
            ("session", 2),
            ("subagent", 2),
            ("title", 1),
            ("CHECK-SUBMIT", 2),
            ("CHECK-PROMPT", 2),
            ("CHECK-TOOL", 2),
            ("CHECK-CHILD-STOP", 1),
            ("CHECK-STOP", 1),
        ];
        assert_calls("subagent", &bodies, &expected);

        // Trust taken back: nothing runs again.
        trust(&conn, &session, "untrust").await;
        let bodies = turn(&conn, &mock, &session, "revoked", plain("call_d"), 0).await;
        assert_calls("revoked", &bodies, &[("session", 2)]);
    });
}
