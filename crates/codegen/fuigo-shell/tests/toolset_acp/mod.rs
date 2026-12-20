//! `[toolset] disabled` (R-235): the named built-in tools leave every model request, and nothing else in it changes.
//!
//! Real path: `$FUIGO_HOME/config.toml` and `FUIGO_CONFIG` through the production config load, then `session/new`,
//! `session/load` in a fresh agent, `spawn_subagent`, a harness rebuild and plan mode, each judged on the request the
//! model received.
// Each test is a binary of its own (`toolset_*_acp.rs`): the harness env and the FUIGO_HOME lookup are process-wide.
#![allow(dead_code)]

use crate::acp_harness;
use crate::acp_harness::{
    AgentPipes, RPC_TIMEOUT, close_and_release, connect_client_with_meta, new_session, prompt_turn,
    run_agent_test, spawn_agent_local_with_config,
};
use crate::p148_support::Notices;
use agent_client_protocol::{self as acp, Agent as _};
use fuigo_test_support::sse::{
    chat_completion_script_exact, chat_completions_reasoning_then_tool_call_events,
};
use fuigo_test_support::{
    InferenceEndpoint, InferenceRequestMatcher, MockInferenceServer, MockModelEntry,
    ScriptedResponse,
};
use serde_json::{Value, json};

const CHILD_PROMPT: &str = "Reply done (toolset child).";
/// Turned off in config.toml.
const IN_FILE: [&str; 6] = [
    "scheduler_create",
    "scheduler_delete",
    "scheduler_list",
    "image_gen",
    "image_edit",
    "no_such_tool",
];
/// Turned off in `FUIGO_CONFIG`: adds to the file's list.
const IN_OVERLAY: [&str; 4] = [
    "todo_write",
    "ask_user_question",
    "enter_plan_mode",
    "exit_plan_mode",
];

#[derive(Clone, Default)]
struct Recorder(Notices);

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
    async fn session_notification(&self, _: acp::SessionNotification) -> acp::Result<()> {
        Ok(())
    }
    async fn ext_notification(&self, args: acp::ExtNotification) -> acp::Result<()> {
        if let Ok(params) = serde_json::from_str::<Value>(args.params.get()) {
            self.0.record(&params);
        }
        Ok(())
    }
}

/// The agent of a process started now: both settings files are read as the product reads them.
fn config(flag: Option<&[&str]>) -> fuigo_shell::agent::config::Config {
    let (raw, campaign_free) = fuigo_shell::config::load_effective_config_with_campaign_free()
        .expect("load the effective config");
    let mut config = fuigo_shell::agent::config::Config::new_from_toml_cfg(&raw).expect("config");
    config.resolve_runtime_fields(&fuigo_shell::agent::config::RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: true,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
        campaign_free_config: Some(&campaign_free),
    });
    config.session.title_policy = Some(fuigo_shell::agent::config::TitlePolicy::Local);
    config.cli_agent_overrides.disallowed_tools =
        flag.map(|names| names.iter().map(|n| n.to_string()).collect());
    config
}
fn agent(flag: Option<&[&str]>) -> AgentPipes {
    spawn_agent_local_with_config(config(flag))
}

/// An interactive client: the plan-mode and to-do tools are offered only to one.
async fn connect(pipes: AgentPipes) -> (acp::ClientSideConnection, Recorder) {
    let recorder = Recorder::default();
    let hints = json!({ "startupHints": { "nonInteractive": false, "skipGitStatus": true, "skipProjectLayout": true } });
    let (conn, _) = connect_client_with_meta(
        recorder.clone(),
        "toolset-disabled",
        pipes,
        hints.as_object().cloned().expect("object"),
    )
    .await;
    (conn, recorder)
}

/// The main-turn requests after index `before`, with `session` in them replaced by a fixed word.
fn requests(mock: &MockInferenceServer, before: usize, session: &acp::SessionId) -> Vec<Value> {
    mock.requests()[before..]
        .iter()
        .filter(|r| r.path == "/v1/chat/completions" && r.header("x-fuigo-turn-idx").is_some())
        .filter_map(|r| r.body.as_ref())
        .map(|body| {
            let text = body.to_string().replace(&*session.0, "SESSION");
            serde_json::from_str(&text).expect("json body")
        })
        .collect()
}

fn names(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["function"]["name"].as_str().map(str::to_owned))
        .collect()
}

