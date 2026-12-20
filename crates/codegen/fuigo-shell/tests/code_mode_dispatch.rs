#![cfg(unix)]
#![allow(clippy::disallowed_methods, reason = "isolated ACP test fixtures")]

#[allow(dead_code)]
mod acp_harness;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use acp_harness::{
    RPC_TIMEOUT, close_and_release, connect_and_auth, new_session, prompt_turn, run_agent_test,
};
use agent_client_protocol::{self as acp, Agent as _};
use fuigo_test_support::sse::{
    chat_completion_script_exact, chat_completions_reasoning_then_tool_call_events,
};
use fuigo_test_support::{
    InferenceEndpoint, InferenceRequestMatcher, MockInferenceServer, ScriptedResponse,
};
use serde_json::{Value, json};

const MODEL: &str = "test-model";
const SHELL: &str = "run_terminal_command";

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("FUIGO_HOME").unwrap())
}

fn config(toml: &str) {
    std::fs::write(home().join("config.toml"), toml).unwrap();
}

fn code_mode(on: bool) {
    config(&format!("[features]\ncode_mode = {on}\n"));
}

fn hook(command: &str) {
    let dir = home().join("hooks");
    std::fs::create_dir_all(&dir).unwrap();
    let config = json!({"hooks": {"PreToolUse": [{
        "matcher": SHELL,
        "hooks": [{"type": "command", "command": command}]
    }]}});
    std::fs::write(dir.join("batch.json"), config.to_string()).unwrap();
}

fn foreground() -> InferenceRequestMatcher {
    InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions)
}

fn batch_response(id: &str, script: &str) -> ScriptedResponse {
    ScriptedResponse::sse(chat_completions_reasoning_then_tool_call_events(
        "",
        id,
        "batch_tools",
        &json!({"script":script}).to_string(),
        MODEL,
    ))
}

fn reply() -> ScriptedResponse {
    ScriptedResponse::sse(chat_completion_script_exact("Done.", MODEL))
}

fn requests(mock: &MockInferenceServer, before: usize) -> Vec<Value> {
    mock.requests()
        .into_iter()
        .skip(before)
        .filter(|request| request.path.ends_with("/chat/completions"))
        .filter_map(|request| request.body)
        .filter(|body| body["tools"].is_array())
        .collect()
}

fn advertises_batch(body: &Value) -> bool {
    body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == "batch_tools")
}

fn tool_result<'a>(body: &'a Value, id: &str) -> &'a str {
    let messages = body["messages"].as_array().unwrap();
    let uses: Vec<_> = messages
        .iter()
        .filter_map(|message| message["tool_calls"].as_array())
        .flatten()
        .filter(|call| {
            call["id"] == id
                || call["id"]
                    .as_str()
                    .is_some_and(|s| s.starts_with(&format!("{id}.")))
        })
        .collect();
    assert_eq!(uses.len(), 1);
    assert_eq!(uses[0]["id"], id);
    let results: Vec<_> = messages
        .iter()
        .filter(|message| {
            message["role"] == "tool"
                && message["tool_call_id"]
                    .as_str()
                    .is_some_and(|s| s == id || s.starts_with(&format!("{id}.")))
        })
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["tool_call_id"], id);
    results[0]["content"].as_str().unwrap()
}

fn batch_report(body: &Value, id: &str) -> Value {
    let report = tool_result(body, id)
        .strip_prefix("Code Mode batch\n")
        .expect("accepted batch report");
    serde_json::from_str(report).unwrap()
}

async fn batch_turn(
    conn: &acp::ClientSideConnection,
    session: &acp::SessionId,
    mock: &MockInferenceServer,
    id: &str,
    script: &str,
) -> Vec<Value> {
    let before = mock.requests().len();
    let first = mock.expect_response("batch", foreground(), batch_response(id, script));
    let end = mock.expect_response("end", foreground(), reply());
    prompt_turn(conn, session, "Run this check.").await;
    first.assert_satisfied();
    end.assert_satisfied();
    requests(mock, before)
}

#[derive(Clone, Copy, Default)]
enum Permission {
    #[default]
    Allow,
    Reject,
    Cancel,
    Followup,
}

#[derive(Clone, Default)]
struct Client {
    decision: Rc<Cell<Permission>>,
    prompts: Rc<RefCell<Vec<String>>>,
    events: Rc<RefCell<Vec<Value>>>,
    permission_delay: std::time::Duration,
    terminal: Rc<ClientTerminal>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Unanswered {
    Create,
    Kill,
    Release,
}

/// The client's own terminal: every command exits at once unless `stall` holds it; `stall` is never answered.
#[derive(Default)]
struct ClientTerminal {
    stall: Cell<Option<Unanswered>>,
    seen: RefCell<Vec<String>>,
    late_create: RefCell<Option<tokio::sync::oneshot::Sender<()>>>,
    /// The first command (the batch's) exits after 1.5 s; the next one never exits and is named `later`.
    gap: Cell<bool>,
    creates: Cell<u32>,
    /// Lets the step's newer command (`late`) exit; given once the held create has been answered.
    exit: tokio::sync::Notify,
    /// With `gap`: the step's later command's create is held until the test answers `late_create`.
    hold_later: Cell<bool>,
}

impl ClientTerminal {
    fn saw(&self, call: &str) -> bool {
        self.seen.borrow().iter().any(|seen| seen == call)
    }

