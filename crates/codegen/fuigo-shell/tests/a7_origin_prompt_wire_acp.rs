//! Design A7 (Murage P15) on the wire: every MCP `tools/call` a subagent's turn makes carries
//! `params._meta.originPromptId` = the CLIENT prompt whose work made it, so a client that binds a pooled engine's tool
//! calls to its own prompt can attribute (and not refuse) them. Its `promptId` stays the child turn's own id.
//!
//! A real in-process agent over ACP, a rule-based model on loopback (each agent turn's action is read from the newest
//! `A7:` marker in its user messages, so concurrent turns never take each other's script) and a streamable-HTTP MCP
//! fixture that records the `_meta` of every `tools/call`. One session, one client prompt per row, each with its own
//! `promptId`; the rows:
//! - direct: the prompt spawns a child that calls the tool;
//! - nested: the prompt spawns a child that spawns a grandchild that calls the tool (the coordinator reparents a
//!   grandchild to the root session, keeping its immediate parent's prompt id);
//! - wake: one prompt spawns a child that finishes, a LATER prompt messages it, and the woken child calls the tool:
//!   its origin is the waking prompt, not the spawning one and not `null`;
//! - workflow: the prompt launches an inline workflow whose one agent calls the tool.
#[allow(dead_code)]
mod acp_harness;

use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::{self as acp, Agent as _};
use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};

const MCP_SERVER: &str = "a7fixture";

/// (`arguments.text`, `_meta.promptId`, `_meta.originPromptId`) of each `tools/call` the fixture received.
type Calls = Arc<parking_lot::Mutex<Vec<(String, Value, Value)>>>;

async fn mcp_post(State(calls): State<Calls>, Json(req): Json<Value>) -> Response {
    let reply = |result: Value| Json(json!({"jsonrpc": "2.0", "id": req["id"], "result": result}));
    match req["method"].as_str() {
        Some("initialize") => (
            [("mcp-session-id", "a7-fixture-session")],
            reply(json!({
                "protocolVersion": req["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": MCP_SERVER, "version": "0.0.0"},
            })),
        )
            .into_response(),
        Some("tools/list") => reply(json!({"tools": [{
            "name": "echo",
            "description": "echo the text",
            "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
        }]}))
        .into_response(),
        Some("tools/call") => {
            let meta = &req["params"]["_meta"];
            calls.lock().push((
                req["params"]["arguments"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                meta.get("promptId").cloned().unwrap_or(Value::Null),
                meta.get("originPromptId").cloned().unwrap_or(Value::Null),
            ));
            reply(json!({"content": [{"type": "text", "text": "echoed"}]})).into_response()
        }
        // `notifications/initialized`, the anonymous-access probe and anything else.
        _ => StatusCode::ACCEPTED.into_response(),
    }
}

async fn mcp_get() -> Response {
    let body = Body::from_stream(futures::stream::pending::<Result<String, std::io::Error>>());
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

fn chunk(delta: Value, finish: Option<&str>) -> String {
    let mut c = json!({
        "id": "chatcmpl-a7", "object": "chat.completion.chunk", "created": 1, "model": "test-model",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    });
    if finish.is_some() {
        c["usage"] = json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15});
    }
    format!("data: {c}\n\n")
}