/// `body` without the tools called `off`, as the bytes that would be sent. The one text that follows the list: the
/// `spawn_subagent` description names the tools a sub-agent has, so it no longer says `todo_write`.
fn without(body: &Value, off: &[&str]) -> String {
    let mut body = body.clone();
    if let Some(tools) = body["tools"].as_array_mut() {
        tools.retain(|t| !off.contains(&t["function"]["name"].as_str().unwrap_or_default()));
    }
    body.to_string().replace(", and todo_write.", ".")
}

/// One turn in which the parent starts a child: the parent's first request and the child's.
async fn parent_and_child(
    conn: &acp::ClientSideConnection,
    mock: &MockInferenceServer,
    session: &acp::SessionId,
) -> (Value, Value) {
    parent_and_child_type(conn, mock, session, "general-purpose").await
}

async fn parent_and_child_type(
    conn: &acp::ClientSideConnection,
    mock: &MockInferenceServer,
    session: &acp::SessionId,
    child_type: &str,
) -> (Value, Value) {
    let fg = || InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions);
    let text = |t: &str| ScriptedResponse::sse(chat_completion_script_exact(t, "test-model"));
    let spawn = json!({
        "description": "toolset probe",
        "prompt": CHILD_PROMPT,
        "subagent_type": child_type,
        "background": false,
    });
    let steps = [
        mock.expect_response(
            "spawn",
            fg(),
            ScriptedResponse::sse(chat_completions_reasoning_then_tool_call_events(
                "spawn",
                "call_spawn",
                "spawn_subagent",
                &spawn.to_string(),
                "test-model",
            )),
        ),
        mock.expect_response("child", fg(), text("child done")),
        mock.expect_response("parent", fg(), text("parent done")),
    ];
    let before = mock.requests().len();
    prompt_turn(conn, session, "Spawn the probe.").await;
    for step in &steps {
        step.assert_satisfied();
    }
    let mut sent = requests(mock, before, session);
    assert_eq!(sent.len(), 3, "{}", mock.request_log_summary());
    let child = sent.swap_remove(1);
    assert!(child.to_string().contains(CHILD_PROMPT));
    (sent.swap_remove(0), child)
}

async fn set_mode(conn: &acp::ClientSideConnection, session: &acp::SessionId, mode: &'static str) {
    tokio::time::timeout(
        RPC_TIMEOUT,
        conn.set_session_mode(acp::SetSessionModeRequest::new(
            session.clone(),
            acp::SessionModeId::new(mode),
        )),
    )
    .await
    .expect("set_mode timed out")
    .expect("set_mode failed");
}

async fn one_turn(
    conn: &acp::ClientSideConnection,
    mock: &MockInferenceServer,
    session: &acp::SessionId,
    text: &str,
) -> Value {
    let before = mock.requests().len();
    prompt_turn(conn, session, text).await;
    requests(mock, before, session)
        .pop()
        .expect("a model request")
}

fn assert_off(body: &Value, off: &[&str], what: &str) {
    let offered = names(body);
    assert!(
        offered
            .iter()
            .any(|n| n == "read_file" || n == "shell" || n == "run_terminal_command"),
        "{what}: the other tools stay: {offered:?}"
    );
    let left: Vec<&String> = offered
        .iter()
        .filter(|n| off.contains(&n.as_str()))
        .collect();
    assert!(left.is_empty(), "{what}: still offered: {left:?}");
}

#[allow(
    clippy::disallowed_methods,
    reason = "profiles live in the test FUIGO_HOME"
)]
fn round3_profile(name: &str, tools: &[&str]) {
    let home = std::path::PathBuf::from(std::env::var_os("FUIGO_HOME").expect("FUIGO_HOME"));
    std::fs::create_dir_all(home.join("agents")).expect("agent directory");
    std::fs::write(
        home.join("agents").join(format!("{name}.md")),
        format!("---\nname: {name}\ndescription: round 3 probe\ntools: {}\n---\nProfile marker: {name}\n", json!(tools)),
    ).expect("profile");
}

const ROUND3_SCHEDULER_NOTE: &str =
    "[toolset] disabled: scheduler_list removed because its support tool is off.";
const ROUND3_EDITOR_NOTE: &str =
    "[toolset] disabled: search_replace removed because its support tool is off.";

