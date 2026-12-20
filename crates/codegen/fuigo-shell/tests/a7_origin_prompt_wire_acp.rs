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
//! - report: that woken child finishes and the parent's completion turn calls the tool: the waking prompt again;
//! - joined: a later prompt messages a child that is BUSY in a turn of an earlier prompt. The message joins that turn, and
//!   the turn keeps the one origin it started with (the earlier prompt): never relabelled, never `null`;
//! - workflow: the prompt launches an inline workflow whose one agent calls the tool;
//! - workflow-report: that workflow stops and the parent's completion turn calls the tool: the launching prompt again.
//!
//! The model fixture is also this agent's Flux host, so the same run shows the spend tags (R-160): every call of a
//! child, its first title and its web search included, says `subagent`, and every call of the session says `main`.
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

/// Frees the `hold` tool call that keeps the busy child in its turn until the parent's message was accepted.
static RELEASE_HOLD: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);

/// (`arguments.text`, `_meta.promptId`, `_meta.originPromptId`) of each `tools/call` the fixture received.
type Calls = Arc<parking_lot::Mutex<Vec<(String, Value, Value)>>>;

/// (what the call is about, its `x-litellm-tags`) of each model call; a title and a web search are named as such.
type Tags = Arc<parking_lot::Mutex<Vec<(String, String)>>>;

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
            if req["params"]["arguments"]["text"] == "hold" {
                let _ = tokio::time::timeout(Duration::from_secs(30), RELEASE_HOLD.acquire()).await;
            }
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

fn spawn(prompt: &str, background: bool) -> Response {
    call(
        "spawn_subagent",
        json!({"description": "a7 row", "prompt": prompt, "subagent_type": "general-purpose", "background": background}),
    )
}

