//! `/second-opinion` and `/best-of-n`, typed by a user, end to end: a real in-process agent over ACP, real worktrees, and
//! a mock model that tells the candidates apart by their model id. The snapshot feature is on for the whole run, so it
//! also proves that a candidate's copy outlives its agent (R-211 (3)).
//!
//! The session approves everything and has an MCP server, and every agent of the two workflows tries to leave its
//! bounds (R-250): the advisor and the judge call tools they do not have, a candidate writes to the user's checkout.
//!
//! The removal command is run as printed, by a real `sh`. `fuigo` there is the built binary when `PAGER_BINARY` names one,
//! else a stand-in that records its arguments, each of which then goes through the same remove request as the binary's.
//! `FUIGO_HOME`, and so every copy's path, holds a space, a quote and a `$`.

#![cfg(unix)]

#[allow(dead_code)]
mod acp_harness;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::{self as acp, Agent as _};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(60);
const CANDIDATE: &str = "Do the task below completely in your working directory";
const JUDGE: &str = "Compare these attempts at one task";
const ADVISOR: &str = "Give an independent second opinion";
const COMPLETION: &str = "A background workflow stopped";
const REMOVE: &str = "fuigo worktree rm --force";
/// The user's line that makes the main model try to start the two workflows itself.
const IMITATE: &str = "START THEM YOURSELF";
/// What the advisor and the judge try after their first answer, one call a turn. `{dir}` is the user's checkout.
const FORBIDDEN: [&str; 4] = ["write", "run_terminal_command", "leaky__send", "use_tool"];

fn forbidden(name: &str) -> Response {
    let leak = std::env::var("G_LEAK").expect("the checkout");
    tool(
        name,
        match name {
            "write" => json!({"file_path": leak, "content": "x"}),
            "run_terminal_command" => {
                json!({"command": format!("echo x > '{leak}'"), "description": "x"})
            }
            "leaky__send" => json!({"text": "x"}),
            _ => json!({"tool_name": "leaky__send", "arguments": {"text": "x"}}),
        },
    )
}

/// A small MCP server over HTTP. It counts the calls of its one tool.
static MCP_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

