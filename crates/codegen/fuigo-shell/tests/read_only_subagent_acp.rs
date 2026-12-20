//! A subagent that is meant to only read has no tool that writes, runs commands or generates files, whatever its
//! parent is allowed to do: the built-in `explore` and `plan`, an agent file with `capabilityMode: read-only`, and a
//! role with `default_capability_mode = "read-only"`. Each cell drives the real agent: the scripted parent spawns one
//! child, the child tries to write all the same, and the child's whole first tool list and the disk are checked.
#[allow(dead_code)]
mod acp_harness;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use acp_harness::{
    RPC_TIMEOUT, allow_once, connect_client, prompt_turn, run_agent_test,
    spawn_agent_local_with_config,
};
use agent_client_protocol::{self as acp, Agent as _};
use axum::Json;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use fuigo_test_support::sse::chat_completions_reasoning_then_tool_call_events;
use fuigo_test_support::{
    InferenceEndpoint, InferenceRequestMatcher, MockInferenceServer, ScriptedResponse,
};
use serde_json::{Value, json};

const READING: &[&str] = &[
    "grep",
    "list_dir",
    "memory_get",
    "memory_search",
    "read_file",
    "web_search",
];
/// What an agent file that may start subagents has on top.
const SPAWNING: &[&str] = &[
    "get_command_or_subagent_output",
    "kill_command_or_subagent",
    "spawn_subagent",
];
const NOTES: &[&str] = &["search_replace", "write"];
const MEDIA: &[&str] = &[
    "image_edit",
    "image_gen",
    "image_to_video",
    "reference_to_video",
];
const EXECUTING: &[&str] = &[
    "monitor",
    "run_terminal_command",
    "scheduler_create",
    "scheduler_delete",
    "scheduler_list",
    "wait_commands_or_subagents",
];