/// Message the child that the prompt marked `spawner` spawned: the id in the first tool result after that prompt.
fn message_child(messages: &[Value], spawner: &str, message: &str) -> Response {
    let start = messages
        .iter()
        .rposition(|m| m["role"] == "user" && message_text(m).contains(spawner))
        .unwrap_or(0);
    let id = messages[start..]
        .iter()
        .filter(|m| m["role"] == "tool")
        .find_map(|m| first_uuid(&message_text(m)))
        .unwrap_or_default();
    call(
        "send_subagent_message",
        json!({"subagent_id": id, "text": message}),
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
async fn chat(State(tags): State<Tags>, headers: HeaderMap, Json(req): Json<Value>) -> Response {
    let messages = req["messages"].as_array().cloned().unwrap_or_default();
    let record = |what: String| {
        let tag = headers.get("x-litellm-tags");
        let tag = tag.map_or("none", |v| v.to_str().unwrap_or("not text"));
        tags.lock().push((what, tag.to_owned()));
    };
    if let Some(input) = req.get("input") {
        record(format!("search {input}"));
        return Json(json!({"id": "resp_a7", "object": "response", "created_at": 1, "status": "completed",
            "model": "test-model", "output": [{"type": "message", "id": "msg_a7", "status": "completed",
                "role": "assistant", "content": [{"type": "output_text", "text": "found", "annotations": []}]}]}))
        .into_response();
    }
    if headers.get("x-fuigo-turn-idx").is_none()
        || req["tools"].as_array().is_none_or(Vec::is_empty)
    {
        record(format!("title {}", Value::from(messages)));
        return text("A7 title");
    }
    // The session's first prompt says whose turn this is.
    let first = messages
        .iter()
        .filter(|m| m["role"] == "user")
        .map(message_text)
        .find(|t| t.contains("A7:"));
    record(format!("turn {}", first.unwrap_or_default()));
    let Some(marker) = messages.iter().rev().find_map(|m| {
        let t = message_text(m);
        (m["role"] == "user")
            .then(|| {
                t.find("A7:").map(|p| {
                    t[p + 3..]
                        .split(|c: char| c.is_whitespace() || c == '"' || c == '\\' || c == '<')
                        .next()
                        .unwrap_or_default()
                        .to_string()
                })
            })
            .flatten()
    }) else {
        return text("A7 done");
    };
    if messages.last().is_some_and(|m| m["role"] == "tool") {
        return match marker.as_str() {
            // A background child's answer is quoted in its completion notice, so the parent's completion turn acts on it
            // (as it does on the workflow's result).
            "echo:woken" => text("A7:echo:report"),
            "echo:joined" => text("A7:end"),
            "steer" => {
                RELEASE_HOLD.add_permits(1);
                text("A7 done")
            }
            _ => text("A7 done"),
        };
    }
    match marker.as_str() {
        "direct" => spawn("A7:echo:direct", false),
        "nested" => spawn("A7:mid", false),
        "mid" => spawn("A7:echo:grand", false),
        "wake1" => spawn("A7:idle", false),
        "busy" => spawn("A7:echo:hold", true),
        "search" => call("web_search", json!({"query": "a7 main search"})),
        "spawn-search" => spawn("A7:child-search", false),
        "child-search" => call("web_search", json!({"query": "a7 child search"})),
        "idle" => text("A7 idle"),
        "workflow" => call(
            "workflow",
            json!({"source": {"type": "script", "script":
                "let meta = #{ name: \"a7\", description: \"a7 row\" };\nlet r = parallel([#{ prompt: \"A7:echo:workflow\" }]);\ncomplete(\"A7:echo:workflow-report\");"}}),
        ),
        "wake2" => message_child(&messages, "A7:wake1", "A7:echo:woken"),
        "steer" => message_child(&messages, "A7:busy", "A7:echo:joined"),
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
    let tags: Tags = Arc::default();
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
            .fallback(axum::routing::post(chat))
            .with_state(Arc::clone(&tags));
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
        // The search model has its own key: the search tool reads its credential from this file before each call.
        let toml_text = format!(
            r#"[mcp_servers.{MCP_SERVER}]
url = "{mcp_origin}/mcp"
[models]
web_search = "a7-search"
[model.a7-search]
model = "a7-search"
base_url = "{model_origin}/v1"
api_key = "a7-key"
api_backend = "responses"
context_window = 200000
"#
        );
        std::fs::write(fuigo_home.join("config.toml"), &toml_text)
            .expect("write the MCP declaration");

        let mut config = fuigo_shell::agent::config::Config::default();
        let search = fuigo_shell::agent::config::Config::new_from_toml_cfg(
            &toml::from_str(&toml_text).expect("config"),
        )
        .expect("config");
        config.config_models = search.config_models;
        config.web_search_model = search.web_search_model;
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
        // The woken child, the busy child, the workflow's agent and the turns their completions start outlive their prompt.
        let ran = |row: &str| rec.lock().iter().any(|(t, ..)| t == row);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while !ran("report") && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        prompt(&conn, &session, "a7-busy", "A7:busy").await;
        while !ran("hold") && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        prompt(&conn, &session, "a7-steer", "A7:steer").await;
        while !ran("joined") && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        prompt(&conn, &session, "a7-workflow", "A7:workflow").await;
        // The next prompt would report the stopped workflow itself, so the workflow's own completion turn goes first.
        while !ran("workflow-report") && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        prompt(&conn, &session, "a7-search", "A7:search").await;
        prompt(&conn, &session, "a7-spawn-search", "A7:spawn-search").await;
        acp_harness::close_and_release(&conn, &[&session]).await;
    });

    let tags = tags.lock().clone();
    let tagged = |what: &[&str], purpose: &str, agent: &str| {
        let calls: Vec<_> = tags
            .iter()
            .filter(|(call, _)| what.iter().all(|w| call.contains(w)))
            .collect();
        assert!(!calls.is_empty(), "no call matched {what:?}: {tags:#?}");
        let want = format!("fuigo-purpose:{purpose},fuigo-agent:{agent}");
        for (call, tag) in calls {
            assert_eq!(tag, &want, "{call}");
        }
    };
    tagged(&["turn ", "A7:direct"], "answer", "main");
    tagged(&["search ", "a7 main search"], "web_search", "main");
    for child in [
        "echo:direct",
        "mid",
        "echo:grand",
        "idle",
        "echo:workflow",
        "child-search",
    ] {
        let marker = format!("A7:{child}");
        tagged(&["turn ", &marker], "answer", "subagent");
        tagged(&["title ", &marker], "title", "subagent");
    }
    tagged(&["search ", "a7 child search"], "web_search", "subagent");

    let seen = calls.lock().clone();
    let mut mismatches = Vec::new();
    for (row, root) in [
        ("direct", "a7-direct"),
        ("grand", "a7-nested"),
        ("woken", "a7-wake2"),
        ("report", "a7-wake2"),
        ("hold", "a7-busy"),
        ("joined", "a7-busy"),
        ("workflow", "a7-workflow"),
        ("workflow-report", "a7-workflow"),
    ] {
        if !seen.iter().any(|(t, ..)| t == row) {
            mismatches.push(format!("{row}: no tools/call reached the fixture"));
        }
        for (_, prompt_id, origin) in seen.iter().filter(|(t, ..)| t == row) {
            if origin != &json!(root) {
                mismatches.push(format!("{row}: originPromptId {origin}, want \"{root}\""));
            }
            // The internal turn's own id, never the client prompt's.
            if !prompt_id.is_string() || prompt_id == &json!(root) {
                mismatches.push(format!(
                    "{row}: promptId {prompt_id} is not the turn's own id"
                ));
            }
        }
    }
    let turn_of = |row: &str| seen.iter().find(|(t, ..)| t == row).map(|(_, id, _)| id);
    if turn_of("joined") != turn_of("hold") {
        mismatches.push("joined: the message did not join the running turn".to_string());
    }
    assert!(
        mismatches.is_empty(),
        "subagent tools/call origins:\n{}\nall calls: {seen:?}",
        mismatches.join("\n")
    );
}