async fn round3_notes(recorder: &Recorder, session: &acp::SessionId, note: &str, count: usize) {
    let matching = || {
        recorder
            .0
            .0
            .borrow()
            .iter()
            .filter(|(sid, message)| sid == &*session.0 && message == note)
            .count()
    };
    let waited = tokio::time::timeout(RPC_TIMEOUT, async {
        while matching() < count {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        waited.is_ok(),
        "cleanup note did not reach the user (want {count}, have {}): {:?}",
        matching(),
        recorder.0.0.borrow()
    );
    // A late repeat of a note would show here: the count is exact, not "at least"
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(
        matching(),
        count,
        "each removal is named once: {:?}",
        recorder.0.0.borrow()
    );
}

/// The session starts on `test-model`, which needs the strict `codex` harness, and `stock-model` needs the stock one.
/// A custom profile is compatible with every other non-strict harness, so only a switch between `codex` and the stock
/// harness rebuilds the session. (Naming `codex` in `agent.name` does not start it: an explicit name is the user's
/// choice, which a model never overrides.)
fn stock_model(mock: &MockInferenceServer) {
    mock.set_models(vec![
        MockModelEntry::with_agent_type("test-model", "codex"),
        MockModelEntry::with_agent_type("stock-model", "fuigo-build"),
    ]);
}

fn codex_start(flag: Option<&[&str]>) -> fuigo_shell::agent::config::Config {
    config(flag)
}

async fn switch_to_stock(conn: &acp::ClientSideConnection, session: &acp::SessionId) {
    conn.set_session_model(acp::SetSessionModelRequest::new(
        session.clone(),
        acp::ModelId::new("stock-model"),
    ))
    .await
    .expect("set_model");
}

#[allow(
    clippy::disallowed_methods,
    reason = "config lives in the test FUIGO_HOME"
)]
pub fn round3_read_file_lifecycle(config_disabled: bool) {
    run_agent_test(move |cwd, mock| async move {
        stock_model(&mock);
        let (conn, _) = connect(spawn_agent_local_with_config(codex_start(None))).await;
        let session = new_session(&conn, &cwd).await;
        let (parent, child) = parent_and_child(&conn, &mock, &session).await;
        assert!(names(&parent).iter().any(|n| n == "read_file"), "baseline");
        for name in ["read_file", "search_replace"] {
            assert!(names(&child).iter().any(|n| n == name), "baseline child");
        }
        let rebuilt = new_session(&conn, &cwd).await;
        switch_to_stock(&conn, &rebuilt).await;
        let before = one_turn(&conn, &mock, &rebuilt, "hello").await;
        for name in ["read_file", "search_replace"] {
            assert!(
                names(&before).iter().any(|n| n == name),
                "rebuilt baseline: {before}"
            );
        }
        close_and_release(&conn, &[&session, &rebuilt]).await;
        drop(conn);

        let cfg = if config_disabled {
            let home =
                std::path::PathBuf::from(std::env::var_os("FUIGO_HOME").expect("FUIGO_HOME"));
            std::fs::write(
                home.join("config.toml"),
                "[toolset]\ndisabled = [\"read_file\"]\n",
            )
            .expect("config");
            codex_start(None)
        } else {
            codex_start(Some(&["read_file"]))
        };
        let (conn, recorder) = connect(spawn_agent_local_with_config(cfg)).await;
        let session = new_session(&conn, &cwd).await;
        let first = one_turn(&conn, &mock, &session, "hello").await;
        assert_off(&first, &["read_file", "search_replace"], "at startup");
        let (parent, child) = parent_and_child(&conn, &mock, &session).await;
        assert_off(&parent, &["read_file", "search_replace"], "parent");
        assert_off(&child, &["read_file", "search_replace"], "child");
        // The codex harness has no editor, so its start names nothing; the child (general-purpose) builds one that has it
        round3_notes(&recorder, &session, ROUND3_EDITOR_NOTE, 1).await;

        let rebuilt = new_session(&conn, &cwd).await;
        switch_to_stock(&conn, &rebuilt).await;
        let (parent, child) = parent_and_child(&conn, &mock, &rebuilt).await;
        assert!(
            names(&parent).iter().any(|n| n == "grep"),
            "the stock harness was built"
        );
        assert_off(
            &parent,
            &["read_file", "search_replace"],
            "after model switch",
        );
        assert_off(&child, &["read_file", "search_replace"], "rebuilt child");
        // Its codex start names nothing; the stock rebuild names the editor once and so does the child
        round3_notes(&recorder, &rebuilt, ROUND3_EDITOR_NOTE, 2).await;
        close_and_release(&conn, &[&session, &rebuilt]).await;
    });
}