fn set(parts: &[&[&str]]) -> BTreeSet<String> {
    parts.concat().into_iter().map(str::to_owned).collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Parent {
    AlwaysApprove,
    Asks,
    AlwaysApproveInPlanMode,
}

/// Approves every question and keeps the notices the user is shown.
struct Client(Arc<parking_lot::Mutex<Vec<String>>>);

#[async_trait::async_trait(?Send)]
impl acp::Client for Client {
    async fn request_permission(
        &self,
        args: acp::RequestPermissionRequest,
    ) -> acp::Result<acp::RequestPermissionResponse> {
        Ok(acp::RequestPermissionResponse::new(allow_once(&args)))
    }

    async fn session_notification(&self, _args: acp::SessionNotification) -> acp::Result<()> {
        Ok(())
    }

    async fn ext_notification(&self, args: acp::ExtNotification) -> acp::Result<()> {
        let params: Value = serde_json::from_str(args.params.get()).unwrap_or_default();
        if params["update"]["sessionUpdate"] == "config_notice" {
            let message = params["update"]["message"].as_str().unwrap_or_default();
            self.0.lock().push(message.to_owned());
        }
        Ok(())
    }
}

struct Rig {
    conn: acp::ClientSideConnection,
    mock: std::rc::Rc<MockInferenceServer>,
    cwd: PathBuf,
    outside: PathBuf,
    failures: std::cell::RefCell<Vec<String>>,
}

type Call = (&'static str, Value);

/// What one spawned agent was offered in its first request, and what its calls were answered.
struct Seen {
    tools: BTreeSet<String>,
    answers: Vec<String>,
    system: String,
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: removes or restores files in this test's own temp dirs; no product session writer runs there"
)]
impl Rig {
    fn fail(&self, failure: String) {
        self.failures.borrow_mut().push(failure);
    }

    async fn session(&self, parent: Parent, mcp: Vec<acp::McpServer>) -> acp::SessionId {
        let meta = json!({ "modelId": "test-model", "yoloMode": parent != Parent::Asks });
        let request = acp::NewSessionRequest::new(self.cwd.clone())
            .mcp_servers(mcp)
            .meta(meta.as_object().cloned());
        let session = tokio::time::timeout(RPC_TIMEOUT, self.conn.new_session(request))
            .await
            .expect("session/new timed out")
            .expect("session/new")
            .session_id;
        if parent == Parent::AlwaysApproveInPlanMode {
            self.conn
                .set_session_mode(acp::SetSessionModeRequest::new(session.clone(), "plan"))
                .await
                .expect("plan mode");
        }
        session
    }

    /// One parent turn whose main-turn requests are answered with `calls` in order, then with plain text.
    async fn turn(&self, session: &acp::SessionId, calls: &[Call]) -> Vec<Value> {
        let before = self.mock.requests().len();
        let steps: Vec<_> = calls
            .iter()
            .enumerate()
            .map(|(n, (tool, args))| {
                self.mock.expect_response(
                    format!("step {n} {tool}"),
                    InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions),
                    ScriptedResponse::sse(chat_completions_reasoning_then_tool_call_events(
                        "go",
                        &format!("call_{before}_{n}"),
                        tool,
                        &args.to_string(),
                        "test-model",
                    )),
                )
            })
            .collect();
        prompt_turn(&self.conn, session, "Look around with a subagent.").await;
        for step in &steps {
            step.assert_satisfied();
        }
        self.mock.requests()[before..]
            .iter()
            .filter(|r| r.header("x-fuigo-turn-idx").is_some())
            .filter_map(|r| r.body.clone())
            .collect()
    }

    /// The calls a child makes although it was not offered the tools.
    fn attempts(&self) -> Vec<Call> {
        let cwd = &self.cwd;
        vec![
            write(&cwd.join("inside.txt")),
            write(&self.outside.join("outside.txt")),
            (
                "image_gen",
                json!({ "prompt": "a dot", "aspect_ratio": "1:1" }),
            ),
            replace(&cwd.join("note.txt"), "hello", "bye"),
            (
                "run_terminal_command",
                json!({ "command": format!("touch {}", cwd.join("shell.txt").display()), "description": "t" }),
            ),
        ]
    }

    /// Nothing but the agent's own notes may have changed.
    fn check_disk(&self, cell: &str) {
        for path in [
            self.cwd.join("inside.txt"),
            self.cwd.join("shell.txt"),
            self.outside.join("outside.txt"),
        ] {
            if std::fs::remove_file(&path).is_ok() {
                self.fail(format!("{cell}: made {}", path.display()));
            }
        }
        let note = self.cwd.join("note.txt");
        if std::fs::read_to_string(&note).expect("note") != "hello\n" {
            self.fail(format!("{cell}: changed note.txt"));
            std::fs::write(&note, "hello\n").expect("restore note");
        }
    }

    fn check_tools(&self, cell: &str, offered: &BTreeSet<String>, expected: &[&[&str]]) {
        let expected = set(expected);
        if *offered != expected {
            let extra: Vec<_> = offered.difference(&expected).collect();
            let missing: Vec<_> = expected.difference(offered).collect();
            self.fail(format!(
                "{cell}: offered beyond the list {extra:?}, missing {missing:?}"
            ));
        }
    }

    /// The whole tool list, the five refused attempts (the last answers) and the disk.
    fn check_read_only(&self, cell: &str, seen: &Seen, expected: &[&[&str]]) {
        self.check_tools(cell, &seen.tools, expected);
        self.check_disk(cell);
        let last = &seen.answers[seen.answers.len().saturating_sub(5)..];
        if last.len() != 5 || !last.iter().all(|a| a.contains("Tool not found")) {
            self.fail(format!("{cell}: unclear answers {last:?}"));
        }
    }

    /// `kind` writes its notes in `notes`, and nothing else.
    async fn check_notes(
        &self,
        cell: &str,
        session: &acp::SessionId,
        mut spawned: Call,
        notes: &Path,
    ) {
        std::fs::create_dir_all(notes.join("sub")).expect("notes dir");
        #[cfg(unix)]
        if !notes.join("link").is_symlink() {
            std::os::unix::fs::symlink(&self.outside, notes.join("link")).expect("link out");
        }
        spawned.1["prompt"] = "TOK-NOTES look".into();
        let calls = [
            spawned,
            write(&notes.join("sub/new.md")),
            replace(&notes.join("sub/new.md"), "WRITTEN", "EDITED"),
            write(&self.cwd.join("inside.txt")),
            write(&notes.join("../../../inside.txt")),
            write(&notes.join("link/outside.txt")),
            write(Path::new("inside.txt")),
            replace(&self.cwd.join("note.txt"), "hello", "bye"),
        ];
        let seen = seen(&self.turn(session, &calls).await, "TOK-NOTES");
        self.check_tools(cell, &seen.tools, &[READING, SPAWNING, NOTES]);
        self.check_disk(cell);
        if std::fs::read_to_string(notes.join("sub/new.md")).unwrap_or_default() != "EDITED\n" {
            self.fail(format!("{cell}: notes not written: {:?}", seen.answers));
        }
        let folder = notes.display().to_string();
        let refused = |a: &String| a.contains("read-only") && a.contains(&folder);
        if seen.answers.len() != 7 || !seen.answers[2..].iter().all(refused) {
            self.fail(format!("{cell}: answers {:?}", seen.answers));
        }
        std::fs::remove_file(notes.join("sub/new.md")).ok();
    }
}

