//! A capped direct MCP call reads the same after `session/load`: the replayed client text is the live client text, and
//! the saved full output named in it is still there and readable by `read_file`.
//!
//! One `#[test]` per binary (the harness env is process-global).
#[allow(dead_code)]
mod acp_harness;

use acp_harness::{
    RPC_TIMEOUT, close_and_release, connect_client, new_session, prompt_turn, run_agent_test,
    spawn_agent_local_with_config,
};
use agent_client_protocol::{self as acp, Agent as _};
use axum::Json;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use fuigo_test_support::sse::chat_completion_script_exact;
use fuigo_test_support::{
    InferenceEndpoint, InferenceRequestMatcher, MockInferenceServer, ScriptedResponse, SseEvent,
};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::rc::Rc;

const MODEL: &str = "test-model";

fn dump_text() -> String {
    (0..450)
        .map(|i| format!("line {i:05} the quick brown fox jumps over the lazy dog"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Minimal streamable-HTTP MCP server with one tool, `dump`, whose result is [`dump_text`].
async fn handle_post(Json(req): Json<Value>) -> Response {
    let result = match req["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": req["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "capfix", "version": "0.0.0"},
        }),
        Some("tools/list") => json!({"tools": [{
            "name": "dump", "description": "dump", "inputSchema": {"type": "object", "properties": {}},
        }]}),
        Some("tools/call") => json!({"content": [{"type": "text", "text": dump_text()}]}),
        _ => return StatusCode::ACCEPTED.into_response(),
    };
    (
        [("mcp-session-id", "capfix-session")],
        Json(json!({"jsonrpc": "2.0", "id": req["id"], "result": result})),
    )
        .into_response()
}

async fn handle_get() -> Response {
    let body =
        axum::body::Body::from_stream(futures::stream::pending::<Result<String, std::io::Error>>());
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

async fn start_fixture_mcp() -> String {
    let app = axum::Router::new().route("/mcp", get(handle_get).post(handle_post));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fixture MCP server");
    let addr = listener.local_addr().expect("fixture MCP addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/mcp")
}

/// Keeps the `call_mcp` tool call with every update applied, as a client would see it.
#[derive(Clone, Default)]
struct Recorder(Rc<RefCell<Option<acp::ToolCall>>>);

#[async_trait::async_trait(?Send)]
impl acp::Client for Recorder {
    async fn request_permission(
        &self,
        args: acp::RequestPermissionRequest,
    ) -> acp::Result<acp::RequestPermissionResponse> {
        Ok(acp::RequestPermissionResponse::new(
            acp_harness::allow_once(&args),
        ))
    }

    async fn session_notification(&self, args: acp::SessionNotification) -> acp::Result<()> {
        match args.update {
            acp::SessionUpdate::ToolCall(tc) if &*tc.tool_call_id.0 == "call_mcp" => {
                *self.0.borrow_mut() = Some(tc);
            }
            acp::SessionUpdate::ToolCallUpdate(u) if &*u.tool_call_id.0 == "call_mcp" => {
                if let Some(tc) = self.0.borrow_mut().as_mut() {
                    tc.update(u.fields);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl Recorder {
    /// The finished call's `rawOutput` and `content`, once it has finished.
    async fn finished(&self) -> (Value, Value) {
        let deadline = tokio::time::Instant::now() + RPC_TIMEOUT;
        loop {
            if let Some(tc) = self.0.borrow().as_ref()
                && tc.status == acp::ToolCallStatus::Completed
            {
                return (
                    tc.raw_output.clone().expect("rawOutput"),
                    serde_json::to_value(&tc.content).expect("content"),
                );
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the MCP call never completed for the client"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}

async fn connect(label: &str) -> (acp::ClientSideConnection, Recorder) {
    let mut config = fuigo_shell::agent::config::Config::default();
    config.session.title_policy = Some(fuigo_shell::agent::config::TitlePolicy::Local);
    let recorder = Recorder::default();
    let conn = connect_client(
        recorder.clone(),
        label,
        spawn_agent_local_with_config(config),
    )
    .await
    .0;
    (conn, recorder)
}

fn tool_call(call_id: &str, name: &str, arguments: &Value) -> ScriptedResponse {
    let chunk = |delta: Value, finish: Value| {
        SseEvent::data(
            json!({
                "id": "chatcmpl-cap", "object": "chat.completion.chunk", "created": 0, "model": MODEL,
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
            })
            .to_string(),
        )
    };
    ScriptedResponse::sse(vec![
        chunk(
            json!({"role": "assistant", "tool_calls": [{
                "index": 0, "id": call_id, "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()},
            }]}),
            Value::Null,
        ),
        chunk(json!({}), json!("tool_calls")),
        SseEvent::data("[DONE]"),
    ])
}

/// One turn in which the model calls `name` and then answers.
async fn tool_turn(
    conn: &acp::ClientSideConnection,
    mock: &MockInferenceServer,
    session: &acp::SessionId,
    call_id: &str,
    name: &str,
    arguments: Value,
) {
    let foreground = || InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions);
    let steps = [
        mock.expect_response(
            format!("{call_id}-call"),
            foreground(),
            tool_call(call_id, name, &arguments),
        ),
        mock.expect_response(
            format!("{call_id}-answer"),
            foreground(),
            ScriptedResponse::sse(chat_completion_script_exact("Done.", MODEL)),
        ),
    ];
    prompt_turn(conn, session, "Go.").await;
    for step in &steps {
        step.assert_satisfied();
    }
}

/// The text of `call_id`'s result in the latest request that carries it.
fn tool_result(mock: &MockInferenceServer, call_id: &str) -> String {
    mock.requests()
        .iter()
        .rev()
        .filter_map(|r| r.body.clone())
        .find_map(|body| {
            let message = body["messages"]
                .as_array()?
                .iter()
                .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)?
                .clone();
            let content = &message["content"];
            Some(match content.as_str() {
                Some(text) => text.to_owned(),
                None => content
                    .as_array()?
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect(),
            })
        })
        .unwrap_or_else(|| panic!("no result of {call_id}\n{}", mock.request_log_summary()))
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures write and read files in a test FUIGO_HOME; no product session writer runs there"
)]
#[test]
fn a_capped_direct_mcp_call_reads_the_same_after_session_load() {
    run_agent_test(|cwd, mock| async move {
        let url = start_fixture_mcp().await;
        let fuigo_home = std::path::PathBuf::from(std::env::var_os("FUIGO_HOME").expect("home"));
        std::fs::write(
            fuigo_home.join("config.toml"),
            format!("[mcp_servers.capfix]\nurl = \"{url}\"\n"),
        )
        .expect("declare the fixture MCP server");

        let (a, live_client) = connect("cap-live").await;
        let session = new_session(&a, &cwd).await;
        tool_turn(&a, &mock, &session, "call_mcp", "capfix__dump", json!({})).await;
        let live = live_client.finished().await;
        let live_text = live.0["output"]["OkayOutput"]
            .as_str()
            .unwrap_or_else(|| panic!("rawOutput shape: {}", live.0))
            .to_owned();
        assert!(live_text.contains("[MCP output truncated:"), "{live_text}");
        assert_eq!(tool_result(&mock, "call_mcp"), live_text, "live model");
        let saved = live_text
            .split_once("Full output written to: ")
            .and_then(|(_, rest)| rest.split_once(".txt"))
            .map(|(stem, _)| std::path::PathBuf::from(format!("{stem}.txt")))
            .expect("the note names the saved file");
        close_and_release(&a, &[&session]).await;

        let (b, replay_client) = connect("cap-resumed").await;
        tokio::time::timeout(
            RPC_TIMEOUT,
            b.load_session(acp::LoadSessionRequest::new(session.clone(), cwd.clone())),
        )
        .await
        .expect("session/load timed out")
        .expect("session/load failed");
        let replayed = replay_client.finished().await;
        assert_eq!(
            replayed.0["output"]["OkayOutput"].as_str(),
            Some(live_text.as_str())
        );
        assert_eq!(replayed, live);

        assert!(saved.starts_with(&fuigo_home), "{}", saved.display());
        assert_eq!(
            std::fs::read_to_string(&saved).expect("the saved file is still there"),
            dump_text()
        );
        let read_args = json!({ "target_file": saved });
        tool_turn(&b, &mock, &session, "call_read", "read_file", read_args).await;
        assert_eq!(tool_result(&mock, "call_mcp"), live_text, "resumed model");
        let read = tool_result(&mock, "call_read");
        for line in dump_text().lines() {
            assert!(read.contains(line), "read_file lost {line:?}\n{read}");
        }
    });
}
