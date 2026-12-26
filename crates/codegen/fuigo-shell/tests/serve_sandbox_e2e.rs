//! E2E: `agent serve` starts its agent from the thread that took the sandbox, and the agent still saves Fuigo's own
//! files. Each case is this binary again as a subprocess. The strict and minimal cases are kernel-enforced (Linux bwrap
//! + Landlock) and skipped where there is no enforcement, unless it is required.
// Test code: its prints reach a harness, never a user, so the workspace print deny is waived.
#![allow(clippy::print_stdout, clippy::print_stderr)]
#![allow(
    clippy::disallowed_methods,
    reason = "test-owned fixture under the cargo target dir, no session folder"
)]
#![cfg(target_os = "linux")]
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use fuigo_test_support::sse::chat_completions_reasoning_then_tool_call_events;
use fuigo_test_support::{
    InferenceEndpoint, InferenceExpectation, InferenceRequestMatcher, MockInferenceServer,
    MockModelEntry, ScriptedResponse,
};
use futures::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

const ROOT_ENV: &str = "SERVE_E2E_ROOT";
const CASE_ENV: &str = "SERVE_E2E_CASE";
const REQUIRE_ENV: &str = "SANDBOX_E2E_REQUIRE_ENFORCEMENT";
const SECRET: &str = "serve-e2e";

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

fn fail(msg: String) -> ! {
    eprintln!("FAIL: {msg}");
    std::process::exit(1);
}

/// Run `case` in a subprocess with its own home and a local model list.
fn run_case(case: &str) {
    run_case_beside(case, |_, _| {});
}

/// As [`run_case`], with `beside` running in this process, outside the sandbox, at the same time.
fn run_case_beside(case: &str, beside: impl FnOnce(&Path, &MockInferenceServer) + Send) {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("serve-e2e-{case}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    for dir in ["ws", "home", "fh"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let root = dunce::canonicalize(&root).unwrap();
    fs::write(root.join("fh/config.toml"), "\n").unwrap();
    let mock_rt = tokio::runtime::Runtime::new().unwrap();
    let mock = mock_rt
        .block_on(MockInferenceServer::start_with_models(vec![
            MockModelEntry::new("serve-model"),
        ]))
        .unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .env(ROOT_ENV, &root)
        .env(CASE_ENV, case)
        .env("HOME", root.join("home"))
        .env("FUIGO_HOME", root.join("fh"))
        .env("FUIGO_API_KEY", "fake")
        .env("FUIGO_API_BASE_URL", mock.url())
        .env("FUIGO_MODELS_BASE_URL", mock.url())
        .env_remove("FUIGO_AUTH_PATH")
        // It would hide a thread with too small a stack
        .env_remove("RUST_MIN_STACK")
        .current_dir(root.join("ws"))
        .args(["--ignored", "--exact", "--nocapture", "subprocess_entry"]);
    let output = std::thread::scope(|scope| {
        scope.spawn(|| beside(&root, &mock));
        command.output().unwrap()
    });
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let _ = fs::remove_dir_all(&root);
    if stderr.contains("SKIP:") && std::env::var(REQUIRE_ENV).is_err() {
        return;
    }
    assert!(
        output.status.success() && stderr.contains("OK: case passed"),
        "{case} failed ({})\nstderr: {stderr}",
        output.status
    );
}

#[test]
fn the_agent_thread_is_started_by_the_thread_that_took_the_limits() {
    run_case("inherit");
}

#[test]
fn clients_that_leave_during_the_boot_do_not_stop_the_server() {
    run_case("leave");
}

#[test]
fn the_agent_saves_its_own_files_under_strict() {
    run_case("strict");
}

#[test]
fn the_agent_saves_its_own_files_under_minimal() {
    run_case("minimal");
}

#[test]
fn a_session_gets_its_worktree_back_under_strict() {
    run_case("strict-restore");
}

#[test]
fn a_worktree_a_hook_made_is_not_removed_by_path_under_strict() {
    run_case("strict-remove");
}

#[test]
fn a_subagent_resumes_in_its_worktree_under_strict() {
    run_case_beside("strict-resume", |root, mock| {
        let task =
            json!({ "description": "look", "prompt": "look", "subagent_type": "general-purpose" });
        let _first = spawns(mock, "call_first", &task);
        if !appears(&root.join("first-turn")) {
            return;
        }
        // The finished subagent had a worktree, made by a hook
        let session = fs::read_to_string(root.join("first-turn")).unwrap();
        let records = fuigo_test_dir(&root.join("fh/sessions"), &session).join("subagents");
        let id = fs::read_dir(&records).unwrap().next().unwrap().unwrap();
        let id = id.file_name().into_string().unwrap();
        let record = records.join(&id).join("meta.json");
        let mut meta: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        assert_eq!(meta["status"], "completed", "{meta}");
        let tree = root.join("ws/tree");
        fs::create_dir(&tree).unwrap();
        meta["hook_worktree_path"] = json!(tree);
        fs::write(&record, meta.to_string()).unwrap();
        fuigo_fast_worktree::WorktreeDb::open(&root.join("fh"))
            .unwrap()
            .register_hook_path(&tree, &root.join("ws"), None)
            .unwrap();
        let mut again = task.clone();
        again["resume_from"] = json!(id);
        let _second = spawns(mock, "call_second", &again);
        fs::write(root.join("resume"), "").unwrap();
        if !appears(&root.join("second-turn")) {
            return;
        }
        let answers: Vec<_> = mock
            .request_bodies()
            .iter()
            .flat_map(|body| body["messages"].as_array().cloned().unwrap_or_default())
            .filter(|message| message["tool_call_id"] == "call_second")
            .collect();
        let answer = answers.first().expect("the resume was not answered");
        assert!(
            answer.to_string().contains(CHILD_ANSWER),
            "not resumed: {answer}"
        );
    });
}

const CHILD_ANSWER: &str = "SERVE-E2E-ANSWER";

/// The next request of the session is answered with a `spawn_subagent` call.
fn spawns(mock: &MockInferenceServer, id: &str, args: &Value) -> InferenceExpectation {
    mock.set_response(CHILD_ANSWER);
    mock.expect_response(
        id,
        InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions),
        ScriptedResponse::sse(chat_completions_reasoning_then_tool_call_events(
            "go",
            id,
            "spawn_subagent",
            &args.to_string(),
            "serve-model",
        )),
    )
}