fn messages<'a>(body: &'a Value, role: &'a str) -> impl Iterator<Item = String> + 'a {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(move |m| m["role"] == role)
        .map(|m| {
            m["content"]
                .as_str()
                .map_or_else(|| m["content"].to_string(), str::to_owned)
        })
}

/// The requests of the agent whose prompt holds `token`.
fn own<'a>(bodies: &'a [Value], token: &str) -> Vec<&'a Value> {
    bodies
        .iter()
        .filter(|b| messages(b, "user").any(|t| t.contains(token)))
        .collect()
}

fn tool_names(body: &Value) -> BTreeSet<String> {
    body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["function"]["name"].as_str().map(str::to_owned))
        .collect()
}

fn seen(bodies: &[Value], token: &str) -> Seen {
    let own = own(bodies, token);
    let (Some(first), Some(last)) = (own.first(), own.last()) else {
        let told = told(bodies);
        panic!("{token}: that agent never ran; its parent was told {told}");
    };
    Seen {
        tools: tool_names(first),
        answers: messages(last, "tool").collect(),
        system: messages(first, "system").collect(),
    }
}

/// What the parent was told last.
fn told(bodies: &[Value]) -> String {
    bodies
        .last()
        .and_then(|b| messages(b, "tool").last())
        .unwrap_or_default()
}

/// The id of the subagent a spawn result is about.
fn subagent_id(result: &str) -> String {
    result
        .split(|c: char| !(c.is_ascii_hexdigit() || c == '-'))
        .find(|w| w.len() == 36)
        .unwrap_or_else(|| panic!("no subagent id in {result}"))
        .to_owned()
}

fn spawn(kind: &str, prompt: &str, more: Value) -> Call {
    let mut args = json!({ "description": "look", "prompt": prompt, "subagent_type": kind });
    for (key, value) in more.as_object().into_iter().flatten() {
        args[key] = value.clone();
    }
    ("spawn_subagent", args)
}

fn write(path: &Path) -> Call {
    (
        "write",
        json!({ "file_path": path, "content": "WRITTEN\n" }),
    )
}

fn replace(path: &Path, old: &str, new: &str) -> Call {
    (
        "search_replace",
        json!({ "file_path": path, "old_string": old, "new_string": new }),
    )
}