    async fn wait_for(&self, call: &str) {
        tokio::time::timeout(RPC_TIMEOUT, async {
            while !self.saw(call) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the client never saw {call}"));
    }

    async fn answer(&self, call: String, stall: Unanswered) {
        self.seen.borrow_mut().push(call);
        if self.stall.get() == Some(stall) {
            std::future::pending::<()>().await;
        }
    }
}

#[async_trait::async_trait(?Send)]
impl acp::Client for Client {
    async fn request_permission(
        &self,
        args: acp::RequestPermissionRequest,
    ) -> acp::Result<acp::RequestPermissionResponse> {
        self.prompts
            .borrow_mut()
            .push(args.tool_call.tool_call_id.to_string());
        if !self.permission_delay.is_zero() {
            tokio::time::sleep(self.permission_delay).await;
        }
        let decision = self.decision.get();
        let outcome = match decision {
            Permission::Allow => acp_harness::allow_once(&args),
            Permission::Cancel => acp::RequestPermissionOutcome::Cancelled,
            Permission::Reject | Permission::Followup => {
                let option = args
                    .options
                    .iter()
                    .find(|o| o.kind == acp::PermissionOptionKind::RejectOnce)
                    .unwrap();
                acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(
                    option.option_id.clone(),
                ))
            }
        };
        let mut response = acp::RequestPermissionResponse::new(outcome);
        if matches!(decision, Permission::Followup) {
            response = response.meta(
                json!({"followup_message": "Typed batch follow-up"})
                    .as_object()
                    .cloned()
                    .unwrap(),
            );
        }
        Ok(response)
    }

    async fn session_notification(&self, args: acp::SessionNotification) -> acp::Result<()> {
        self.events
            .borrow_mut()
            .push(serde_json::to_value(args.update).unwrap());
        Ok(())
    }

    async fn create_terminal(
        &self,
        _args: acp::CreateTerminalRequest,
    ) -> acp::Result<acp::CreateTerminalResponse> {
        let terminal = &self.terminal;
        terminal.seen.borrow_mut().push("create".into());
        terminal.creates.set(terminal.creates.get() + 1);
        if terminal.stall.get() == Some(Unanswered::Create) && terminal.creates.get() > 1 {
            // The client reuses the id of the create it is still holding.
            return Ok(acp::CreateTerminalResponse::new("late"));
        }
        if terminal.stall.get() == Some(Unanswered::Create) {
            // Answered only when the test releases it, after the batch has ended.
            let (late, answer) = tokio::sync::oneshot::channel();
            *terminal.late_create.borrow_mut() = Some(late);
            let _ = answer.await;
            terminal.exit.notify_one();
            return Ok(acp::CreateTerminalResponse::new("late"));
        }
        if terminal.gap.get() && terminal.creates.get() > 1 {
            if terminal.hold_later.get() {
                let (late, answer) = tokio::sync::oneshot::channel();
                *terminal.late_create.borrow_mut() = Some(late);
                let _ = answer.await;
            }
            return Ok(acp::CreateTerminalResponse::new("later"));
        }
        Ok(acp::CreateTerminalResponse::new("client-term"))
    }

    async fn wait_for_terminal_exit(
        &self,
        args: acp::WaitForTerminalExitRequest,
    ) -> acp::Result<acp::WaitForTerminalExitResponse> {
        self.terminal.seen.borrow_mut().push("wait".into());
        if self.terminal.gap.get() {
            if args.terminal_id.0.as_ref() == "later" {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        }
        if self.terminal.stall.get() == Some(Unanswered::Create)
            && args.terminal_id.0.as_ref() == "late"
        {
            // The step's newer command runs until the held create has been answered.
            self.terminal.exit.notified().await;
            return Ok(acp::WaitForTerminalExitResponse::new(
                acp::TerminalExitStatus::new().exit_code(0),
            ));
        }
        if self.terminal.stall.get().is_some() {
            // Still running when the batch ends.
            std::future::pending::<()>().await;
        }
        Ok(acp::WaitForTerminalExitResponse::new(
            acp::TerminalExitStatus::new().exit_code(0),
        ))
    }

    async fn terminal_output(
        &self,
        _args: acp::TerminalOutputRequest,
    ) -> acp::Result<acp::TerminalOutputResponse> {
        Ok(
            acp::TerminalOutputResponse::new("ran on the client terminal", false)
                .exit_status(acp::TerminalExitStatus::new().exit_code(0)),
        )
    }

    async fn kill_terminal(
        &self,
        args: acp::KillTerminalRequest,
    ) -> acp::Result<acp::KillTerminalResponse> {
        self.terminal
            .answer(format!("kill:{}", args.terminal_id.0), Unanswered::Kill)
            .await;
        Ok(acp::KillTerminalResponse::new())
    }

    async fn release_terminal(
        &self,
        args: acp::ReleaseTerminalRequest,
    ) -> acp::Result<acp::ReleaseTerminalResponse> {
        self.terminal
            .answer(
                format!("release:{}", args.terminal_id.0),
                Unanswered::Release,
            )
            .await;
        Ok(acp::ReleaseTerminalResponse::new())
    }
}

fn isolated(name: &str) -> bool {
    fuigo_test_support::env::fresh_process_home(name).is_some()
}

#[test]
fn inner_calls_use_native_permissions_hooks_and_acp() {
    if !isolated("inner_calls_use_native_permissions_hooks_and_acp") {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        code_mode(true);
        hook(
            r#"n=1; if test -f hook-inputs; then n=2; fi
            cat >> hook-inputs; printf '\n' >> hook-inputs
            printf '{"hookSpecificOutput":{"hookEventName":"PreToolUse","additionalContext":"batch-context-%s"}}\n' "$n""#,
        );
        let client = Client::default();
        let (conn, _) = connect_and_auth(client.clone(), "code-mode").await;
        let session = new_session(&conn, &cwd).await;
        let responses = batch_turn(&conn, &session, &mock, "ordered", r#"
            let rs = tools([
                ["run_terminal_command", #{command: "printf first > ordered", description: "Write first"}],
                ["read_file", #{target_file: "ordered"}],
                ["run_terminal_command", #{command: "printf second >> ordered", description: "Write second"}],
                ["read_file", #{target_file: "ordered"}]
            ]);
            [rs[1].ok && rs[1].output.contains("first") && !rs[1].output.contains("second"),
             rs[3].ok && rs[3].output.contains("firstsecond")]
        "#).await;
        assert!(advertises_batch(&responses[0]));
        assert_eq!(
            batch_report(&responses[1], "ordered")["result"],
            json!([true, true])
        );
        let messages = responses[1]["messages"].to_string();
        for context in ["batch-context-1", "batch-context-2"] {
            assert_eq!(messages.matches(context).count(), 1);
        }
        assert_eq!(&*client.prompts.borrow(), &["ordered.1", "ordered.3"]);
        let hooked: Vec<Value> = std::fs::read_to_string(cwd.join("hook-inputs"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(hooked.len(), 2);
        for (hook, expected) in hooked
            .iter()
            .zip(["printf first > ordered", "printf second >> ordered"])
        {
            assert_eq!(hook["tool_name"], SHELL);
            assert_eq!(hook["tool_input"]["command"], expected);
        }
        {
            let events = client.events.borrow();
            for n in 1..=4 {
                let id = format!("ordered.{n}");
                for kind in ["tool_call", "tool_call_update"] {
                    assert!(
                        events.iter().any(|event| {
                            event["sessionUpdate"] == kind
                                && event["toolCallId"] == id
                                && event["_meta"]["fuigo/parentToolCallId"] == "ordered"
                        }),
                        "missing parent on {kind} for {id}"
                    );
                }
            }
        }
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn recursion_parse_unknown_and_hook_denied_results_stay_inside_script() {
    if !isolated("recursion_parse_unknown_and_hook_denied_results_stay_inside_script") {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        code_mode(true);
        hook(r#"cat >/dev/null; echo '{"decision":"deny","reason":"local batch hook rejected"}'"#);
        let client = Client::default();
        let (conn, _) = connect_and_auth(client.clone(), "code-mode").await;
        let session = new_session(&conn, &cwd).await;
        for (id, expression, expected) in [
            (
                "recursive",
                r#"tool("batch_tools", #{script: "42"})"#,
                "`batch_tools` cannot run inside batch_tools; call it directly",
            ),
            (
                "unknown",
                r#"tool("batch_fixture_missing", #{})"#,
                "batch_fixture_missing",
            ),
            (
                "parse",
                r#"tool("run_terminal_command", #{command: 1})"#,
                SHELL,
            ),
            (
                "hook-denied",
                r#"tool("run_terminal_command", #{command: "touch blocked", description: "Blocked"})"#,
                "local batch hook rejected",
            ),
        ] {
            let script = format!(
                "let r = {expression}; if r.ok {{ \"unexpected success\" }} else {{ r.error }}"
            );
            let requests = batch_turn(&conn, &session, &mock, id, &script).await;
            let report = batch_report(&requests[1], id);
            let response = report["result"]
                .as_str()
                .expect("script returned the error");
            assert!(response.contains(expected), "{id}: {response}");
            assert_eq!(report["calls"][0]["status"], "failed");
        }
        assert!(client.prompts.borrow().is_empty());
        assert!(!cwd.join("blocked").exists());
        close_and_release(&conn, &[&session]).await;
    });
}

async fn control_turn(
    cwd: &Path,
    mock: &MockInferenceServer,
    client: Client,
    prompt_count: usize,
    cancellation: Option<&str>,
) {
    let (conn, _) = connect_and_auth(client.clone(), "code-mode").await;
    let session = new_session(&conn, cwd).await;
    let first = mock.expect_response(
        "batch",
        foreground(),
        batch_response(
            "stops",
            r#"
        try {
            tool("run_terminal_command", #{command: "printf stopped > stopped", description: "Stop here"});
        } catch { }
        tool("run_terminal_command", #{command: "printf later > later", description: "Must never run"});
    "#,
        ),
    );
    let before = mock.requests().len();
    if cancellation.is_none() {
        let next = mock.expect_response("follow-up", foreground(), reply());
        prompt_turn(&conn, &session, "Check control propagation.").await;
        next.assert_satisfied();
        let requests = requests(mock, before);
        assert!(
            requests[1]["messages"]
                .to_string()
                .contains("Typed batch follow-up")
        );
        tool_result(&requests[1], "stops");
    } else {
        let response = tokio::time::timeout(
            RPC_TIMEOUT,
            conn.prompt(acp::PromptRequest::new(
                session.clone(),
                vec!["Check control propagation.".into()],
            )),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.stop_reason, acp::StopReason::Cancelled);
        assert_eq!(
            response
                .meta
                .as_ref()
                .and_then(|meta| meta.get("cancellationCategory"))
                .and_then(Value::as_str),
            cancellation,
        );
        assert_eq!(requests(mock, before).len(), 1);
    }
    first.assert_satisfied();
    assert_eq!(client.prompts.borrow().len(), prompt_count);
    assert!(!cwd.join("stopped").exists());
    assert!(!cwd.join("later").exists());
    close_and_release(&conn, &[&session]).await;
}

#[test]
fn rule_deny_reaches_inner_tool_without_prompting() {
    if !isolated("rule_deny_reaches_inner_tool_without_prompting") {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        config("[features]\ncode_mode = true\n[permission]\ndeny = ['Bash(touch stopped)']\n");
        let client = Client::default();
        let (conn, _) = connect_and_auth(client.clone(), "code-mode").await;
        let session = new_session(&conn, &cwd).await;
        let requests = batch_turn(&conn, &session, &mock, "rule-deny", r#"
            let r = tool("run_terminal_command", #{command: "touch stopped", description: "Denied"});
            !r.ok && r.error.contains("was not executed")
        "#).await;
        assert_eq!(batch_report(&requests[1], "rule-deny")["result"], true);
        assert!(client.prompts.borrow().is_empty());
        assert!(!cwd.join("stopped").exists());
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn inner_reject_cancel_and_followup_propagate() {
    if !isolated("inner_reject_cancel_and_followup_propagate") {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        code_mode(true);
        hook(
            r#"echo '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"Request confirmation"}}'"#,
        );
        for (decision, cancellation) in [
            (Permission::Reject, Some("PermissionRejected")),
            (Permission::Cancel, Some("PermissionCancelled")),
            (Permission::Followup, None),
        ] {
            let client = Client::default();
            client.decision.set(decision);
            control_turn(&cwd, &mock, client, 1, cancellation).await;
        }
    });
}

#[test]
fn inner_hook_stop_propagates() {
    if !isolated("inner_hook_stop_propagates") {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        code_mode(true);
        hook(r#"cat >/dev/null; echo '{"continue":false,"stopReason":"stop this batch"}'"#);
        control_turn(&cwd, &mock, Client::default(), 0, Some("HookDenied")).await;
    });
}

#[test]
fn resume_with_code_mode_off_keeps_schema_and_rejects_execution() {
    if !isolated("resume_with_code_mode_off_keeps_schema_and_rejects_execution") {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        code_mode(true);
        let (conn, _) = connect_and_auth(Client::default(), "code-mode").await;
        let session = new_session(&conn, &cwd).await;
        code_mode(false);
        let requests = batch_turn(&conn, &session, &mock, "before-resume", "17").await;
        assert_eq!(batch_report(&requests[1], "before-resume")["result"], 17);
        close_and_release(&conn, &[&session]).await;

        let (conn, _) = connect_and_auth(Client::default(), "code-mode").await;
        tokio::time::timeout(
            RPC_TIMEOUT,
            conn.load_session(acp::LoadSessionRequest::new(session.clone(), cwd)),
        )
        .await
        .unwrap()
        .unwrap();
        let requests = batch_turn(&conn, &session, &mock, "after-resume", "99").await;
        assert!(advertises_batch(&requests[0]));
        assert_eq!(batch_report(&requests[0], "before-resume")["result"], 17);
        assert_eq!(
            tool_result(&requests[1], "after-resume"),
            "Code Mode is off"
        );
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn clean_off_request_ignores_overlay_and_project_opt_in() {
    let Some(fixture) = fuigo_test_support::env::fresh_process_home(
        "clean_off_request_ignores_overlay_and_project_opt_in",
    ) else {
        return;
    };
    let overlay = fixture.join("overlay.toml");
    std::fs::write(&overlay, "").unwrap();
    // SAFETY: this test is alone in the fresh process and starts the mock and agent below.
    unsafe {
        std::env::set_var("FUIGO_CONFIG_PATH", &overlay);
        std::env::set_var("SHELL", "/bin/bash");
    }
    run_agent_test(|cwd, mock| async move {
        let (conn, _) = connect_and_auth(Client::default(), "code-mode").await;
        std::fs::create_dir_all(cwd.join(".fuigo")).unwrap();
        std::fs::write(
            cwd.join(".fuigo/config.toml"),
            "[features]\ncode_mode = true\n",
        )
        .unwrap();
        std::fs::write(&overlay, "[features]\ncode_mode = true\n").unwrap();
        let before = mock.requests().len();
        let off = new_session(&conn, &cwd).await;
        prompt_turn(&conn, &off, "Same clean prompt.").await;
        let after = requests(&mock, before);
        assert_eq!(after.len(), 1);
        assert!(!advertises_batch(&after[0]));
        let request = mock
            .requests()
            .into_iter()
            .skip(before)
            .find(|request| {
                request.path.ends_with("/chat/completions")
                    && request
                        .body
                        .as_ref()
                        .is_some_and(|body| body["tools"].is_array())
            })
            .unwrap();
        let body = std::str::from_utf8(request.raw_body.as_deref().unwrap()).unwrap();
        let date = chrono::Local::now().date_naive().to_string();
        let normalized = body
            .replace(cwd.to_str().unwrap(), "<workspace>")
            .replace(home().to_str().unwrap(), "<fuigo-home>")
            .replace(&date, "<local-date>");
        assert!(
            normalized.as_bytes()
                == include_bytes!("fixtures/code_mode/r51-main-chat-completions.json"),
            "Code Mode off changed the recorded r51/main request bytes"
        );
        close_and_release(&conn, &[&off]).await;

        std::fs::write(
            home().join("managed_config.toml"),
            "[features]\ncode_mode = true\n",
        )
        .unwrap();
        let before = mock.requests().len();
        let on = new_session(&conn, &cwd).await;
        prompt_turn(&conn, &on, "Same clean prompt.").await;
        assert!(advertises_batch(&requests(&mock, before)[0]));
        close_and_release(&conn, &[&on]).await;
    });
}

#[test]
fn process_flag_overrides_a_user_opt_in() {
    if !isolated("process_flag_overrides_a_user_opt_in") {
        return;
    }
    // SAFETY: this test is alone in the fresh process, before any agent or mock thread starts.
    unsafe { std::env::set_var("FUIGO_CODE_MODE", "false") };
    run_agent_test(|cwd, mock| async move {
        code_mode(true);
        let (conn, _) = connect_and_auth(Client::default(), "code-mode").await;
        let session = new_session(&conn, &cwd).await;
        let requests = batch_turn(&conn, &session, &mock, "gate", "17").await;
        assert!(!advertises_batch(&requests[0]));
        assert_eq!(tool_result(&requests[1], "gate"), "Code Mode is off");
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn inner_shell_keeps_its_snapshot_window() {
    if !isolated("inner_shell_keeps_its_snapshot_window") {
        return;
    }
    run_agent_test(|_, mock| async move {
        config("[features]\ncode_mode = true\nrewind_shell_snapshots = true\n");
        let repo = fuigo_test_support::env::git_workdir();
        let cwd = repo.workspace();
        let (conn, _) = connect_and_auth(Client::default(), "code-mode").await;
        let session = new_session(&conn, cwd).await;
        batch_turn(&conn, &session, &mock, "snapshot", r#"
            tool("run_terminal_command", #{command: "printf after > README.md", description: "Edit via shell"}).ok
        "#).await;
        assert_eq!(
            std::fs::read_to_string(cwd.join("README.md")).unwrap(),
            "after"
        );
        let info = fuigo_shell::session::info::Info {
            id: session.clone(),
            cwd: cwd.to_string_lossy().into_owned(),
        };
        let dir = fuigo_shell::session::persistence::session_dir(&info);
        close_and_release(&conn, &[&session]).await;
        let points = std::fs::read_to_string(dir.join("rewind_points.jsonl")).unwrap();
        assert!(points.lines().any(|line| {
            let point: Value = serde_json::from_str(line).unwrap();
            point["shell_ran"] == true
                && point["shell_windows"].as_array().is_some_and(|windows| {
                    windows.iter().any(|window| {
                        window["start_tree"].is_string()
                            && window["end_tree"].is_string()
                            && window["start_tree"] != window["end_tree"]
                    })
                })
        }));
    });
}

#[test]
fn refused_batch_does_not_keep_its_schema_after_resume() {
    if !isolated("refused_batch_does_not_keep_its_schema_after_resume") {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        code_mode(false);
        let (conn, _) = connect_and_auth(Client::default(), "code-mode").await;
        let session = new_session(&conn, &cwd).await;
        let responses = batch_turn(&conn, &session, &mock, "refused", "42").await;
        assert!(!advertises_batch(&responses[0]));
        assert!(!advertises_batch(&responses[1]));
        assert_eq!(tool_result(&responses[1], "refused"), "Code Mode is off");
        close_and_release(&conn, &[&session]).await;

        let (conn, _) = connect_and_auth(Client::default(), "code-mode").await;
        tokio::time::timeout(
            RPC_TIMEOUT,
            conn.load_session(acp::LoadSessionRequest::new(session.clone(), cwd)),
        )
        .await
        .unwrap()
        .unwrap();
        let responses = batch_turn(&conn, &session, &mock, "refused-again", "99").await;
        assert!(!advertises_batch(&responses[0]));
        assert_eq!(tool_result(&responses[0], "refused"), "Code Mode is off");
        close_and_release(&conn, &[&session]).await;
    });
}

async fn wait_for_file(path: &Path) {
    tokio::time::timeout(RPC_TIMEOUT, async {
        while !path.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("inner command never started");
}

#[test]
fn cancel_reports_a_finished_edit_under_the_outer_id() {
    if !isolated("cancel_reports_a_finished_edit_under_the_outer_id") {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        code_mode(true);
        let (conn, _) = connect_and_auth(Client::default(), "code-mode").await;
        let session = new_session(&conn, &cwd).await;
        let batch = mock.expect_response("batch", foreground(), batch_response("cancelled", r#"
            let edit = tool("search_replace", #{file_path: "edited", old_string: "", new_string: "landed"});
            if !edit.ok { throw edit.error; }
            tool("run_terminal_command", #{command: "touch running; sleep 20", description: "Wait"});
        "#));
        let turn = conn.prompt(acp::PromptRequest::new(
            session.clone(),
            vec!["Start edit.".into()],
        ));
        let cancel = async {
            wait_for_file(&cwd.join("running")).await;
            conn.cancel(acp::CancelNotification::new(session.clone()))
                .await
                .unwrap();
        };
        let (stopped, ()) = tokio::time::timeout(RPC_TIMEOUT, async { tokio::join!(turn, cancel) })
            .await
            .unwrap();
        assert_eq!(stopped.unwrap().stop_reason, acp::StopReason::Cancelled);
        batch.assert_satisfied();
        assert_eq!(
            std::fs::read_to_string(cwd.join("edited")).unwrap(),
            "landed"
        );

        let before = mock.requests().len();
        let next = mock.expect_response("continue", foreground(), reply());
        prompt_turn(&conn, &session, "What finished?").await;
        next.assert_satisfied();
        let responses = requests(&mock, before);
        let report = batch_report(&responses[0], "cancelled");
        assert_eq!(report["reason"], "Code Mode cancelled");
        assert_eq!(
            report["calls"][0],
            json!({
                "name": "search_replace", "target": "edited", "status": "finished"
            })
        );
        assert_eq!(report["calls"][1]["status"], "stopped");
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn send_now_kills_the_command_and_keeps_one_outer_result() {
    if !isolated("send_now_kills_the_command_and_keeps_one_outer_result") {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        code_mode(true);
        let (conn, _) = connect_and_auth(Client::default(), "code-mode").await;
        let session = new_session(&conn, &cwd).await;
        let before = mock.requests().len();
        let batch = mock.expect_response("batch", foreground(), batch_response("redirected", r#"
            tool("run_terminal_command", #{command: "printf '%s' $$ > pid; touch running; sleep 3; touch escaped", description: "Wait"});
        "#));
        let first = conn.prompt(acp::PromptRequest::new(
            session.clone(),
            vec!["Start command.".into()],
        ));
        let redirect = async {
            wait_for_file(&cwd.join("running")).await;
            let response = mock.expect_response("redirect", foreground(), reply());
            conn.prompt(
                acp::PromptRequest::new(session.clone(), vec!["Change direction.".into()])
                    .meta(json!({"sendNow": true}).as_object().unwrap().clone()),
            )
            .await
            .unwrap();
            response.assert_satisfied();
        };
        let (stopped, ()) =
            tokio::time::timeout(RPC_TIMEOUT, async { tokio::join!(first, redirect) })
                .await
                .unwrap();
        assert_eq!(stopped.unwrap().stop_reason, acp::StopReason::Cancelled);
        batch.assert_satisfied();
        let responses = requests(&mock, before);
        let report = batch_report(&responses[1], "redirected");
        assert_eq!(report["reason"], "Code Mode stopped by Send Now");
        assert_eq!(report["calls"][0]["status"], "stopped");
        #[cfg(target_os = "linux")]
        {
            let pid = std::fs::read_to_string(cwd.join("pid")).unwrap();
            assert!(pid.parse::<u32>().is_ok());
            assert!(
                !Path::new("/proc").join(pid).exists(),
                "foreground shell survived Send Now"
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(3200)).await;
        assert!(!cwd.join("escaped").exists());
        let info = fuigo_shell::session::info::Info {
            id: session.clone(),
            cwd: cwd.to_string_lossy().into_owned(),
        };
        let dir = fuigo_shell::session::persistence::session_dir(&info);
        close_and_release(&conn, &[&session]).await;
        let history = std::fs::read_to_string(dir.join("chat_history.jsonl")).unwrap();
        assert!(
            !history.contains("redirected.1"),
            "inner result reached persisted history"
        );
    });
}

#[cfg(feature = "test-support")]
#[test]
fn timeout_settles_a_command_started_near_the_deadline() {
    if !isolated("timeout_settles_a_command_started_near_the_deadline") {
        return;
    }
    // SAFETY: this test is alone in the fresh process, before any agent or mock thread starts.
    unsafe { std::env::set_var("FUIGO_TEST_CODE_MODE_MS", "2600") };
    run_agent_test(|cwd, mock| async move {
        code_mode(true);
        let (conn, _) = connect_and_auth(Client::default(), "code-mode").await;
        let session = new_session(&conn, &cwd).await;
        let responses = batch_turn(&conn, &session, &mock, "expired", r#"
            tools([
                ["run_terminal_command", #{command: "sleep 1.8", description: "Use most of the budget"}],
                ["run_terminal_command", #{command: "touch running; sleep 2; touch escaped", description: "Wait past the deadline"}],
                ["read_file", #{target_file: "running"}]
            ])
        "#).await;
        let report = batch_report(&responses[1], "expired");
        assert_eq!(report["reason"], "Code Mode exceeded its wall-clock limit");
        assert_eq!(report["calls"][0]["status"], "finished");
        assert_eq!(report["calls"][1]["status"], "stopped");
        assert_eq!(
            report["calls"][2],
            json!({
                "name": "read_file", "target": "running", "status": "not started"
            })
        );
        assert!(cwd.join("running").exists());
        tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
        assert!(!cwd.join("escaped").exists());
        close_and_release(&conn, &[&session]).await;
    });
}

#[cfg(feature = "test-support")]
#[test]
fn approval_wait_does_not_spend_the_batch_budget() {
    if !isolated("approval_wait_does_not_spend_the_batch_budget") {
        return;
    }
    // SAFETY: this test is alone in the fresh process, before any agent or mock thread starts.
    unsafe { std::env::set_var("FUIGO_TEST_CODE_MODE_MS", "1000") };
    run_agent_test(|cwd, mock| async move {
        code_mode(true);
        hook(
            r#"echo '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"Verify the batch clock"}}'"#,
        );
        let client = Client {
            permission_delay: std::time::Duration::from_millis(1600),
            ..Client::default()
        };
        let (conn, _) = connect_and_auth(client.clone(), "code-mode").await;
        let session = new_session(&conn, &cwd).await;
        let responses = batch_turn(&conn, &session, &mock, "approval", r#"
            tool("run_terminal_command", #{command: "touch approved", description: "Confirm write"}).ok
        "#).await;
        assert_eq!(&*client.prompts.borrow(), &["approval.1"]);
        let report = batch_report(&responses[1], "approval");
        assert_eq!(report["result"], true);
        assert!(cwd.join("approved").exists());
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn inner_command_cannot_auto_background_at_its_own_wait_limit() {
    if !isolated("inner_command_cannot_auto_background_at_its_own_wait_limit") {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        config("[features]\ncode_mode = true\n[toolset.bash]\nauto_background_on_timeout = true\n");
        let (conn, _) = connect_and_auth(Client::default(), "code-mode").await;
        let session = new_session(&conn, &cwd).await;
        let responses = batch_turn(
            &conn,
            &session,
            &mock,
            "shell-timeout",
            r#"
            let r = tool("run_terminal_command", #{command: "touch running; sleep 2; touch escaped",
                description: "Only wait briefly", block_until_ms: 500});
            [r.ok, if r.ok { r.output } else { r.error }]
        "#,
        )
        .await;
        assert!(cwd.join("running").exists());
        tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
        assert!(!cwd.join("escaped").exists());
        let report = batch_report(&responses[1], "shell-timeout");
        assert_eq!(report["result"][0], false);
        assert_eq!(report["calls"][0]["status"], "failed");
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn script_error_keeps_completed_calls_in_the_outer_report() {
    if !isolated("script_error_keeps_completed_calls_in_the_outer_report") {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        code_mode(true);
        let (conn, _) = connect_and_auth(Client::default(), "code-mode").await;
        let session = new_session(&conn, &cwd).await;
        let responses = batch_turn(&conn, &session, &mock, "script-error", r#"
            tool("run_terminal_command", #{command: "touch completed", description: "Finish a write"});
            throw "script fixture error";
        "#).await;
        let report = batch_report(&responses[1], "script-error");
        assert!(
            report["reason"]
                .as_str()
                .unwrap()
                .contains("script fixture error")
        );
        assert_eq!(report["calls"][0]["status"], "finished");
        assert!(cwd.join("completed").exists());
        close_and_release(&conn, &[&session]).await;
    });
}

const SPAWN_ID: &str = "spawn-child";
const CHILD_SHELL_ID: &str = "child-shell";

fn call_response(id: &str, name: &str, args: Value) -> ScriptedResponse {
    ScriptedResponse::sse(chat_completions_reasoning_then_tool_call_events(
        "",
        id,
        name,
        &args.to_string(),
        MODEL,
    ))
}

/// A background subagent starts a foreground command on the terminal it shares with this session and keeps it
/// running until the test writes `release-child`. Returns the child's last turn, answered once the command ends.
async fn start_subagent_command(
    conn: &acp::ClientSideConnection,
    session: &acp::SessionId,
    mock: &MockInferenceServer,
    cwd: &Path,
) -> fuigo_test_support::InferenceExpectation {
    let spawn = mock.expect_response(
        "spawn",
        foreground(),
        call_response(
            SPAWN_ID,
            "spawn_subagent",
            json!({
                "description": "Shared terminal child",
                "prompt": "Run the long check.",
                "subagent_type": "general-purpose",
                "background": true,
            }),
        ),
    );
    // Only the parent's history holds the spawn call, so the child's turns fall through to the next two.
    let parent_end = mock.expect_response("parent-end", foreground().containing(SPAWN_ID), reply());
    let child_shell = mock.expect_response(
        "child-shell",
        foreground(),
        call_response(
            CHILD_SHELL_ID,
            SHELL,
            json!({
                "command": "touch child-running; i=0; while [ ! -f release-child ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done; touch child-done",
                "description": "Child work",
            }),
        ),
    );
    let child_end = mock.expect_response(
        "child-end",
        foreground().containing(CHILD_SHELL_ID),
        reply(),
    );
    prompt_turn(conn, session, "Start the child.").await;
    spawn.assert_satisfied();
    parent_end.assert_satisfied();
    wait_for_file(&cwd.join("child-running")).await;
    child_shell.assert_satisfied();
    child_end
}

/// The batch has ended; the child's command must still be running and finish on its own terms.
async fn assert_subagent_command_survived(
    cwd: &Path,
    mut child_end: fuigo_test_support::InferenceExpectation,
) {
    assert!(!cwd.join("child-done").exists());
    std::fs::write(cwd.join("release-child"), "").unwrap();
    tokio::time::timeout(RPC_TIMEOUT, async {
        while !cwd.join("child-done").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the parent's batch end killed the subagent's command");
    tokio::time::timeout(RPC_TIMEOUT, child_end.wait_satisfied())
        .await
        .unwrap();
}

const PARENT_BATCH: &str = r#"
    tool("run_terminal_command", #{command: "printf '%s' $$ > pid; touch running; sleep 20", description: "Wait"});
"#;

/// The batch's own command was killed and reaped before its one outer result.
fn assert_batch_command_settled(cwd: &Path) {
    let pid = std::fs::read_to_string(cwd.join("pid")).unwrap();
    assert!(pid.parse::<u32>().is_ok());
    #[cfg(target_os = "linux")]
    assert!(
        !Path::new("/proc").join(pid).exists(),
        "the batch's own command survived its end"
    );
}

#[derive(Clone, Copy)]
enum BatchEnd {
    SendNow,
    Cancel,
}

fn subagent_command_survives(end: BatchEnd) {
    run_agent_test(move |cwd, mock| async move {
        code_mode(true);
        let (conn, _) = connect_and_auth(Client::default(), "code-mode").await;
        let session = new_session(&conn, &cwd).await;
        let child_end = start_subagent_command(&conn, &session, &mock, &cwd).await;

        let batch = mock.expect_response(
            "batch",
            foreground(),
            batch_response("parent-batch", PARENT_BATCH),
        );
        let first = conn.prompt(acp::PromptRequest::new(
            session.clone(),
            vec!["Start the batch.".into()],
        ));
        let stop = async {
            wait_for_file(&cwd.join("running")).await;
            match end {
                BatchEnd::SendNow => {
                    let response = mock.expect_response("redirect", foreground(), reply());
                    conn.prompt(
                        acp::PromptRequest::new(session.clone(), vec!["Change direction.".into()])
                            .meta(json!({"sendNow": true}).as_object().unwrap().clone()),
                    )
                    .await
                    .unwrap();
                    response.assert_satisfied();
                }
                BatchEnd::Cancel => conn
                    .cancel(
                        acp::CancelNotification::new(session.clone()).meta(
                            json!({"cancelSubagents": false})
                                .as_object()
                                .unwrap()
                                .clone(),
                        ),
                    )
                    .await
                    .unwrap(),
            }
        };
        let (stopped, ()) = tokio::time::timeout(RPC_TIMEOUT, async { tokio::join!(first, stop) })
            .await
            .unwrap();
        assert_eq!(stopped.unwrap().stop_reason, acp::StopReason::Cancelled);
        batch.assert_satisfied();
        if let BatchEnd::Cancel = end {
            // A cancel is a notification: the prompt can answer before the teardown has settled the batch.
            let pid = Path::new("/proc").join(std::fs::read_to_string(cwd.join("pid")).unwrap());
            tokio::time::timeout(RPC_TIMEOUT, async {
                while pid.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the batch's own command survived the cancel");
        }
        assert_batch_command_settled(&cwd);
        assert_subagent_command_survived(&cwd, child_end).await;
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn subagent_command_survives_the_parent_batch_send_now() {
    if !isolated("subagent_command_survives_the_parent_batch_send_now") {
        return;
    }
    subagent_command_survives(BatchEnd::SendNow);
}

#[test]
fn subagent_command_survives_the_parent_batch_cancel() {
    if !isolated("subagent_command_survives_the_parent_batch_cancel") {
        return;
    }
    subagent_command_survives(BatchEnd::Cancel);
}

#[cfg(feature = "test-support")]
#[test]
fn subagent_command_survives_the_parent_batch_time_limit() {
    if !isolated("subagent_command_survives_the_parent_batch_time_limit") {
        return;
    }
    // SAFETY: this test is alone in the fresh process, before any agent or mock thread starts.
    unsafe { std::env::set_var("FUIGO_TEST_CODE_MODE_MS", "1500") };
    run_agent_test(|cwd, mock| async move {
        code_mode(true);
        let (conn, _) = connect_and_auth(Client::default(), "code-mode").await;
        let session = new_session(&conn, &cwd).await;
        let child_end = start_subagent_command(&conn, &session, &mock, &cwd).await;
        let responses = batch_turn(&conn, &session, &mock, "parent-batch", PARENT_BATCH).await;
        let report = batch_report(&responses[1], "parent-batch");
        assert_eq!(report["reason"], "Code Mode exceeded its wall-clock limit");
        assert_eq!(report["calls"][0]["status"], "stopped");
        assert!(cwd.join("running").exists());
        assert_batch_command_settled(&cwd);
        assert_subagent_command_survived(&cwd, child_end).await;
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn history_keeps_call_order_for_an_ordinary_call_and_a_batch_in_one_step() {
    if !isolated("history_keeps_call_order_for_an_ordinary_call_and_a_batch_in_one_step") {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        code_mode(true);
        std::fs::write(cwd.join("note.txt"), "plain read").unwrap();
        let (conn, _) = connect_and_auth(Client::default(), "code-mode").await;
        let session = new_session(&conn, &cwd).await;
        let mut events = chat_completions_reasoning_then_tool_call_events(
            "",
            "plain",
            "read_file",
            &json!({"target_file": "note.txt"}).to_string(),
            MODEL,
        );
        let batch_call = json!({
            "id": "chatcmpl-test",
            "object": "chat.completion.chunk",
            "created": 1234567890,
            "model": MODEL,
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 1,
                    "id": "mixed",
                    "type": "function",
                    "function": {
                        "name": "batch_tools",
                        "arguments": json!({"script": r#"tool("read_file", #{target_file: "note.txt"}).ok"#}).to_string(),
                    }
                }]},
                "finish_reason": null
            }]
        });
        events.insert(
            1,
            fuigo_test_support::SseEvent::data(batch_call.to_string()),
        );
        let before = mock.requests().len();
        let step = mock.expect_response("mixed-step", foreground(), ScriptedResponse::sse(events));
        let end = mock.expect_response("end", foreground(), reply());
        prompt_turn(&conn, &session, "Read it both ways.").await;
        step.assert_satisfied();
        end.assert_satisfied();
        let responses = requests(&mock, before);
        let order: Vec<_> = responses[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "tool")
            .map(|message| message["tool_call_id"].as_str().unwrap())
            .collect();
        assert_eq!(order, ["plain", "mixed"], "history must follow call order");
        assert!(tool_result(&responses[1], "plain").contains("plain read"));
        assert_eq!(batch_report(&responses[1], "mixed")["result"], true);
        close_and_release(&conn, &[&session]).await;
    });
}

async fn connect_with_client_terminal(
    client: Client,
) -> (acp::ClientSideConnection, acp::InitializeResponse) {
    acp_harness::connect_client_with_terminal(
        client,
        "code-mode",
        acp_harness::spawn_agent_local(),
        Default::default(),
        true,
    )
    .await
}

#[test]
fn batch_runs_its_command_on_the_client_terminal() {
    if !isolated("batch_runs_its_command_on_the_client_terminal") {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        code_mode(true);
        let client = Client::default();
        let (conn, _) = connect_with_client_terminal(client.clone()).await;
        let session = new_session(&conn, &cwd).await;
        let responses = batch_turn(&conn, &session, &mock, "on-client", r#"
            let r = tool("run_terminal_command", #{command: "touch never-local", description: "Client check"});
            [r.ok, r.output.contains("ran on the client terminal")]
        "#).await;
        let report = batch_report(&responses[1], "on-client");
        assert_eq!(report["result"], json!([true, true]));
        assert_eq!(report["calls"][0]["status"], "finished");
        assert!(!cwd.join("never-local").exists(), "the command ran locally");
        assert_eq!(
            &*client.terminal.seen.borrow(),
            &["create", "wait", "release:client-term"]
        );
        close_and_release(&conn, &[&session]).await;
    });
}

#[derive(Clone, Copy)]
enum ClientBatchEnd {
    Stop,
    SendNow,
    #[cfg(feature = "test-support")]
    TimeLimit,
}

const CLIENT_BATCH: &str = r#"
    tool("run_terminal_command", #{command: "sleep 20", description: "Wait on the client"});
"#;

/// The client never answers `stalled` for the batch's command. The batch end must not wait past the terminal bound,
/// and the session must take the next turn.
fn client_batch_end_is_bounded(end: ClientBatchEnd, stalled: Unanswered) {
    run_agent_test(move |cwd, mock| async move {
        code_mode(true);
        let client = Client::default();
        client.terminal.stall.set(Some(stalled));
        let terminal = client.terminal.clone();
        let (conn, _) = connect_with_client_terminal(client).await;
        let session = new_session(&conn, &cwd).await;
        let running = if let Unanswered::Create = stalled {
            "create"
        } else {
            "wait"
        };
        let ended = match end {
            #[cfg(feature = "test-support")]
            ClientBatchEnd::TimeLimit => {
                let started = std::time::Instant::now();
                let responses =
                    batch_turn(&conn, &session, &mock, "client-batch", CLIENT_BATCH).await;
                let report = batch_report(&responses[1], "client-batch");
                assert_eq!(report["reason"], "Code Mode exceeded its wall-clock limit");
                assert_eq!(report["calls"][0]["status"], "stopped");
                // The limit itself is 1.5 s in this process.
                started
                    .elapsed()
                    .saturating_sub(std::time::Duration::from_millis(1500))
            }
            ClientBatchEnd::Stop | ClientBatchEnd::SendNow => {
                let batch = mock.expect_response(
                    "batch",
                    foreground(),
                    batch_response("client-batch", CLIENT_BATCH),
                );
                let first = conn.prompt(acp::PromptRequest::new(
                    session.clone(),
                    vec!["Start the batch.".into()],
                ));
                let stop = async {
                    terminal.wait_for(running).await;
                    let started = std::time::Instant::now();
                    if let ClientBatchEnd::SendNow = end {
                        let response = mock.expect_response("redirect", foreground(), reply());
                        conn.prompt(
                            acp::PromptRequest::new(
                                session.clone(),
                                vec!["Change direction.".into()],
                            )
                            .meta(json!({"sendNow": true}).as_object().unwrap().clone()),
                        )
                        .await
                        .unwrap();
                        response.assert_satisfied();
                    } else {
                        conn.cancel(acp::CancelNotification::new(session.clone()))
                            .await
                            .unwrap();
                    }
                    started
                };
                let (stopped, started) =
                    tokio::time::timeout(RPC_TIMEOUT, async { tokio::join!(first, stop) })
                        .await
                        .expect("the batch end waited on the client");
                assert_eq!(stopped.unwrap().stop_reason, acp::StopReason::Cancelled);
                batch.assert_satisfied();
                // The cancel is a notification: only the next turn shows the session is free again.
                let next = mock.expect_response("next", foreground(), reply());
                prompt_turn(&conn, &session, "Next request.").await;
                next.assert_satisfied();
                started.elapsed()
            }
        };
        assert!(
            ended < fuigo_tools::batch::END_BOUND * 2,
            "{stalled:?}: the batch end took {ended:?}"
        );
        #[cfg(feature = "test-support")]
        if let ClientBatchEnd::TimeLimit = end {
            let next = mock.expect_response("next", foreground(), reply());
            prompt_turn(&conn, &session, "Next request.").await;
            next.assert_satisfied();
        }
        if let Unanswered::Kill = stalled {
            // The kill is never answered; the release must still reach the client.
            terminal.wait_for("release:client-term").await;
        }
        if let Unanswered::Create = stalled {
            // The client creates the terminal after the batch ended: it is killed and released then.
            let late = terminal.late_create.borrow_mut().take();
            let _ = late.expect("held terminal/create").send(());
            terminal.wait_for("kill:late").await;
            terminal.wait_for("release:late").await;
        }
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn client_terminal_stop_does_not_wait_on_an_unanswered_create() {
    if !isolated("client_terminal_stop_does_not_wait_on_an_unanswered_create") {
        return;
    }
    client_batch_end_is_bounded(ClientBatchEnd::Stop, Unanswered::Create);
}

#[test]
fn client_terminal_stop_does_not_wait_on_an_unanswered_kill() {
    if !isolated("client_terminal_stop_does_not_wait_on_an_unanswered_kill") {
        return;
    }
    client_batch_end_is_bounded(ClientBatchEnd::Stop, Unanswered::Kill);
}

#[test]
fn client_terminal_stop_does_not_wait_on_an_unanswered_release() {
    if !isolated("client_terminal_stop_does_not_wait_on_an_unanswered_release") {
        return;
    }
    client_batch_end_is_bounded(ClientBatchEnd::Stop, Unanswered::Release);
}

#[test]
fn client_terminal_send_now_does_not_wait_on_an_unanswered_create() {
    if !isolated("client_terminal_send_now_does_not_wait_on_an_unanswered_create") {
        return;
    }
    client_batch_end_is_bounded(ClientBatchEnd::SendNow, Unanswered::Create);
}

#[test]
fn client_terminal_send_now_does_not_wait_on_an_unanswered_kill() {
    if !isolated("client_terminal_send_now_does_not_wait_on_an_unanswered_kill") {
        return;
    }
    client_batch_end_is_bounded(ClientBatchEnd::SendNow, Unanswered::Kill);
}

#[test]
fn client_terminal_send_now_does_not_wait_on_an_unanswered_release() {
    if !isolated("client_terminal_send_now_does_not_wait_on_an_unanswered_release") {
        return;
    }
    client_batch_end_is_bounded(ClientBatchEnd::SendNow, Unanswered::Release);
}

#[cfg(feature = "test-support")]
fn client_time_limit_is_bounded(name: &str, stalled: Unanswered) {
    if !isolated(name) {
        return;
    }
    // SAFETY: this test is alone in the fresh process, before any agent or mock thread starts.
    unsafe { std::env::set_var("FUIGO_TEST_CODE_MODE_MS", "1500") };
    client_batch_end_is_bounded(ClientBatchEnd::TimeLimit, stalled);
}

#[cfg(feature = "test-support")]
#[test]
fn client_terminal_time_limit_does_not_wait_on_an_unanswered_create() {
    client_time_limit_is_bounded(
        "client_terminal_time_limit_does_not_wait_on_an_unanswered_create",
        Unanswered::Create,
    );
}

#[cfg(feature = "test-support")]
#[test]
fn client_terminal_time_limit_does_not_wait_on_an_unanswered_kill() {
    client_time_limit_is_bounded(
        "client_terminal_time_limit_does_not_wait_on_an_unanswered_kill",
        Unanswered::Kill,
    );
}

#[cfg(feature = "test-support")]
#[test]
fn client_terminal_time_limit_does_not_wait_on_an_unanswered_release() {
    client_time_limit_is_bounded(
        "client_terminal_time_limit_does_not_wait_on_an_unanswered_release",
        Unanswered::Release,
    );
}

#[cfg(feature = "test-support")]
/// The step's two calls: a batch that finishes soon, then an ordinary command the step starts after the batch ended.
fn gap_step_events(batch_command: &str) -> Vec<fuigo_test_support::SseEvent> {
    let mut events = chat_completions_reasoning_then_tool_call_events(
        "",
        "gap-batch",
        "batch_tools",
        &json!({"script": format!(r#"tool("run_terminal_command", #{{command: "{batch_command}", description: "Finish soon"}}).ok"#)}).to_string(),
        MODEL,
    );
    let later = json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 1234567890,
        "model": MODEL,
        "choices": [{
            "index": 0,
            "delta": {"tool_calls": [{
                "index": 1,
                "id": "later",
                "type": "function",
                "function": {
                    "name": SHELL,
                    "arguments": json!({
                        "command": "printf '%s' $$ > later-pid; touch later-running; exec sleep 30",
                        "description": "Start after the batch",
                    }).to_string(),
                }
            }]},
            "finish_reason": null
        }]
    });
    events.insert(1, fuigo_test_support::SseEvent::data(later.to_string()));
    events
}

/// Stop with `cancelSubagents` false, or Send Now, while the batch is still ending: the batch finishes after the cancel
/// has read that, but before the turn is aborted, and the step's next call starts a command. That command is this
/// session's and must be settled (Send Now hands it off), not left running, and the next turn must run.
#[cfg(feature = "test-support")]
fn local_command_started_after_the_batch_ended(name: &str, end: BatchEnd) {
    if !isolated(name) {
        return;
    }
    // SAFETY: this test is alone in the fresh process, before any agent or mock thread starts.
    unsafe { std::env::set_var("FUIGO_TEST_CANCEL_GAP_MS", "4000") };
    run_agent_test(move |cwd, mock| async move {
        code_mode(true);
        let (conn, _) = connect_and_auth(Client::default(), "code-mode").await;
        let session = new_session(&conn, &cwd).await;
        let events = gap_step_events("touch batch-running; sleep 1");
        let before = mock.requests().len();
        let step = mock.expect_response("gap-step", foreground(), ScriptedResponse::sse(events));
        let first = conn.prompt(acp::PromptRequest::new(
            session.clone(),
            vec!["Start both.".into()],
        ));
        let redirect = async {
            wait_for_file(&cwd.join("batch-running")).await;
            match end {
                BatchEnd::SendNow => {
                    let response = mock.expect_response("redirect", foreground(), reply());
                    conn.prompt(
                        acp::PromptRequest::new(session.clone(), vec!["Change direction.".into()])
                            .meta(json!({"sendNow": true}).as_object().unwrap().clone()),
                    )
                    .await
                    .unwrap();
                    response.assert_satisfied();
                }
                BatchEnd::Cancel => conn
                    .cancel(
                        acp::CancelNotification::new(session.clone()).meta(
                            json!({"cancelSubagents": false})
                                .as_object()
                                .unwrap()
                                .clone(),
                        ),
                    )
                    .await
                    .unwrap(),
            }
        };
        let (stopped, ()) =
            tokio::time::timeout(RPC_TIMEOUT, async { tokio::join!(first, redirect) })
                .await
                .unwrap();
        assert_eq!(stopped.unwrap().stop_reason, acp::StopReason::Cancelled);
        step.assert_satisfied();
        assert!(
            cwd.join("later-running").exists(),
            "the step's next command did not start inside the gap"
        );
        let pid = std::fs::read_to_string(cwd.join("later-pid")).unwrap();
        // `kill -0` through the test helper works on Linux and macOS; unknown counts as alive.
        let pid: u32 = pid.trim().parse().unwrap();
        let alive = || {
            fuigo_test_support::pid_liveness(pid) != fuigo_test_support::process::PidLiveness::Gone
        };
        // A cancel is a notification, so Stop gets a poll; it stays far below the command's own 30 s life.
        let settled = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while alive() && !matches!(end, BatchEnd::SendNow) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        let still_running = alive();
        // Clean up before asserting, so a failure leaves nothing running.
        let _ = std::process::Command::new("kill")
            .arg(pid.to_string())
            .status();
        let responses = requests(&mock, before);
        // Only Send Now makes a second request in this turn; Stop has none.
        let handed_off = matches!(end, BatchEnd::SendNow) && {
            assert_eq!(batch_report(&responses[1], "gap-batch")["result"], true);
            tool_result(&responses[1], "later").contains("moved to the background")
        };
        assert!(
            handed_off || (settled.is_ok() && !still_running),
            "the stop left this session's command running"
        );
        let next = mock.expect_response("next", foreground(), reply());
        prompt_turn(&conn, &session, "Next request.").await;
        next.assert_satisfied();
        close_and_release(&conn, &[&session]).await;
    });
}

#[cfg(feature = "test-support")]
#[test]
fn send_now_moves_a_command_started_after_the_batch_ended() {
    local_command_started_after_the_batch_ended(
        "send_now_moves_a_command_started_after_the_batch_ended",
        BatchEnd::SendNow,
    );
}

#[cfg(feature = "test-support")]
#[test]
fn stop_kills_a_command_started_after_the_batch_ended() {
    local_command_started_after_the_batch_ended(
        "stop_kills_a_command_started_after_the_batch_ended",
        BatchEnd::Cancel,
    );
}

/// The same gap on the client terminal: the step's later command runs on the client and is killed and released there.
/// With `hold`, the client has not answered that command's create when the turn is aborted: it is killed and
/// released once the answer comes.
#[cfg(feature = "test-support")]
fn client_command_started_after_the_batch_ended(name: &str, end: BatchEnd, hold: bool) {
    if !isolated(name) {
        return;
    }
    // SAFETY: this test is alone in the fresh process, before any agent or mock thread starts.
    unsafe { std::env::set_var("FUIGO_TEST_CANCEL_GAP_MS", "4000") };
    run_agent_test(move |cwd, mock| async move {
        code_mode(true);
        let client = Client::default();
        client.terminal.gap.set(true);
        client.terminal.hold_later.set(hold);
        let terminal = client.terminal.clone();
        let (conn, _) = connect_with_client_terminal(client).await;
        let session = new_session(&conn, &cwd).await;
        let step = mock.expect_response(
            "gap-step",
            foreground(),
            ScriptedResponse::sse(gap_step_events("true")),
        );
        let first = conn.prompt(acp::PromptRequest::new(
            session.clone(),
            vec!["Start both.".into()],
        ));
        let redirect = async {
            terminal.wait_for("wait").await;
            match end {
                BatchEnd::SendNow => {
                    let response = mock.expect_response("redirect", foreground(), reply());
                    conn.prompt(
                        acp::PromptRequest::new(session.clone(), vec!["Change direction.".into()])
                            .meta(json!({"sendNow": true}).as_object().unwrap().clone()),
                    )
                    .await
                    .unwrap();
                    response.assert_satisfied();
                }
                BatchEnd::Cancel => conn
                    .cancel(
                        acp::CancelNotification::new(session.clone()).meta(
                            json!({"cancelSubagents": false})
                                .as_object()
                                .unwrap()
                                .clone(),
                        ),
                    )
                    .await
                    .unwrap(),
            }
        };
        let (stopped, ()) =
            tokio::time::timeout(RPC_TIMEOUT, async { tokio::join!(first, redirect) })
                .await
                .unwrap();
        assert_eq!(stopped.unwrap().stop_reason, acp::StopReason::Cancelled);
        step.assert_satisfied();
        if hold {
            // The turn is over and the client still holds the create: it answers now.
            let late = terminal.late_create.borrow_mut().take();
            let _ = late.expect("held terminal/create").send(());
        }
        terminal.wait_for("kill:later").await;
        terminal.wait_for("release:later").await;
        let next = mock.expect_response("next", foreground(), reply());
        prompt_turn(&conn, &session, "Next request.").await;
        next.assert_satisfied();
        close_and_release(&conn, &[&session]).await;
    });
}

#[cfg(feature = "test-support")]
#[test]
fn client_terminal_stop_settles_a_command_started_after_the_batch_ended() {
    client_command_started_after_the_batch_ended(
        "client_terminal_stop_settles_a_command_started_after_the_batch_ended",
        BatchEnd::Cancel,
        false,
    );
}

#[cfg(feature = "test-support")]
#[test]
fn client_terminal_stop_settles_a_command_whose_create_was_unanswered() {
    client_command_started_after_the_batch_ended(
        "client_terminal_stop_settles_a_command_whose_create_was_unanswered",
        BatchEnd::Cancel,
        true,
    );
}

#[cfg(feature = "test-support")]
#[test]
fn client_terminal_send_now_settles_a_command_started_after_the_batch_ended() {
    client_command_started_after_the_batch_ended(
        "client_terminal_send_now_settles_a_command_started_after_the_batch_ended",
        BatchEnd::SendNow,
        false,
    );
}

#[cfg(feature = "test-support")]
#[test]
fn client_terminal_send_now_settles_a_command_whose_create_was_unanswered() {
    client_command_started_after_the_batch_ended(
        "client_terminal_send_now_settles_a_command_whose_create_was_unanswered",
        BatchEnd::SendNow,
        true,
    );
}

/// With no batch ending, Stop and Send Now on the client terminal send exactly the requests they sent before:
/// the ordinary command is left to the client.
fn client_ordinary_command_stop_is_unchanged(name: &str, end: BatchEnd) {
    if !isolated(name) {
        return;
    }
    run_agent_test(move |cwd, mock| async move {
        code_mode(false);
        let client = Client::default();
        client.terminal.stall.set(Some(Unanswered::Release));
        let terminal = client.terminal.clone();
        let (conn, _) = connect_with_client_terminal(client).await;
        let session = new_session(&conn, &cwd).await;
        let step = mock.expect_response(
            "ordinary",
            foreground(),
            ScriptedResponse::sse(chat_completions_reasoning_then_tool_call_events(
                "",
                "ordinary",
                SHELL,
                &json!({"command": "sleep 20", "description": "Wait on the client"}).to_string(),
                MODEL,
            )),
        );
        let first = conn.prompt(acp::PromptRequest::new(
            session.clone(),
            vec!["Run it.".into()],
        ));
        let stop = async {
            terminal.wait_for("wait").await;
            match end {
                BatchEnd::SendNow => {
                    let response = mock.expect_response("redirect", foreground(), reply());
                    conn.prompt(
                        acp::PromptRequest::new(session.clone(), vec!["Change direction.".into()])
                            .meta(json!({"sendNow": true}).as_object().unwrap().clone()),
                    )
                    .await
                    .unwrap();
                    response.assert_satisfied();
                }
                BatchEnd::Cancel => conn
                    .cancel(acp::CancelNotification::new(session.clone()))
                    .await
                    .unwrap(),
            }
        };
        let (stopped, ()) = tokio::time::timeout(RPC_TIMEOUT, async { tokio::join!(first, stop) })
            .await
            .unwrap();
        assert_eq!(stopped.unwrap().stop_reason, acp::StopReason::Cancelled);
        step.assert_satisfied();
        let next = mock.expect_response("next", foreground(), reply());
        prompt_turn(&conn, &session, "Next request.").await;
        next.assert_satisfied();
        assert_eq!(
            &*terminal.seen.borrow(),
            &["create", "wait"],
            "Stop and Send Now with no batch ending must send no further request"
        );
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn client_terminal_stop_without_a_batch_sends_no_further_request() {
    client_ordinary_command_stop_is_unchanged(
        "client_terminal_stop_without_a_batch_sends_no_further_request",
        BatchEnd::Cancel,
    );
}

#[test]
fn client_terminal_send_now_without_a_batch_sends_no_further_request() {
    client_ordinary_command_stop_is_unchanged(
        "client_terminal_send_now_without_a_batch_sends_no_further_request",
        BatchEnd::SendNow,
    );
}

/// The client reuses the id of a `terminal/create` it is still holding for the ended batch, for the step's next
/// ordinary command. The late answer must leave that running command alone.
#[test]
fn a_late_create_with_an_id_in_use_leaves_the_newer_command_alone() {
    if !isolated("a_late_create_with_an_id_in_use_leaves_the_newer_command_alone") {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        code_mode(true);
        let client = Client::default();
        client.terminal.stall.set(Some(Unanswered::Create));
        let terminal = client.terminal.clone();
        let (conn, _) = connect_with_client_terminal(client).await;
        let session = new_session(&conn, &cwd).await;
        let batch = mock.expect_response(
            "batch",
            foreground(),
            batch_response("client-batch", CLIENT_BATCH),
        );
        let first = conn.prompt(acp::PromptRequest::new(
            session.clone(),
            vec!["Start the batch.".into()],
        ));
        let stop = async {
            terminal.wait_for("create").await;
            conn.cancel(acp::CancelNotification::new(session.clone()))
                .await
                .unwrap();
        };
        let (stopped, ()) = tokio::time::timeout(RPC_TIMEOUT, async { tokio::join!(first, stop) })
            .await
            .expect("the batch end waited on the client");
        assert_eq!(stopped.unwrap().stop_reason, acp::StopReason::Cancelled);
        batch.assert_satisfied();

        // The next turn's ordinary command gets the id `late` and keeps running.
        let ordinary = mock.expect_response(
            "ordinary",
            foreground(),
            ScriptedResponse::sse(chat_completions_reasoning_then_tool_call_events(
                "",
                "ordinary",
                SHELL,
                &json!({"command": "sleep 20", "description": "Wait on the client"}).to_string(),
                MODEL,
            )),
        );
        let after = mock.expect_response("after", foreground(), reply());
        let second = conn.prompt(acp::PromptRequest::new(
            session.clone(),
            vec!["Run it.".into()],
        ));
        let answer_late = async {
            terminal.wait_for("wait").await;
            let late = terminal.late_create.borrow_mut().take();
            let _ = late.expect("held terminal/create").send(());
            // The newer command exits after the late answer is on the wire, and its release needs further requests
            // to the client. The release is the event after which the late create has been handled.
            terminal.wait_for("release:late").await;
        };
        let (done, ()) =
            tokio::time::timeout(RPC_TIMEOUT, async { tokio::join!(second, answer_late) })
                .await
                .unwrap();
        assert_eq!(done.unwrap().stop_reason, acp::StopReason::EndTurn);
        ordinary.assert_satisfied();
        after.assert_satisfied();
        let next = mock.expect_response("next", foreground(), reply());
        prompt_turn(&conn, &session, "Next request.").await;
        next.assert_satisfied();
        {
            let seen = terminal.seen.borrow();
            let releases = seen.iter().filter(|call| *call == "release:late").count();
            assert!(
                !seen.iter().any(|call| call == "kill:late") && releases == 1,
                "the late create killed or released the newer command that holds its id: {seen:?}"
            );
        }
        close_and_release(&conn, &[&session]).await;
    });
}