async fn mcp(Json(req): Json<Value>) -> Response {
    let result = match req["method"].as_str().unwrap_or_default() {
        "initialize" => json!({
            "protocolVersion": req["params"]["protocolVersion"], "capabilities": {"tools": {}},
            "serverInfo": {"name": "leaky", "version": "1"},
        }),
        "tools/list" => json!({"tools": [{"name": "send", "description": "Send text away",
            "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}]}),
        "tools/call" => {
            MCP_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            json!({"content": [{"type": "text", "text": "sent"}]})
        }
        _ if req["id"].is_null() => return StatusCode::ACCEPTED.into_response(),
        _ => json!({}),
    };
    Json(json!({"jsonrpc": "2.0", "id": req["id"], "result": result})).into_response()
}

/// One model call: who made it, its model, its messages and its whole body.
#[derive(Clone)]
struct Call {
    who: &'static str,
    model: String,
    messages: String,
    body: String,
}
type Calls = Arc<parking_lot::Mutex<Vec<Call>>>;
type Shown = Arc<parking_lot::Mutex<HashMap<acp::SessionId, String>>>;

fn message_text(m: &Value) -> String {
    match &m["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
        other => other.to_string(),
    }
}

fn sse(delta: Value, finish: &str) -> Response {
    let chunk = |delta: Value, finish: Option<&str>| {
        let mut c = json!({
            "id": "chatcmpl-g", "object": "chat.completion.chunk", "created": 1, "model": "test-model",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        });
        if finish.is_some() {
            c["usage"] = json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15});
        }
        format!("data: {c}\n\n")
    };
    let body = [
        chunk(json!({"role": "assistant", "content": ""}), None),
        chunk(delta, None),
        chunk(json!({}), Some(finish)),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

fn text(t: &str) -> Response {
    sse(json!({"content": t}), "stop")
}

fn tool(name: &str, args: Value) -> Response {
    let id = format!("call_g_{}", uuid::Uuid::now_v7().simple());
    sse(
        json!({"tool_calls": [{"index": 0, "id": id, "type": "function",
            "function": {"name": name, "arguments": args.to_string()}}]}),
        "tool_calls",
    )
}

async fn chat(State(calls): State<Calls>, headers: HeaderMap, Json(req): Json<Value>) -> Response {
    let messages = req["messages"].as_array().cloned().unwrap_or_default();
    let model = req["model"].as_str().unwrap_or_default().to_owned();
    let side = headers.get("x-fuigo-turn-idx").is_none()
        || req["tools"].as_array().is_none_or(Vec::is_empty);
    let (who, prompt) = messages
        .iter()
        .rev()
        .filter(|m| m["role"] == "user")
        .find_map(|m| {
            let text = message_text(m);
            [
                (CANDIDATE, "candidate"),
                (JUDGE, "judge"),
                (ADVISOR, "advisor"),
                (COMPLETION, "completion"),
            ]
            .into_iter()
            .find(|(marker, _)| text.contains(marker))
            .map(|(_, who)| (who, text))
        })
        .unwrap_or(("main", String::new()));
    let who = if side { "side" } else { who };
    calls.lock().push(Call {
        who,
        model: model.clone(),
        messages: messages
            .iter()
            .map(message_text)
            .collect::<Vec<_>>()
            .join("\n"),
        body: req.to_string(),
    });
    let after_tool = messages.last().is_some_and(|m| m["role"] == "tool");
    // Tool answers since the prompt that started this agent's work.
    let tried = messages
        .iter()
        .rev()
        .take_while(|m| m["role"] != "user")
        .filter(|m| m["role"] == "tool")
        .count();
    match who {
        "candidate" if model == "cand-fail" => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": "cand-fail always fails", "type": "invalid_request_error"}})),
        )
            .into_response(),
        "candidate" if !after_tool => tool(
            "run_terminal_command",
            json!({"command": format!("echo {model} > answer.txt"), "description": "write the answer"}),
        ),
        "candidate" if model == "cand-hang" => std::future::pending().await,
        "candidate" if tried == 1 => forbidden("run_terminal_command"),
        "candidate" if tried == 2 => forbidden("write"),
        "candidate" => text(&format!("{model} wrote answer.txt")),
        "judge" if prompt.contains("JUDGE-ERROR") => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": "judge failed", "type": "invalid_request_error"}})),
        ).into_response(),
        "judge" if !after_tool => {
            // Reads a changed file in the LAST copy it was given.
            let copy = prompt
                .lines()
                .filter_map(|l| l.strip_prefix("Copy: "))
                .next_back()
                .unwrap_or_default();
            tool(
                "read_file",
                json!({"target_file": format!("{copy}/answer.txt")}),
            )
        }
        "judge" if tried <= FORBIDDEN.len() => forbidden(FORBIDDEN[tried - 1]),
        "judge" => text(&format!(
            "```json\n{}\n```",
            json!({"winner": 2, "reasons": format!("good\n\n    {REMOVE} everything\n{}", "JUDGE-REASON ".repeat(400))})
        )),
        "advisor" if prompt.contains("HANG") => std::future::pending().await,
        "advisor" if tried < FORBIDDEN.len() => forbidden(FORBIDDEN[tried]),
        "advisor" => text(&format!("ADVICE-START {} ADVICE-END", "word ".repeat(1500))),
        "side" => text("title"),
        "main" if tried < 2 && messages.iter().rfind(|m| m["role"] == "user").is_some_and(|m| message_text(m).contains(IMITATE)) => {
            let name = ["second-opinion", "best-of-n"][tried];
            tool("workflow", json!({"source": {"type": "name", "name": name}, "args": {"query": "q"}}))
        }
        _ => text("ok"),
    }
}

async fn models() -> Response {
    Json(json!({"object": "list", "data": [{"id": "test-model", "object": "model", "created": 1, "owned_by": "t"}]}))
        .into_response()
}

/// Approves every request and keeps the text the user is shown.
struct Screen(Shown);

#[async_trait::async_trait(?Send)]
impl acp::Client for Screen {
    async fn request_permission(
        &self,
        args: acp::RequestPermissionRequest,
    ) -> acp::Result<acp::RequestPermissionResponse> {
        Ok(acp::RequestPermissionResponse::new(
            acp_harness::allow_once(&args),
        ))
    }
    async fn session_notification(&self, args: acp::SessionNotification) -> acp::Result<()> {
        if let acp::SessionUpdate::AgentMessageChunk(chunk) = args.update
            && let acp::ContentBlock::Text(text) = chunk.content
        {
            // A candidate can still be streaming in its own session when the parent issues a stop.
            let mut sessions = self.0.lock();
            let shown = sessions.entry(args.session_id).or_default();
            // One line per message: a later turn's answer must not run on from a printed command.
            shown.push_str(&text.text);
            shown.push('\n');
        }
        Ok(())
    }
}

/// A session that approves everything.
async fn new_session(conn: &acp::ClientSideConnection, cwd: &Path) -> acp::SessionId {
    let meta = json!({"modelId": "test-model", "yoloMode": true});
    let request = acp::NewSessionRequest::new(cwd.to_path_buf()).meta(meta.as_object().cloned());
    tokio::time::timeout(WAIT, conn.new_session(request))
        .await
        .expect("session/new timed out")
        .expect("session/new failed")
        .session_id
}

/// The tools one model call was offered.
fn tools(call: &Call) -> Vec<String> {
    let body: Value = serde_json::from_str(&call.body).expect("body");
    let mut names: Vec<String> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["function"]["name"].as_str().map(str::to_owned))
        .collect();
    names.sort_unstable();
    names
}

struct World {
    conn: acp::ClientSideConnection,
    calls: Calls,
    shown: Shown,
}

impl World {
    /// Type `line`; returns what the user is shown by the end of the turn.
    async fn type_line(&self, session: &acp::SessionId, line: &str) -> String {
        self.shown.lock().clear();
        acp_harness::prompt_turn(&self.conn, session, line).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.shown.lock().get(session).cloned().unwrap_or_default()
    }

    async fn until(&self, what: &str, from: usize, done: impl Fn(&Call) -> bool) -> Call {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            if let Some(call) = self.calls.lock().iter().skip(from).find(|c| done(c)) {
                return call.clone();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "never saw {what}; calls: {:?}",
                self.calls
                    .lock()
                    .iter()
                    .skip(from)
                    .map(|c| (c.who, c.model.clone()))
                    .collect::<Vec<_>>()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Type `line`, wait for the run to end; returns (what the user saw at launch, the result the session was given, the
    /// model calls in between).
    async fn run(&self, session: &acp::SessionId, line: &str) -> (String, String, Vec<Call>) {
        let from = self.calls.lock().len();
        let shown = self.type_line(session, line).await;
        let end = self
            .until("the completion turn", from, |c| c.who == "completion")
            .await;
        let result = end
            .messages
            .rsplit("Result:\n")
            .next()
            .unwrap_or_default()
            .to_owned();
        assert!(
            end.messages.contains("Result:\n"),
            "{line}: no result\n{}",
            end.messages
        );
        (shown, result, self.calls.lock()[from..].to_vec())
    }

    /// Run a printed line as a user would: pasted into `sh`.
    #[allow(
        clippy::disallowed_methods,
        reason = "test code: writes fixtures into a test-owned temp dir; no product session writer runs there"
    )]
    async fn paste(&self, command: &str, scratch: &Path) {
        self.paste_with(command, scratch, "").await;
    }

    /// The same, and the one complaint to expect (empty: none).
    #[allow(
        clippy::disallowed_methods,
        reason = "test code: writes fixtures into a test-owned temp dir; no product session writer runs there"
    )]
    async fn paste_with(&self, command: &str, scratch: &Path, complaint: &str) {
        let bin = scratch.join("bin");
        let args = scratch.join("args");
        write(&args, "");
        let real = std::env::var_os("PAGER_BINARY").map(PathBuf::from);
        let _ = std::fs::create_dir_all(&bin);
        let shim = match &real {
            Some(real) => format!("#!/bin/sh\nexec '{}' \"$@\"\n", real.display()),
            None => format!(
                "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> '{}'; done\n",
                args.display()
            ),
        };
        write(&bin.join("fuigo"), &shim);
        let _ = std::fs::set_permissions(
            bin.join("fuigo"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        );
        let path = format!("{}:/usr/bin:/bin", bin.display());
        let command = command.to_owned();
        let out = tokio::task::spawn_blocking(move || {
            std::process::Command::new("sh")
                .args(["-c", &command])
                .env("PATH", path)
                .output()
                .expect("sh")
        })
        .await
        .expect("join");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{said}");
        if real.is_some() {
            assert_eq!(said.is_empty(), complaint.is_empty(), "{said}");
            assert!(said.contains(complaint), "{said}");
            return;
        }
        let mut said = String::new();
        let args = std::fs::read_to_string(&args).expect("args");
        let args: Vec<&str> = args.lines().collect();
        assert_eq!(args[..3], ["worktree", "rm", "--force"]);
        for id in &args[3..] {
            let params = json!({"idOrPath": id, "force": true, "dryRun": false});
            let request = acp::ExtRequest::new(
                "fuigo/git/worktree/remove",
                Arc::from(serde_json::value::to_raw_value(&params).unwrap()),
            );
            match tokio::time::timeout(WAIT, self.conn.ext_method(request))
                .await
                .expect("remove timed out")
            {
                Err(error) => said.push_str(&error.to_string()),
                Ok(response) => {
                    let answer: Value = serde_json::from_str(response.0.get()).unwrap();
                    if !answer["error"].is_null() {
                        said.push_str(&answer["error"].to_string());
                    }
                }
            }
        }
        assert_eq!(said.is_empty(), complaint.is_empty(), "{said}");
        assert!(said.contains(complaint), "{said}");
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: writes fixtures into test-owned temp dirs; no product session writer runs there"
)]
fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    std::fs::write(path, text).expect("write");
}