pub fn round3_cli_read_file_stays_removed_everywhere() {
    round3_read_file_lifecycle(false);
}

pub fn round3_config_read_file_stays_removed_everywhere() {
    round3_read_file_lifecycle(true);
}

pub fn round3_rebuild_cleanup_note_reaches_session() {
    run_agent_test(|cwd, mock| async move {
        stock_model(&mock);
        let (conn, recorder) = connect(spawn_agent_local_with_config(codex_start(Some(&[
            "read_file",
        ]))))
        .await;
        let session = new_session(&conn, &cwd).await;
        switch_to_stock(&conn, &session).await;
        let body = one_turn(&conn, &mock, &session, "hello").await;
        assert!(names(&body).iter().any(|n| n == "grep"), "rebuilt");
        assert_off(&body, &["read_file", "search_replace"], "after rebuild");
        // The codex start names nothing; the stock rebuild names the editor exactly once
        round3_notes(&recorder, &session, ROUND3_EDITOR_NOTE, 1).await;
        close_and_release(&conn, &[&session]).await;
    });
}

pub fn round3_child_cleanup_note_reaches_parent() {
    run_agent_test(|cwd, mock| async move {
        round3_profile("round3-child", &["read_file", "scheduler_list"]);
        let (conn, recorder) = connect(agent(None)).await;
        let session = new_session(&conn, &cwd).await;
        let (parent, child) = parent_and_child_type(&conn, &mock, &session, "round3-child").await;
        assert!(names(&parent).iter().any(|n| n == "scheduler_list"));
        assert_eq!(names(&child), ["read_file"]);
        // R2 collects the child's scope before building, so its parent receives no note.
        round3_notes(&recorder, &session, ROUND3_SCHEDULER_NOTE, 1).await;
        close_and_release(&conn, &[&session]).await;
    });
}