/// Wait for `file`; false when the other process ended without it, which its own exit reports.
fn appears(file: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(120);
    while !file.exists() {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// The folder of `session` below the folder of its working directory.
fn fuigo_test_dir(sessions: &Path, session: &str) -> PathBuf {
    fs::read_dir(sessions)
        .unwrap()
        .map(|dir| dir.unwrap().path().join(session))
        .find(|dir| dir.is_dir())
        .expect("no session folder")
}

#[test]
#[ignore = "started by the other tests"]
fn subprocess_entry() {
    let Ok(root) = std::env::var(ROOT_ENV).map(PathBuf::from) else {
        return;
    };
    let case = std::env::var(CASE_ENV).unwrap();
    // As in the release build: a panic on any thread ends the process
    let print = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        print(info);
        std::process::abort();
    }));
    let ws = root.join("ws");
    let profile = match case.as_str() {
        "strict" | "strict-restore" | "strict-remove" | "strict-resume" => {
            Some(fuigo_sandbox::ProfileName::Strict)
        }
        "minimal" => Some(fuigo_sandbox::ProfileName::Minimal),
        _ => None,
    };
    if let Some(profile) = &profile
        && !fuigo_sandbox::is_inside_bwrap()
    {
        match fuigo_sandbox::bwrap_reexec_for_profile(profile, &ws) {
            Some(mut cmd) => {
                use std::os::unix::process::CommandExt;
                fail(format!("bwrap re-exec failed: {}", cmd.exec()));
            }
            None => {
                eprintln!("SKIP: no bwrap re-exec in this build");
                std::process::exit(0);
            }
        }
    }
    // The order of the real start: the runtime and its threads first, then the limits, on the thread that serves
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(2).enable_all();
    let rt = fuigo_tty_utils::runtime::build_with_blocking_pool(&mut builder).unwrap();
    if let Some(profile) = profile {
        let mut sandbox = fuigo_sandbox::SandboxManager::new(profile, &ws);
        if let Err(e) = sandbox.apply(&ws) {
            fail(format!("sandbox apply failed: {e}"));
        }
        if !sandbox.is_applied() {
            eprintln!("SKIP: the sandbox is not enforced in this build");
            std::process::exit(0);
        }
    } else {
        // Threads inherit this flag as they inherit a sandbox, and it can be read back
        // SAFETY: prctl with integer arguments only
        let set = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        assert_eq!(set, 0);
    }
    let bind_addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let serve = fuigo_shell::agent::run_agent_server(
        fuigo_shell::agent::ServerConfig {
            bind_addr,
            secret: SECRET.to_owned(),
        },
        fuigo_shell::agent::config::Config::default(),
    );
    rt.block_on(async {
        // On a worker, like any other client; this thread only serves
        let client = tokio::spawn(async move {
            match case.as_str() {
                "inherit" => inherit(bind_addr).await,
                "leave" => leave(bind_addr).await,
                "strict-restore" => restores(bind_addr, &root).await,
                "strict-remove" => removes(bind_addr, &root).await,
                "strict-resume" => resumes(bind_addr, &root).await,
                _ => saves(bind_addr, &root.join("fh")).await,
            }
        });
        tokio::select! {
            ended = serve => fail(format!("the server ended: {ended:?}")),
            done = client => done.unwrap(),
        }
    });
    eprintln!("OK: case passed");
    std::process::exit(0);
}