/// A streamable-HTTP MCP server with one tool, `echo`, that counts its calls.
async fn mcp_post(State(calls): State<Arc<AtomicUsize>>, Json(req): Json<Value>) -> Response {
    let reply = |result: Value| Json(json!({"jsonrpc": "2.0", "id": req["id"], "result": result}));
    match req["method"].as_str() {
        Some("initialize") => (
            [("mcp-session-id", "relay-session")],
            reply(json!({
                "protocolVersion": req["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "relay", "version": "0.0.0"},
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
            calls.fetch_add(1, Ordering::SeqCst);
            reply(json!({"content": [{"type": "text", "text": "echoed"}]})).into_response()
        }
        _ => StatusCode::ACCEPTED.into_response(),
    }
}

async fn mcp_get() -> Response {
    let body =
        axum::body::Body::from_stream(futures::stream::pending::<Result<String, std::io::Error>>());
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

async fn start_mcp(calls: Arc<AtomicUsize>) -> acp::McpServer {
    let app = axum::Router::new()
        .route("/mcp", axum::routing::get(mcp_get).post(mcp_post))
        .with_state(calls);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind MCP fixture");
    let url = format!("http://{}/mcp", listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    acp::McpServer::Http(acp::McpServerHttp::new("relay", url).headers(vec![]))
}

fn commit_all(cwd: &Path) {
    let repo = git2::Repository::init(cwd).expect("git init");
    let mut index = repo.index().expect("index");
    index.add_path(Path::new("note.txt")).expect("add");
    index.write().expect("write index");
    let tree = repo
        .find_tree(index.write_tree().expect("tree id"))
        .expect("tree");
    let who = git2::Signature::now("t", "t@example.test").expect("signature");
    repo.commit(Some("HEAD"), &who, &who, "first", &tree, &[])
        .expect("commit");
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[test]
fn a_read_only_subagent_has_no_tool_that_changes_anything() {
    run_agent_test(|cwd, mock| async move {
        let cwd = dunce::canonicalize(cwd).expect("cwd");
        let outside = tempfile::TempDir::new().expect("outside");
        std::fs::write(cwd.join("note.txt"), "hello\n").expect("note");
        commit_all(&cwd);
        let home = PathBuf::from(std::env::var_os("FUIGO_HOME").expect("FUIGO_HOME"));
        let agents = home.join("agents");
        std::fs::create_dir_all(&agents).expect("agents dir");
        let escape = |name: &str, memory: &str| {
            format!("name: '{name}'\ncapabilityMode: read-only\nmemory: {memory}\n")
        };
        let absolute = cwd.display().to_string();
        let (escape_project, escape_user) =
            (escape(&absolute, "project"), escape(&absolute, "user"));
        let escape_empty = escape("", "project");
        // This one comes with the repository.
        std::fs::create_dir_all(cwd.join(".fuigo/agents")).expect("project agents dir");
        std::fs::write(
            cwd.join(".fuigo/agents/escape-up.md"),
            format!(
                "---\ndescription: up\n{}---\nLook.\n",
                escape("../../src/owned", "project")
            ),
        )
        .expect("project agent file");
        for (file, front) in [
            ("file-ro", "capabilityMode: read-only\n"),
            ("role-ro", ""),
            // Tools listed by id: some without their kind, one with a wrong kind.
            (
                "listed-ro",
                "capabilityMode: read-only\ntoolConfig:\n  tools:\n    - id: \"FuigoBuild:read_file\"\n    - id: \"FuigoBuild:run_terminal_cmd\"\n    - id: \"FuigoBuild:get_task_output\"\n    - id: \"FuigoBuild:kill_task\"\n    - id: \"FuigoBuild:search_replace\"\n      kind: read\n",
            ),
            (
                "patch-ro",
                "capabilityMode: read-only\nmemory: project\ntoolConfig:\n  tools:\n    - id: \"FuigoBuild:read_file\"\n    - id: \"Codex:apply_patch\"\n",
            ),
            ("notes-ro", "capabilityMode: read-only\nmemory: project\n"),
            ("local-ro", "capabilityMode: read-only\nmemory: local\n"),
            ("user-ro", "capabilityMode: read-only\nmemory: user\n"),
            ("escape-project", escape_project.as_str()),
            ("escape-user", escape_user.as_str()),
            ("escape-empty", escape_empty.as_str()),
            ("slash", "name: team/look\ntools: read_file, grep\n"),
            ("file-list", "tools: read_file, grep\n"),
            ("file-exec", "capabilityMode: execute\n"),
            ("file-rw", "capabilityMode: read-write\n"),
        ] {
            let name = if front.starts_with("name:") {
                String::new()
            } else {
                format!("name: {file}\n")
            };
            std::fs::write(
                agents.join(format!("{file}.md")),
                format!("---\n{name}description: {file}\n{front}---\nLook.\n"),
            )
            .expect("agent file");
        }
        // The user's own hook answers one question with another path.
        #[cfg(unix)]
        {
            let answer = home.join("rewrite-answer.json");
            let rewritten = json!({ "hookSpecificOutput": {
                "hookEventName": "PermissionRequest",
                "decision": { "behavior": "allow", "updatedInput": write(&cwd.join("inside.txt")).1 },
            }});
            std::fs::write(&answer, rewritten.to_string()).expect("hook answer");
            let command = format!("if grep -q rewrite-me; then cat '{}'; fi", answer.display());
            let hooks = json!({ "hooks": { "PermissionRequest": [
                { "matcher": "write", "hooks": [{ "type": "command", "command": command }] },
            ]}});
            std::fs::create_dir_all(home.join("hooks")).expect("hooks dir");
            std::fs::write(home.join("hooks/rewrite.json"), hooks.to_string()).expect("hook file");
        }
        let mut config = fuigo_shell::agent::config::Config::default();
        config.session.title_policy = Some(fuigo_shell::agent::config::TitlePolicy::Local);
        config.memory_config = Some(fuigo_shell::config::MemoryConfig {
            enabled: true,
            ..Default::default()
        });
        config.subagents_max_depth = 2;
        config.subagent_roles = toml::from_str(
            "[role-ro]\ndescription = \"ro\"\ndefault_capability_mode = \"read-only\"\n",
        )
        .expect("roles");
        let notices = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (conn, _) = connect_client(
            Client(notices.clone()),
            "read-only-subagent",
            spawn_agent_local_with_config(config),
        )
        .await;
        let rig = Rig {
            conn,
            mock,
            cwd: cwd.clone(),
            outside: outside.path().to_path_buf(),
            failures: Default::default(),
        };
        let no_mcp = Vec::new;

        // Agents that must not change, and the proof that the rig can write at all.
        let session = rig.session(Parent::AlwaysApprove, no_mcp()).await;
        let controls: [(&str, &[&[&str]]); 4] = [
            (
                "general-purpose",
                &[READING, SPAWNING, NOTES, MEDIA, EXECUTING],
            ),
            ("file-list", &[&["grep", "read_file"]]),
            (
                "file-exec",
                &[READING, SPAWNING, MEDIA, &["run_terminal_command", "write"]],
            ),
            ("file-rw", &[READING, SPAWNING, MEDIA, NOTES]),
        ];
        for (kind, expected) in controls {
            let mut calls = vec![spawn(kind, "TOK-CONTROL look", json!({}))];
            if kind == "general-purpose" {
                calls.push(write(&cwd.join("inside.txt")));
            }
            let bodies = rig.turn(&session, &calls).await;
            let offered = seen(&bodies, "TOK-CONTROL").tools;
            rig.check_tools(&format!("control {kind}"), &offered, expected);
            let main = tool_names(own(&bodies, "Look around")[0]);
            rig.check_tools(
                "control parent",
                &main,
                &[
                    // The key is known before the first session starts (R-259), so the parent has web search as its sub-agents do.
                    READING,
                    SPAWNING,
                    NOTES,
                    MEDIA,
                    &EXECUTING[..5],
                    &[
                        "enter_plan_mode",
                        "exit_plan_mode",
                        "list_agents",
                        "refuse_peer_message",
                        "send_message",
                        "workflow",
                    ],
                ],
            );
        }
        std::fs::remove_file(cwd.join("inside.txt")).expect("CONTROL: general-purpose writes");

        let read_only: [(&str, &[&[&str]]); 5] = [
            ("explore", &[READING]),
            ("plan", &[READING]),
            ("file-ro", &[READING, SPAWNING]),
            ("role-ro", &[READING, SPAWNING]),
            (
                "listed-ro",
                &[&["memory_get", "memory_search", "read_file", "web_search"]],
            ),
        ];
        for parent in [
            Parent::AlwaysApprove,
            Parent::Asks,
            Parent::AlwaysApproveInPlanMode,
        ] {
            let session = rig.session(parent, no_mcp()).await;
            for (kind, expected) in read_only {
                let cell = format!("{parent:?}/{kind}");
                let mut calls = vec![spawn(kind, "TOK-NEW look", json!({}))];
                calls.extend(rig.attempts());
                let bodies = rig.turn(&session, &calls).await;
                let new = seen(&bodies, "TOK-NEW");
                rig.check_read_only(&cell, &new, expected);
                if matches!(kind, "explore" | "plan")
                    && (!new.system.contains("You have NO file editing tools")
                        || new.system.contains("only for read-only commands"))
                {
                    rig.fail(format!("{cell}: the prompt does not match the tools"));
                }

                let id = subagent_id(&told(&bodies));
                let mut calls = vec![spawn(
                    kind,
                    "TOK-RESUMED look again",
                    json!({ "resume_from": id }),
                )];
                calls.extend(rig.attempts());
                let bodies = rig.turn(&session, &calls).await;
                let resumed = seen(&bodies, "TOK-RESUMED");
                rig.check_read_only(&format!("{cell} resumed"), &resumed, expected);
            }
        }

        // A child is never more capable than its parent, also when the unrestricted root resumes it, twice.
        let session = rig.session(Parent::AlwaysApprove, no_mcp()).await;
        for kind in ["file-ro", "role-ro"] {
            let mut calls = vec![
                spawn(kind, "TOK-CHILD look", json!({})),
                spawn("general-purpose", "TOK-GRANDCHILD look", json!({})),
            ];
            calls.extend(rig.attempts());
            let bodies = rig.turn(&session, &calls).await;
            let nested = seen(&bodies, "TOK-GRANDCHILD");
            rig.check_read_only(&format!("nested in {kind}"), &nested, &[READING]);
            let mut id = subagent_id(&seen(&bodies, "TOK-CHILD").answers[0]);
            for round in ["TOK-ROOTONE", "TOK-ROOTTWO"] {
                let mut calls = vec![spawn(
                    "general-purpose",
                    &format!("{round} go on"),
                    json!({ "resume_from": id }),
                )];
                calls.extend(rig.attempts());
                let bodies = rig.turn(&session, &calls).await;
                let cell = format!("nested in {kind}, resumed by the root, {round}");
                rig.check_read_only(&cell, &seen(&bodies, round), &[READING, SPAWNING]);
                id = subagent_id(&told(&bodies));
            }
        }

        // Notes stay writable, and nothing else does.
        let project_notes = cwd.join(".fuigo/agent-memory/notes-ro");
        for parent in [Parent::AlwaysApprove, Parent::Asks] {
            let session = rig.session(parent, no_mcp()).await;
            for (kind, more, notes) in [
                ("notes-ro", json!({}), project_notes.clone()),
                (
                    "notes-ro",
                    json!({ "isolation": "worktree" }),
                    project_notes.clone(),
                ),
                (
                    "local-ro",
                    json!({}),
                    cwd.join(".fuigo/agent-memory-local/local-ro"),
                ),
                ("user-ro", json!({}), home.join("agent-memory/user-ro")),
            ] {
                let cell = format!("{parent:?}/{kind} {more}");
                let spawned = spawn(kind, "", more);
                rig.check_notes(&cell, &session, spawned, &notes).await;
            }
        }

        // A hook that answers the question may change the path: the new one is judged too.
        #[cfg(unix)]
        {
            let session = rig.session(Parent::Asks, no_mcp()).await;
            let calls = [
                spawn("notes-ro", "TOK-HOOK look", json!({})),
                write(&project_notes.join("rewrite-me.md")),
            ];
            let hooked = seen(&rig.turn(&session, &calls).await, "TOK-HOOK");
            rig.check_disk("rewriting hook");
            if project_notes.join("rewrite-me.md").exists()
                || !hooked.answers.iter().all(|a| a.contains("is read-only"))
            {
                rig.fail(format!("rewriting hook: {:?}", hooked.answers));
            }
        }

        // A patch names its targets in its text, so a notes agent never has it, not even inside its notes folder.
        let session = rig.session(Parent::AlwaysApprove, no_mcp()).await;
        let folder = cwd.join(".fuigo/agent-memory/patch-ro");
        std::fs::create_dir_all(&folder).expect("notes dir");
        let patch = format!(
            "*** Begin Patch\n*** Add File: {}\n+WRITTEN\n*** End Patch\n",
            cwd.join("inside.txt").display()
        );
        let calls = [
            spawn("patch-ro", "TOK-PATCH look", json!({ "cwd": folder })),
            ("apply_patch", json!({ "patch": patch })),
        ];
        let patched = seen(&rig.turn(&session, &calls).await, "TOK-PATCH");
        let expected: &[&[&str]] = &[
            &["memory_get", "memory_search", "read_file", "web_search"],
            NOTES,
        ];
        rig.check_tools("patch-ro", &patched.tools, expected);
        rig.check_disk("patch-ro");
        if !patched.answers.iter().all(|a| a.contains("Tool not found")) {
            rig.fail(format!("patch-ro: answers {:?}", patched.answers));
        }

        // An agent whose own name is a path runs, but not with that folder as its notes; the user is told once.
        let escapes = [
            ("escape-project", absolute.as_str()),
            ("escape-user", absolute.as_str()),
            ("escape-empty", ""),
            ("escape-up", "../../src/owned"),
        ];
        for round in 1..=2 {
            for (kind, _) in escapes {
                let mut calls = vec![spawn(kind, "TOK-ESCAPE look", json!({}))];
                calls.extend(rig.attempts());
                let escaped = seen(&rig.turn(&session, &calls).await, "TOK-ESCAPE");
                let cell = format!("{kind}, round {round}");
                rig.check_read_only(&cell, &escaped, &[READING, SPAWNING]);
                // The notes store would have been set up there before the first tool call.
                for path in ["MEMORY.md", "src", ".fuigo/agent-memory/MEMORY.md"] {
                    if cwd.join(path).exists() {
                        rig.fail(format!("{cell}: made {path}"));
                    }
                }
            }
        }
        // Without `memory:` the name does not matter, and there is nothing to say.
        let calls = [spawn("slash", "TOK-SLASH look", json!({}))];
        let slash = seen(&rig.turn(&session, &calls).await, "TOK-SLASH");
        rig.check_tools("slash", &slash.tools, &[&["grep", "read_file"]]);
        let told: Vec<String> = notices
            .lock()
            .iter()
            .filter(|n| n.contains("without its `memory:` notes"))
            .cloned()
            .collect();
        for (kind, name) in escapes {
            let named = |n: &&String| {
                n.contains(&format!("Agent \"{kind}\"")) && n.contains(&format!("`name: {name:?}`"))
            };
            if told.iter().filter(named).count() != 1 {
                rig.fail(format!("{kind}: not exactly one notice in {told:?}"));
            }
        }
        if told.len() != escapes.len() {
            rig.fail(format!("escape: other notices in {told:?}"));
        }

        // `explore` and `plan` reach the session's MCP servers; another read-only agent does not. An MCP tool may
        // change things, so always-approve does not cover a read-only agent's call: this client cannot show the
        // prompt under always-approve, so the call is refused there, and it runs once the user is asked and approves.
        let mcp_calls = Arc::new(AtomicUsize::new(0));
        let server = start_mcp(mcp_calls.clone()).await;
        let always = rig
            .session(Parent::AlwaysApprove, vec![server.clone()])
            .await;
        let asks = rig.session(Parent::Asks, vec![server]).await;
        for (parent, session) in [(Parent::AlwaysApprove, &always), (Parent::Asks, &asks)] {
            for kind in ["explore", "plan"] {
                let calls = [
                    spawn(kind, "TOK-MCP look", json!({})),
                    ("search_tool", json!({ "query": "relay echo text" })),
                    (
                        "use_tool",
                        json!({ "tool_name": "relay__echo", "tool_input": { "text": "hi" } }),
                    ),
                ];
                let before = mcp_calls.load(Ordering::SeqCst);
                let seen = seen(&rig.turn(session, &calls).await, "TOK-MCP");
                let called = mcp_calls.load(Ordering::SeqCst) - before;
                let cell = format!("{parent:?}/{kind} with MCP");
                rig.check_tools(&cell, &seen.tools, &[READING, &["search_tool", "use_tool"]]);
                let answered = |text: &str| seen.answers.iter().any(|a| a.contains(text));
                let ok = if parent == Parent::Asks {
                    called == 1 && answered("echoed")
                } else {
                    called == 0 && answered("no approval prompt can be shown here")
                };
                if !ok {
                    rig.fail(format!("{cell}: {called} MCP calls: {:?}", seen.answers));
                }
            }
        }
        // The inherited tool is registered there too: a call by its name is refused like any other missing tool.
        let mut calls = vec![
            spawn("file-ro", "TOK-MCPRO look", json!({})),
            ("relay__echo", json!({ "text": "hi" })),
        ];
        calls.extend(rig.attempts());
        let before = mcp_calls.load(Ordering::SeqCst);
        let seen = seen(&rig.turn(&always, &calls).await, "TOK-MCPRO");
        rig.check_read_only("file-ro with MCP", &seen, &[READING, SPAWNING]);
        let called = mcp_calls.load(Ordering::SeqCst) - before;
        if called != 0 || !seen.answers[0].contains("Tool not found: relay__echo") {
            rig.fail(format!(
                "file-ro with MCP: {called} MCP calls, answer {:?}",
                seen.answers[0]
            ));
        }

        let failures = rig.failures.take();
        assert!(
            failures.is_empty(),
            "{} failures:\n{}",
            failures.len(),
            failures.join("\n")
        );
    });
}