fn sse(events: Vec<String>) -> Response {
    let mut body = chunk(json!({"role": "assistant", "content": ""}), None);
    body.extend(events);
    body.push_str("data: [DONE]\n\n");
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

fn text(t: &str) -> Response {
    sse(vec![
        chunk(json!({"content": t}), None),
        chunk(json!({}), Some("stop")),
    ])
}

fn call(name: &str, args: Value) -> Response {
    let id = format!("call_a7_{}", uuid::Uuid::now_v7().simple());
    sse(vec![
        chunk(
            json!({"tool_calls": [{"index": 0, "id": id, "type": "function",
                "function": {"name": name, "arguments": args.to_string()}}]}),
            None,
        ),
        chunk(json!({}), Some("tool_calls")),
    ])
}

fn spawn(prompt: &str) -> Response {
    call(
        "spawn_subagent",
        json!({"description": "a7 row", "prompt": prompt, "subagent_type": "general-purpose", "background": false}),
    )
}

fn message_text(m: &Value) -> String {
    match &m["content"] {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The first UUID in `s`.
fn first_uuid(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let shape = |w: &[u8]| {
        w.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
    };
    (0..b.len().saturating_sub(35))
        .find(|&i| shape(&b[i..i + 36]))
        .map(|i| s[i..i + 36].to_string())
}

/// One model turn: the newest `A7:` marker among the user messages decides it; a turn whose last message is a tool
/// result ends. Side calls (title, no turn index) get plain text.
async fn chat(headers: HeaderMap, Json(req): Json<Value>) -> Response {
    let messages = req["messages"].as_array().cloned().unwrap_or_default();
    if headers.get("x-fuigo-turn-idx").is_none()
        || req["tools"].as_array().is_none_or(Vec::is_empty)
    {
        return text("A7 title");
    }
    if messages.last().is_some_and(|m| m["role"] == "tool") {
        return text("A7 done");
    }
    let Some((at, marker)) = messages.iter().enumerate().rev().find_map(|(i, m)| {
        let t = message_text(m);
        (m["role"] == "user")
            .then(|| {
                t.find("A7:").map(|p| {
                    (
                        i,
                        t[p + 3..]
                            .split(|c: char| c.is_whitespace() || c == '"' || c == '\\' || c == '<')
                            .next()
                            .unwrap_or_default()
                            .to_string(),
                    )
                })
            })
            .flatten()
    }) else {
        return text("A7 done");
    };
    match marker.as_str() {
        "direct" => spawn("A7:echo:direct"),
        "nested" => spawn("A7:mid"),
        "mid" => spawn("A7:echo:grand"),
        "wake1" => spawn("A7:idle"),
        "idle" => text("A7 idle"),
        "workflow" => call(
            "workflow",
            json!({"source": {"type": "script", "script":
                "let meta = #{ name: \"a7\", description: \"a7 row\" };\nlet r = parallel([#{ prompt: \"A7:echo:workflow\" }]);\ncomplete(r.len());"}}),
        ),
        "wake2" => {
            // The child the `wake1` prompt spawned: the id in the first tool result after that prompt.
            let start = messages[..at]
                .iter()
                .rposition(|m| m["role"] == "user" && message_text(m).contains("A7:wake1"))
                .unwrap_or(0);
            let id = messages[start..at]
                .iter()
                .filter(|m| m["role"] == "tool")
                .find_map(|m| first_uuid(&message_text(m)))
                .unwrap_or_default();
            call(
                "send_subagent_message",
                json!({"subagent_id": id, "text": "A7:echo:woken"}),
            )
        }
        m if m.starts_with("echo:") => call(
            &format!("{MCP_SERVER}__echo"),
            json!({"text": &m["echo:".len()..]}),
        ),
        _ => text("A7 done"),
    }
}

async fn models() -> Response {
    Json(json!({"object": "list", "data": [{"id": "test-model", "object": "model", "created": 1, "owned_by": "t"}]}))
        .into_response()
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback fixture");
    let addr = listener.local_addr().expect("fixture addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn prompt(conn: &acp::ClientSideConnection, session: &acp::SessionId, id: &str, text: &str) {
    let resp = tokio::time::timeout(
        acp_harness::RPC_TIMEOUT,
        conn.prompt(
            acp::PromptRequest::new(
                session.clone(),
                vec![acp::ContentBlock::Text(acp::TextContent::new(
                    text.to_owned(),
                ))],
            )
            .meta(json!({ "promptId": id }).as_object().cloned()),
        ),
    )
    .await
    .unwrap_or_else(|_| panic!("prompt {id} timed out"))
    .unwrap_or_else(|e| panic!("prompt {id} failed: {e}"));
    assert!(
        matches!(resp.stop_reason, acp::StopReason::EndTurn),
        "prompt {id}: expected EndTurn, got {:?}",
        resp.stop_reason
    );
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: writes the MCP declaration into the test-owned FUIGO_HOME; no product session writer runs there"
)]
#[test]
fn a_subagent_mcp_tool_call_names_the_client_prompt_as_its_origin() {
    let calls: Calls = Arc::default();
    let fixtures_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("fixtures runtime");
    let (mcp_origin, model_origin) = fixtures_rt.block_on(async {
        let mcp = axum::Router::new()
            .route("/mcp", get(mcp_get).post(mcp_post))
            .with_state(Arc::clone(&calls));
        let model = axum::Router::new()
            .route("/v1/models", get(models))
            .fallback(axum::routing::post(chat));
        (serve(mcp).await, serve(model).await)
    });
    let rec = Arc::clone(&calls);
    acp_harness::run_agent_test(|cwd, _mock| async move {
        // SAFETY: one test per binary; set before the agent exists.
        unsafe {
            // The model is ours alone (as in the A7 witness): chat, models and every other API call go to it.
            for var in [
                "FUIGO_CLI_CHAT_PROXY_BASE_URL",
                "FUIGO_API_BASE_URL",
                "FUIGO_MODELS_BASE_URL",
            ] {
                std::env::set_var(var, format!("{model_origin}/v1"));
            }
            std::env::set_var("FUIGO_FOLDER_TRUST", "1");
            // `send_subagent_message` (the wake row) is off by default; the feature reads the env when the session starts.
            std::env::set_var("FUIGO_ACTIVE_AGENT_MESSAGES", "true");
        }
        let fuigo_home =
            std::path::PathBuf::from(std::env::var_os("FUIGO_HOME").expect("FUIGO_HOME"));
        std::fs::create_dir_all(&fuigo_home).expect("fuigo home");
        std::fs::write(
            fuigo_home.join("config.toml"),
            format!("[mcp_servers.{MCP_SERVER}]\nurl = \"{mcp_origin}/mcp\"\n"),
        )
        .expect("write the MCP declaration");

        let mut config = fuigo_shell::agent::config::Config::default();
        // The default (1) allows only top-level spawns; the nested row needs a child that spawns.
        config.subagents_max_depth = 2;
        let (conn, _init) = acp_harness::connect_client(
            acp_harness::AutoApproveClient,
            "a7-wire",
            acp_harness::spawn_agent_local_with_config(config),
        )
        .await;
        let session = acp_harness::new_session(&conn, &cwd).await;
        prompt(&conn, &session, "a7-direct", "A7:direct").await;
        prompt(&conn, &session, "a7-nested", "A7:nested").await;
        prompt(&conn, &session, "a7-wake1", "A7:wake1").await;
        prompt(&conn, &session, "a7-wake2", "A7:wake2").await;
        // The woken child and the workflow's agent run in the background after their turn ends.
        let ran = |row: &str| rec.lock().iter().any(|(t, ..)| t == row);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while !ran("woken") && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        prompt(&conn, &session, "a7-workflow", "A7:workflow").await;
        while !ran("workflow") && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        acp_harness::close_and_release(&conn, &[&session]).await;
    });

    let seen = calls.lock().clone();
    let mut mismatches = Vec::new();
    for (row, root) in [
        ("direct", "a7-direct"),
        ("grand", "a7-nested"),
        ("woken", "a7-wake2"),
        ("workflow", "a7-workflow"),
    ] {
        match seen.iter().find(|(t, ..)| t == row) {
            None => mismatches.push(format!("{row}: no tools/call reached the fixture")),
            Some((_, prompt_id, origin)) => {
                if origin != &json!(root) {
                    mismatches.push(format!("{row}: originPromptId {origin}, want \"{root}\""));
                }
                // The child turn's own id, never the client prompt's.
                if !prompt_id.is_string() || prompt_id == &json!(root) {
                    mismatches.push(format!(
                        "{row}: promptId {prompt_id} is not the child turn's own id"
                    ));
                }
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "subagent tools/call origins:\n{}\nall calls: {seen:?}",
        mismatches.join("\n")
    );
}