pub fn round2_profile_and_cli_denies_survive_start_and_model_switch() {
    run_agent_test(|cwd, mock| async move {
        stock_model(&mock);
        let (conn, _) = connect(spawn_agent_local_with_config(codex_start(Some(&["grep"])))).await;
        let startup = new_session(&conn, &cwd).await;
        let first = one_turn(&conn, &mock, &startup, "hello").await;
        assert_off(&first, &["grep", "grep_files"], "at startup");

        let rebuilt = new_session(&conn, &cwd).await;
        switch_to_stock(&conn, &rebuilt).await;
        let after = one_turn(&conn, &mock, &rebuilt, "hello").await;
        assert!(
            names(&after).iter().any(|n| n == "list_dir"),
            "the stock harness was built"
        );
        assert_off(&after, &["grep", "grep_files"], "after model switch");
    });
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
pub fn disabled_tools_leave_every_request_and_nothing_else_changes() {
    run_agent_test(|cwd, mock| async move {
        mock.set_models(vec![
            MockModelEntry::new("test-model"),
            MockModelEntry::with_agent_type("codex-model", "codex"),
        ]);
        let home = std::path::PathBuf::from(std::env::var_os("FUIGO_HOME").expect("FUIGO_HOME"));
        // A trusted project's file has no say: otherwise a repository could take away the question tool or the shell.
        std::fs::create_dir_all(cwd.join(".fuigo")).expect("project dir");
        std::fs::write(
            cwd.join(".fuigo/config.toml"),
            "[toolset]\ndisabled = [\"run_terminal_cmd\", \"ask_user_question\"]\n",
        )
        .expect("project config");
        let _ = fuigo_workspace::folder_trust::grant_folder_trust(&cwd);

        // Nothing set: what every session sends today.
        let (conn, _) = connect(agent(None)).await;
        let session = new_session(&conn, &cwd).await;
        let (base, base_child) = parent_and_child(&conn, &mock, &session).await;
        for kept in ["run_terminal_command", "ask_user_question"] {
            assert!(
                names(&base).iter().any(|n| n == kept),
                "the project file removed {kept}: {:?}",
                names(&base)
            );
        }
        let rebuilt = new_session(&conn, &cwd).await;
        conn.set_session_model(acp::SetSessionModelRequest::new(
            rebuilt.clone(),
            acp::ModelId::new("codex-model"),
        ))
        .await
        .expect("set_model");
        let base_codex = one_turn(&conn, &mock, &rebuilt, "hello").await;
        drop(conn);

        // An empty list is the same as none.
        std::fs::write(home.join("config.toml"), "[toolset]\ndisabled = []\n").expect("config");
        let (conn, _) = connect(agent(None)).await;
        let session = new_session(&conn, &cwd).await;
        let (empty, _) = parent_and_child(&conn, &mock, &session).await;
        assert_eq!(
            empty.to_string(),
            base.to_string(),
            "an empty list changed the request"
        );
        drop(conn);

        std::fs::write(
            home.join("config.toml"),
            format!("[toolset]\ndisabled = {}\n", json!(IN_FILE)),
        )
        .expect("config");
        // SAFETY: the mock's HTTP workers never read the environment.
        unsafe {
            std::env::set_var(
                "FUIGO_CONFIG",
                json!({ "toolset": { "disabled": IN_OVERLAY } }).to_string(),
            );
        }
        let off: Vec<&str> = IN_FILE.into_iter().chain(IN_OVERLAY).collect();
        for name in off.iter().filter(|n| **n != "no_such_tool") {
            assert!(
                names(&base).iter().any(|n| n == name),
                "{name} is not in the base request, so this test says nothing about it: {:?}",
                names(&base)
            );
        }

        let (conn, recorder) = connect(agent(None)).await;
        let session = new_session(&conn, &cwd).await;
        let (parent, child) = parent_and_child(&conn, &mock, &session).await;
        assert_eq!(parent.to_string(), without(&base, &off), "the main agent");
        assert_eq!(
            child.to_string(),
            without(&base_child, &off),
            "the sub-agent"
        );
        assert_ne!(
            names(&child),
            names(&base_child),
            "the sub-agent offers none of them anyway, so this test says nothing about it"
        );
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let notes: Vec<String> = recorder
            .0
            .0
            .borrow()
            .iter()
            .filter(|(_, m)| m.contains("[toolset] disabled"))
            .map(|(_, m)| m.clone())
            .collect();
        assert_eq!(
            notes,
            ["[toolset] disabled: no built-in tool is named no_such_tool; ignored."],
            "one note in the session"
        );

        // A model switch before the first turn builds the tools again.
        let rebuilt = new_session(&conn, &cwd).await;
        conn.set_session_model(acp::SetSessionModelRequest::new(
            rebuilt.clone(),
            acp::ModelId::new("codex-model"),
        ))
        .await
        .expect("set_model");
        let codex = one_turn(&conn, &mock, &rebuilt, "hello").await;
        assert_ne!(
            names(&base_codex),
            names(&base),
            "the harness was not rebuilt"
        );
        assert_ne!(
            names(&codex),
            names(&base_codex),
            "the rebuilt harness offers none of them anyway: {:?}",
            names(&base_codex)
        );
        assert_off(&codex, &off, "after a harness rebuild");

        // Plan mode entered by the client while its tools are off: the model is told how to end, and the client leaves.
        let planning = new_session(&conn, &cwd).await;
        set_mode(&conn, &planning, "plan").await;
        let plan = one_turn(&conn, &mock, &planning, "plan it").await;
        assert_off(&plan, &off, "in plan mode");
        let text = plan["messages"].to_string();
        assert!(text.contains("Plan mode is active"), "{text}");
        assert!(text.contains("End your turn with your plan."), "{text}");
        assert!(!text.contains("to present your plan"), "{text}");
        set_mode(&conn, &planning, "default").await;
        let after = one_turn(&conn, &mock, &planning, "do it").await;
        assert!(
            after["messages"]
                .to_string()
                .contains("You have exited plan mode"),
            "{after}"
        );

        // A fresh process that loads the session, this time with the headless flag as well: both lists apply.
        close_and_release(&conn, &[&session, &rebuilt, &planning]).await;
        drop(conn);
        let (conn, _) = connect(agent(Some(&["grep"]))).await;
        tokio::time::timeout(
            RPC_TIMEOUT,
            conn.load_session(acp::LoadSessionRequest::new(session.clone(), cwd.clone())),
        )
        .await
        .expect("session/load timed out")
        .expect("session/load failed");
        let loaded = one_turn(&conn, &mock, &session, "again").await;
        let both: Vec<&str> = off.iter().copied().chain(["grep"]).collect();
        assert_off(&loaded, &both, "after session/load with the flag");
        assert_eq!(
            loaded["tools"].as_array().map(Vec::len),
            parent["tools"].as_array().map(|t| t.len() - 1),
            "the flag removed one more"
        );
    });
}