async fn connect(addr: SocketAddr) -> Socket {
    let url = format!("ws://{addr}/ws?server-key={SECRET}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match tokio_tungstenite::connect_async(&url).await {
            Ok((socket, _)) => return socket,
            Err(e) if Instant::now() > deadline => fail(format!("no connection: {e}")),
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}

async fn call(socket: &mut Socket, method: &str, params: Value) -> Value {
    let request = json!({ "jsonrpc": "2.0", "id": method, "method": method, "params": params });
    socket
        .send(Message::Text(request.to_string().into()))
        .await
        .unwrap();
    let answer = async {
        while let Some(message) = socket.next().await {
            let Message::Text(text) = message.unwrap() else {
                continue;
            };
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["id"] == method {
                return value;
            }
        }
        fail(format!("{method}: the connection closed"));
    };
    tokio::time::timeout(Duration::from_secs(60), answer)
        .await
        .unwrap_or_else(|_| fail(format!("{method}: no answer")))
}

async fn initialized(addr: SocketAddr) -> Socket {
    let mut socket = connect(addr).await;
    let params = json!({ "protocolVersion": 1, "clientCapabilities": {} });
    let answer = call(&mut socket, "initialize", params).await;
    assert!(answer.get("result").is_some(), "initialize: {answer}");
    socket
}

/// Name (cut at 15 bytes) and `NoNewPrivs` of every thread of this process.
fn threads() -> Vec<(String, bool)> {
    let field = |status: &str, name: &str| {
        let line = status.lines().find_map(|l| l.strip_prefix(name));
        line.unwrap().trim().to_owned()
    };
    fs::read_dir("/proc/self/task")
        .unwrap()
        // A thread may end meanwhile
        .filter_map(|task| fs::read_to_string(task.unwrap().path().join("status")).ok())
        .map(|status| {
            let limited = field(&status, "NoNewPrivs:") == "1";
            (field(&status, "Name:"), limited)
        })
        .collect()
}

async fn inherit(addr: SocketAddr) {
    let before = threads();
    assert!(
        before.iter().any(|(_, limited)| !limited),
        "this process already started with the flag: {before:?}"
    );
    let _socket = initialized(addr).await;
    let now = threads();
    let agents: Vec<_> = now
        .iter()
        .filter(|(name, _)| name == "agent-persisten")
        .collect();
    assert!(
        matches!(agents[..], [(_, true)]),
        "the agent thread is not limited: {now:?}"
    );
}

async fn leave(addr: SocketAddr) {
    // The first of them starts the agent; all are gone before it can answer
    let leaving = (0..8).map(|_| async move { drop(connect(addr).await) });
    futures::future::join_all(leaving).await;
    drop(initialized(addr).await);
    initialized(addr).await;
}

async fn saves(addr: SocketAddr, fh: &Path) {
    let mut socket = initialized(addr).await;
    let gc = json!({ "dryRun": false, "force": false });
    let gc = call(&mut socket, "_fuigo/git/worktree/gc", gc).await;
    let skill = json!({ "path": "/no-such-skill" });
    // Its answer is not checked: a profile may keep `config.toml` itself read-only
    let added = call(&mut socket, "_fuigo/skills/add", skill).await;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut missing = vec!["worktrees.db", "config.toml.lock", "models_cache.json"];
    while !missing.is_empty() && Instant::now() < deadline {
        missing.retain(|name| !fh.join(name).exists());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    eprintln!("worktrees: {gc}\nsettings: {added}");
    if !missing.is_empty() {
        fail(format!("not saved: {missing:?}"));
    }
    assert!(
        gc.get("result").is_some_and(|r| r["error"].is_null()),
        "worktrees: {gc}"
    );
    // The other registry operations answer too
    let mut failed = Vec::new();
    for (method, params) in [
        ("_fuigo/git/worktree/list", json!({})),
        (
            "_fuigo/git/worktree/show",
            json!({ "idOrPath": "no-such-worktree" }),
        ),
        ("_fuigo/git/worktree/db/stats", json!({})),
        ("_fuigo/git/worktree/db/rebuild", json!({})),
    ] {
        let answer = call(&mut socket, method, params).await;
        if !answer.get("result").is_some_and(|r| r["error"].is_null()) {
            failed.push(answer);
        }
    }
    assert!(failed.is_empty(), "worktrees: {failed:#?}");
}

/// Restoring a session makes its missing worktree again; its messages need the session service, which is not here.
async fn restores(addr: SocketAddr, root: &Path) {
    let repo = root.join("ws/repo");
    fs::create_dir(&repo).unwrap();
    fs::write(repo.join("a.txt"), "one").unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &["commit", "-q", "-m", "one"],
    ] {
        let git = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@localhost"])
            .args(args)
            .current_dir(&repo)
            .status();
        assert!(git.unwrap().success(), "git {args:?}");
    }
    let tree = root.join("fh/worktrees/repo/restored");
    let mut socket = initialized(addr).await;
    let params = json!({
        "sessionId": "0199a0a0-0000-7000-8000-000000000001",
        "sourceCwd": tree,
        "repoRoot": repo,
        "worktreePath": tree,
    });
    let answer = call(&mut socket, "_fuigo/session/rehydrate", params).await;
    assert!(tree.join("a.txt").exists(), "no worktree: {answer}");
}

/// Without a WorktreeRemove hook, only the registry knows that the folder is a hook's.
async fn removes(addr: SocketAddr, root: &Path) {
    let tree = root.join("ws/tree");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("work.txt"), "one").unwrap();
    fuigo_fast_worktree::WorktreeDb::open(&root.join("fh"))
        .unwrap()
        .register_hook_path(&tree, &root.join("ws"), None)
        .unwrap();
    let mut socket = initialized(addr).await;
    let params = json!({ "worktreePath": tree, "force": true, "dryRun": false });
    let answer = call(&mut socket, "_fuigo/git/worktree/remove", params).await;
    assert!(tree.join("work.txt").exists(), "removed: {answer}");
    assert!(
        answer.to_string().contains("a WorktreeCreate hook made it"),
        "refused for another reason: {answer}"
    );
}

async fn resumes(addr: SocketAddr, root: &Path) {
    let mut socket = initialized(addr).await;
    let params = json!({
        "cwd": root.join("ws"),
        "mcpServers": [],
        "_meta": { "modelId": "serve-model", "yoloMode": true },
    });
    let session = call(&mut socket, "session/new", params).await;
    let id = session["result"]["sessionId"].as_str();
    let id = id.unwrap_or_else(|| fail(format!("session/new: {session}")));
    for (turn, wait) in [("first-turn", Some("resume")), ("second-turn", None)] {
        let prompt = json!({ "sessionId": id, "prompt": [{ "type": "text", "text": turn }] });
        let answer = call(&mut socket, "session/prompt", prompt).await;
        assert!(answer.get("result").is_some(), "{turn}: {answer}");
        fs::write(root.join("turn"), id).unwrap();
        fs::rename(root.join("turn"), root.join(turn)).unwrap();
        while wait.is_some_and(|file| !root.join(file).exists()) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