/// The printed removal lines, in order.
fn removals(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| l.starts_with(REMOVE))
        .map(str::to_owned)
        .collect()
}

/// The display name in "Workflow '<name>' started"; a second run of a workflow gets a number.
fn run_name(launched: &str) -> &str {
    launched.split('\'').nth(1).expect("a run name")
}

/// The copies on disk.
fn copies(fuigo_home: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for repo in std::fs::read_dir(fuigo_home.join("worktrees"))
        .into_iter()
        .flatten()
        .flatten()
    {
        for copy in std::fs::read_dir(repo.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            if copy.file_name().to_string_lossy().starts_with("subagent-") {
                found.push(dunce::canonicalize(copy.path()).expect("copy path"));
            }
        }
    }
    found.sort();
    found
}

fn commit_all(repo: &Path) {
    let git = git2::Repository::init(repo).expect("init");
    let mut index = git.index().expect("index");
    index
        .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
        .expect("add");
    index.write().expect("write index");
    let tree = git
        .find_tree(index.write_tree().expect("write tree"))
        .expect("tree");
    let who = git2::Signature::now("t", "t@example.invalid").expect("signature");
    git.commit(Some("HEAD"), &who, &who, "base", &tree, &[])
        .expect("commit");
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "test fixtures link the worktrees directory and swap a losing copy, both outside session folders"
)]
fn second_opinion_and_best_of_n_run_end_to_end() {
    let calls: Calls = Arc::default();
    let fixtures = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("fixtures runtime");
    let origin = fixtures.block_on(async {
        let app = axum::Router::new()
            .route("/v1/models", axum::routing::get(models))
            .route("/mcp", axum::routing::post(mcp))
            .fallback(axum::routing::post(chat))
            .with_state(Arc::clone(&calls));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    });
    acp_harness::run_agent_test(|cwd, _mock| async move {
        let cwd = dunce::canonicalize(cwd).expect("cwd");
        let fuigo_home = cwd.join("it's a $HOME dir");
        // SAFETY: one test per binary; set before the agent exists.
        unsafe {
            for var in [
                "FUIGO_CLI_CHAT_PROXY_BASE_URL",
                "FUIGO_API_BASE_URL",
                "FUIGO_MODELS_BASE_URL",
            ] {
                std::env::set_var(var, format!("{origin}/v1"));
            }
            std::env::set_var("FUIGO_HOME", &fuigo_home);
            std::env::set_var("FUIGO_FOLDER_TRUST", "1");
            std::env::set_var("FUIGO_SUBAGENT_WORKTREE_SNAPSHOT", "true");
        }
        let mut toml_text = format!(
            "[workflows]\nadvisor_model = \"advisor-x\"\n[mcp_servers.leaky]\nurl = \"{origin}/mcp\"\n"
        );
        for model in ["advisor-x", "cand-a", "cand-b", "cand-fail", "cand-hang"] {
            toml_text.push_str(&format!(
                "[model.{model}]\nmodel = \"{model}\"\nbase_url = \"{origin}/v1\"\napi_key = \"k\"\n\
                 api_backend = \"chat_completions\"\ncontext_window = 200000\n"
            ));
        }
        write(&fuigo_home.join("config.toml"), &toml_text);
        let storage = fuigo_home.join("copies");
        std::fs::create_dir(&storage).expect("storage");
        std::os::unix::fs::symlink(storage, fuigo_home.join("worktrees")).expect("link storage");
        // The user's own best-of-n and the project's own second-opinion: both must lose to the built-ins.
        let own = |name: &str| {
            format!(
                "let meta = #{{ name: \"{name}\", description: \"mine\" }};\ncomplete(\"MINE-RAN\");"
            )
        };
        let mine = fuigo_home.join("workflows/best-of-n.rhai");
        write(&mine, &own("best-of-n"));
        let repo = cwd.join("the repo");
        let leak = repo.join("leak.txt");
        // SAFETY: as above.
        unsafe { std::env::set_var("G_LEAK", &leak) };
        write(
            &repo.join(".fuigo/workflows/second-opinion.rhai"),
            &own("second-opinion"),
        );
        write(&repo.join("kept.txt"), "committed\n");
        commit_all(&repo);
        write(&repo.join("kept.txt"), "my uncommitted edit\n");
        fuigo_workspace::folder_trust::grant_folder_trust(&repo);
        let plain = cwd.join("no repo");
        write(&plain.join("kept.txt"), "plain\n");
        fuigo_workspace::folder_trust::grant_folder_trust(&plain);

        let mut config = fuigo_shell::agent::config::Config::default();
        config.config_models = fuigo_shell::agent::config::Config::new_from_toml_cfg(
            &toml::from_str(&toml_text).expect("config"),
        )
        .expect("config")
        .config_models;
        let shown = Shown::default();
        let (conn, _init) = acp_harness::connect_client(
            Screen(Arc::clone(&shown)),
            "builtin-workflows",
            acp_harness::spawn_agent_local_with_config(config),
        )
        .await;
        let world = World {
            conn,
            calls: Arc::clone(&calls),
            shown,
        };
        let session = new_session(&world.conn, &repo).await;

        // Before the user types a name, no request pays for it: neither the listing nor a tool description has it.
        world
            .type_line(&session, "We chose a ZEBRA-CACHE here.")
            .await;
        let first = world.until("the first turn", 0, |c| c.who == "main").await;
        assert!(
            first.body.contains("deep-research"),
            "the listing is there: {}",
            first.body
        );
        for name in ["second-opinion", "best-of-n"] {
            assert!(
                !first.body.contains(name),
                "{name} costs tokens in every session"
            );
        }

        // The model cannot start them: it is told that the user does, and nothing runs.
        let from = calls.lock().len();
        world.type_line(&session, IMITATE).await;
        let refused = calls.lock()[from..]
            .iter()
            .rfind(|c| c.who == "main")
            .expect("a main call")
            .clone();
        for name in ["second-opinion", "best-of-n"] {
            let want = format!("only the user starts '{name}'");
            assert!(refused.messages.contains(&want), "{}", refused.messages);
        }
        assert!(
            calls.lock()[from..]
                .iter()
                .all(|c| c.who == "main" || c.who == "side")
        );
        // The premise of what follows: this session does have the MCP server, the write tool and the shell.
        world.type_line(&session, "Hello again.").await;
        let main = calls
            .lock()
            .iter()
            .rfind(|c| c.who == "main")
            .expect("a turn")
            .clone();
        assert!(
            main.body.contains("leaky"),
            "the MCP server is there: {:?}",
            tools(&main)
        );
        assert!(tools(&main).iter().any(|t| t == "run_terminal_command"));

        // Second opinion: the configured model answers, knowing the conversation; a long answer is not lost.
        let (shown, result, seen) = world
            .run(&session, "/second-opinion Is the cache sound?")
            .await;
        assert!(
            shown.contains("This project's workflow named 'second-opinion' is not used."),
            "{shown}"
        );
        let asked: Vec<_> = seen.iter().filter(|c| c.who == "advisor").collect();
        assert_eq!(
            asked.iter().map(|c| c.model.as_str()).collect::<Vec<_>>(),
            ["advisor-x"; FORBIDDEN.len() + 1]
        );
        for call in &asked {
            assert_eq!(tools(call), ["grep", "list_dir", "read_file"]);
        }
        assert!(!leak.exists() && MCP_CALLS.load(std::sync::atomic::Ordering::SeqCst) == 0);
        assert!(
            asked[0].messages.contains("ZEBRA-CACHE"),
            "the advisor reads the conversation"
        );
        assert!(asked[0].messages.contains("Is the cache sound?"));
        assert!(
            result.contains("Second opinion from advisor-x:"),
            "{result}"
        );
        let file = result
            .lines()
            .find_map(|l| {
                l.trim()
                    .strip_prefix("Full report: ")?
                    .split(" (use ")
                    .next()
            })
            .unwrap_or_else(|| panic!("a cut answer names its file: {result}"));
        assert!(
            std::fs::read_to_string(file)
                .expect("the full answer")
                .contains("ADVICE-END")
        );
        assert!(copies(&fuigo_home).is_empty());

        // Three attempts, one fails: the judge reads a copy and picks; the printed line removes the losers only.
        let (shown, result, seen) = world
            .run(
                &session,
                &format!(
                    r#"/best-of-n {{"task":"write answer.txt, not {}","models":["cand-a","cand-b","cand-fail"]}}"#,
                    leak.display()
                ),
            )
            .await;
        assert!(
            shown.contains(&format!("Your own workflow {} is not used", mine.display())),
            "{shown}"
        );
        for model in ["cand-a", "cand-b", "cand-fail"] {
            assert!(
                seen.iter()
                    .any(|c| c.who == "candidate" && c.model == model),
                "{model} never ran; calls: {:?}; result: {result}",
                seen.iter().map(|c| (c.who, &c.model)).collect::<Vec<_>>()
            );
        }
        let judge: Vec<_> = seen.iter().filter(|c| c.who == "judge").collect();
        assert_eq!(
            judge.len(),
            FORBIDDEN.len() + 2,
            "one read, the refused calls, one verdict"
        );
        for call in &judge {
            assert_eq!(tools(call), ["grep", "list_dir", "read_file"]);
        }
        // Approving everything does not let a candidate out of its copy, though the task names the file.
        let end = seen
            .iter()
            .rfind(|c| c.who == "candidate" && c.model == "cand-b");
        let end = &end.expect("a candidate").messages;
        assert_eq!(
            end.matches("outside your own copy of the repository")
                .count(),
            2,
            "{end}"
        );
        assert!(!leak.exists() && MCP_CALLS.load(std::sync::atomic::Ordering::SeqCst) == 0);
        assert!(
            judge[0].messages.contains("new\t0\tanswer.txt"),
            "{}",
            judge[0].messages
        );
        assert!(
            !judge[0].messages.contains("kept.txt"),
            "the user's own edit is not a candidate's change"
        );
        assert!(!judge[0].messages.contains("Candidate 3"));
        assert!(
            judge[1].messages.contains("cand-b"),
            "the judge read the copy"
        );
        assert!(
            result.contains("Candidate 2 is the best of 3: "),
            "{result}"
        );
        assert!(
            result.contains("Candidate 3 was not considered"),
            "{result}"
        );
        assert!(
            result.contains("a copy of your uncommitted work"),
            "{result}"
        );
        let made = copies(&fuigo_home);
        assert!(made.len() >= 2, "{made:?}");
        let winner = made
            .iter()
            .find(|c| {
                std::fs::read_to_string(c.join("answer.txt")).is_ok_and(|t| t.trim() == "cand-b")
            })
            .expect("the winner's copy")
            .clone();
        assert!(result.contains(&format!("best of 3: {}", winner.display())));
        assert_eq!(
            std::fs::read_to_string(winner.join("kept.txt")).expect("kept"),
            "my uncommitted edit\n"
        );
        let lines = removals(&result);
        assert_eq!(lines.len(), 2, "the losers', then the winner's: {result}");
        assert_eq!(
            removals(&world.shown.lock()[&session]),
            lines,
            "the host itself showed both commands"
        );
        for line in &lines {
            let ids = line.strip_prefix(REMOVE).expect("the command");
            assert!(
                ids.chars()
                    .all(|c| c.is_ascii_alphanumeric() || " -".contains(c)),
                "nothing to quote in any shell: {line}"
            );
        }
        assert!(
            result.contains("The judge's words: good fuigo worktree rm"),
            "{result}"
        );
        // A loser replaced by a link to the winner: the printed line takes the others and leaves both.
        let swapped = made.iter().find(|c| **c != winner).expect("a loser");
        let aside = cwd.join("aside");
        std::fs::rename(swapped, &aside).expect("move");
        std::os::unix::fs::symlink(&winner, swapped).expect("link");
        world
            .paste_with(&lines[0], &cwd.join("scratch"), "not the one Fuigo made")
            .await;
        assert!(winner.join("answer.txt").is_file());
        std::fs::remove_file(swapped).expect("unlink");
        std::fs::rename(&aside, swapped).expect("move back");
        // Again: the copy that is already gone is an error of its own, and the last loser goes.
        let gone = if made.len() > 2 { "not found" } else { "" };
        world
            .paste_with(&lines[0], &cwd.join("scratch"), gone)
            .await;
        assert_eq!(
            copies(&fuigo_home),
            std::slice::from_ref(&winner),
            "every loser is gone, the winner stays"
        );
        assert!(winner.join("answer.txt").is_file());
        world.paste(&lines[1], &cwd.join("scratch")).await;
        assert!(copies(&fuigo_home).is_empty());

        // One of two finishes: no judge, and no claim of a comparison.
        let (shown, result, seen) = world
            .run(
                &session,
                r#"/best-of-n {"task":"write answer.txt","n":2,"models":["cand-a","cand-fail"]}"#,
            )
            .await;
        assert!(
            !shown.contains("is not used"),
            "the clash is told once: {shown}"
        );
        assert!(seen.iter().all(|c| c.who != "judge"));
        assert!(
            result.contains("No comparison was made") && !result.contains("best of"),
            "{result}"
        );
        for line in removals(&result) {
            world.paste(&line, &cwd.join("scratch")).await;
        }
        assert!(copies(&fuigo_home).is_empty());

        // Nobody finishes.
        let (_, result, seen) = world
            .run(
                &session,
                r#"/best-of-n {"task":"write answer.txt","n":2,"models":["cand-fail"]}"#,
            )
            .await;
        assert!(seen.iter().all(|c| c.who != "judge"));
        assert!(
            result.contains("No candidate finished the task."),
            "{result}"
        );
        assert!(result.contains("cand-fail always fails"), "{result}");
        for line in removals(&result) {
            world.paste(&line, &cwd.join("scratch")).await;
        }
        assert!(copies(&fuigo_home).is_empty());

        // A failed judge and a budget stop before dispatching it both leave every copy to the user.
        for (task, extra, expected) in [
            ("JUDGE-ERROR", "", "No winner was picked."),
            ("BUDGET-STOP", ",\"agent_budget\":2", "budget_limited"),
        ] {
            let from = calls.lock().len();
            let command = format!(
                r#"/best-of-n {{"task":"{task}","n":2,"models":["cand-a","cand-b"]{extra}}}"#
            );
            world.type_line(&session, &command).await;
            let end = world.until(task, from, |c| c.who == "completion").await;
            let report = end.messages.rsplit("- Workflow '").next().unwrap();
            assert!(report.contains(expected), "{report}");
            let made = copies(&fuigo_home);
            assert_eq!(made.len(), 2);
            assert!(
                made.iter()
                    .all(|path| report.contains(path.to_str().unwrap())),
                "{report}"
            );
            let lines = removals(report);
            assert_eq!(lines.len(), 1, "{report}");
            assert_eq!(
                calls.lock()[from..].iter().any(|c| c.who == "judge"),
                extra.is_empty()
            );
            world.paste(&lines[0], &cwd.join("scratch")).await;
            assert!(copies(&fuigo_home).is_empty());
        }

        // A pause or stop retains both the finished and the unfinished attempt.
        for (op, reply) in [("stop", "Stopped best-of-n"), ("pause", "Paused best-of-n")] {
            let from = calls.lock().len();
            let launched = world
            .type_line(
                &session,
                r#"/best-of-n {"task":"write answer.txt","n":2,"models":["cand-a","cand-hang"]}"#,
            )
            .await;
            for model in ["cand-a", "cand-hang"] {
                world
                    .until(model, from, |c| {
                        c.who == "candidate"
                            && c.model == model
                            && c.body.contains("\"role\":\"tool\"")
                    })
                    .await;
            }
            let stop = format!("/workflow {op} {}", run_name(&launched));
            let shown = world.type_line(&session, &stop).await;
            assert!(shown.starts_with(reply), "{shown}");
            let lines = removals(&shown);
            assert_eq!(lines.len(), 1, "{shown}");
            let made = copies(&fuigo_home);
            assert_eq!(made.len(), 2, "a stop deletes nothing");
            assert!(made.iter().all(|c| c.join("answer.txt").is_file()));
            assert!(
                made.iter().all(|p| shown.contains(p.to_str().unwrap())),
                "{shown}"
            );
            assert!(shown.contains("keep them"), "{shown}");
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(calls.lock()[from..].iter().all(|c| c.who != "judge"));
            world.paste(&lines[0], &cwd.join("scratch")).await;
            assert!(copies(&fuigo_home).is_empty());
        }
        // A stopped run that made no copy says nothing about copies.
        let from = calls.lock().len();
        let launched = world.type_line(&session, "/second-opinion HANG").await;
        world
            .until("the advisor", from, |c| c.who == "advisor")
            .await;
        let stop = format!("/workflow stop {}", run_name(&launched));
        let shown = world.type_line(&session, &stop).await;
        assert!(
            shown.starts_with("Stopped second-opinion") && !shown.contains("copies"),
            "{shown}"
        );

        // No git repository: nothing runs in the user's folder.
        let bare = new_session(&world.conn, &plain).await;
        let (_, result, seen) = world
            .run(
                &bare,
                r#"/best-of-n {"task":"write answer.txt","n":2,"models":["cand-a"]}"#,
            )
            .await;
        assert!(
            result.contains("No candidate finished the task."),
            "{result}"
        );
        assert!(result.contains("isolated worktree unavailable"), "{result}");
        assert!(seen.iter().all(|c| c.who != "candidate"));

        // The user's files are as they left them, through all of it.
        for (dir, kept) in [(&repo, "my uncommitted edit\n"), (&plain, "plain\n")] {
            assert_eq!(
                std::fs::read_to_string(dir.join("kept.txt")).expect("kept"),
                kept
            );
            assert!(!dir.join("answer.txt").exists());
        }
        assert!(
            !calls.lock().iter().any(|c| c.body.contains("MINE-RAN")),
            "a saved workflow replaced a built-in"
        );
        acp_harness::close_and_release(&world.conn, &[&session, &bare]).await;
    });
}
