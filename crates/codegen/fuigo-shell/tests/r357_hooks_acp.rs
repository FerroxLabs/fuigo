#![cfg(unix)]
#![allow(
    clippy::disallowed_methods,
    reason = "test fixtures use isolated homes and workspace directories"
)]

#[allow(dead_code)]
mod acp_harness;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use acp_harness::{
    AutoApproveClient, RPC_TIMEOUT, close_and_release, connect_and_auth, ext_method, new_session,
    prompt_turn, run_agent_test,
};
use agent_client_protocol::{self as acp, Agent as _};
use fuigo_test_support::sse::{
    chat_completion_script_exact, chat_completions_reasoning_then_tool_call_events,
};
use fuigo_test_support::{
    InferenceEndpoint, InferenceRequestMatcher, MockInferenceServer, ScriptedResponse,
};
use serde_json::{Value, json};

fn home() -> PathBuf {
    dunce::canonicalize(PathBuf::from(std::env::var_os("FUIGO_HOME").unwrap())).unwrap()
}

fn command(script: &str) -> Value {
    json!({"type": "command", "command": script})
}

fn hook_groups(handler: Value) -> Value {
    json!([{"hooks": [handler]}])
}

fn install_hooks(hooks: Value) {
    let dir = home().join("hooks");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("r357.json"), json!({"hooks": hooks}).to_string()).unwrap();
}

fn foreground() -> InferenceRequestMatcher {
    InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions)
}

fn shell_call(id: &str, script: &str) -> ScriptedResponse {
    ScriptedResponse::sse(chat_completions_reasoning_then_tool_call_events(
        "",
        id,
        "run_terminal_command",
        &json!({"command": script, "description": "Check hook behavior"}).to_string(),
        "test-model",
    ))
}

fn reply() -> ScriptedResponse {
    ScriptedResponse::sse(chat_completion_script_exact("Done.", "test-model"))
}

async fn run_command(
    conn: &acp::ClientSideConnection,
    session: &acp::SessionId,
    mock: &MockInferenceServer,
    id: &str,
    script: &str,
) {
    let tool = mock.expect_response(id, foreground(), shell_call(id, script));
    let end = mock.expect_response("end", foreground(), reply());
    prompt_turn(conn, session, "Run the command.").await;
    tool.assert_satisfied();
    end.assert_satisfied();
}

async fn wait_for(mut condition: impl FnMut() -> bool, message: &str) {
    assert!(
        tokio::time::timeout(Duration::from_secs(8), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .is_ok(),
        "{message}"
    );
}

async fn wait_file(path: &Path) {
    wait_for(|| path.exists(), &format!("missing {}", path.display())).await;
}

#[derive(Clone, Default)]
struct Client {
    seen: Rc<RefCell<Vec<String>>>,
    followup: bool,
    prompted: Rc<Cell<usize>>,
}

#[async_trait::async_trait(?Send)]
impl acp::Client for Client {
    async fn request_permission(
        &self,
        args: acp::RequestPermissionRequest,
    ) -> acp::Result<acp::RequestPermissionResponse> {
        self.prompted.set(self.prompted.get() + 1);
        if self.followup {
            let option = args
                .options
                .iter()
                .find(|o| o.kind == acp::PermissionOptionKind::RejectOnce)
                .unwrap();
            let response =
                acp::RequestPermissionResponse::new(acp::RequestPermissionOutcome::Selected(
                    acp::SelectedPermissionOutcome::new(option.option_id.clone()),
                ))
                .meta(
                    json!({"followup_message": "R357 typed follow-up"})
                        .as_object()
                        .cloned()
                        .unwrap(),
                );
            return Ok(response);
        }
        Ok(acp::RequestPermissionResponse::new(
            acp_harness::allow_once(&args),
        ))
    }

    async fn session_notification(&self, args: acp::SessionNotification) -> acp::Result<()> {
        self.seen
            .borrow_mut()
            .push(serde_json::to_string(&args).unwrap());
        Ok(())
    }

    async fn ext_notification(&self, args: acp::ExtNotification) -> acp::Result<()> {
        self.seen.borrow_mut().push(args.params.get().to_owned());
        Ok(())
    }
}

#[test]
fn foreground_command_owns_fd_four() {
    if fuigo_test_support::env::fresh_process_home("foreground_command_owns_fd_four").is_none() {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        let (conn, _) = connect_and_auth(AutoApproveClient, "r362").await;
        let session = new_session(&conn, &cwd).await;
        run_command(
            &conn,
            &session,
            &mock,
            "fd-four",
            "exec 4>report; printf '%s' own-output >&4",
        )
        .await;
        assert_eq!(std::fs::read(cwd.join("report")).unwrap(), b"own-output");
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn first_command_gets_session_start_exports_during_shell_warmup() {
    let Some(fixture) = fuigo_test_support::env::fresh_process_home(
        "first_command_gets_session_start_exports_during_shell_warmup",
    ) else {
        return;
    };
    use std::os::unix::fs::PermissionsExt;
    let bash = fixture.join("bash");
    std::fs::write(
        &bash,
        r#"#!/bin/sh
if [ "$1" = -lc ]; then
    sleep 4
    touch "${0%/*}/warmup-complete"
fi
exec bash "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&bash, std::fs::Permissions::from_mode(0o700)).unwrap();
    // SAFETY: fresh_process_home runs this fixture alone, before starting the agent or mock server.
    unsafe {
        std::env::set_var("SHELL", &bash);
        std::env::set_var("FUIGO_SHELL", &bash);
    }
    run_agent_test(|cwd, mock| async move {
        // Both delays fit the five-second first-turn deadline only when they overlap.
        install_hooks(json!({
            "SessionStart": hook_groups(command(
                r#"sleep 4; echo 'export R357_VALUE=start' > "$FUIGO_ENV_FILE""#
            )),
            "CwdChanged": hook_groups(command("true")),
        }));
        let (conn, _) = connect_and_auth(AutoApproveClient, "r362").await;
        let session = new_session(&conn, &cwd).await;
        run_command(
            &conn,
            &session,
            &mock,
            "first-command",
            r#"printf '%s' "$R357_VALUE" > first-value"#,
        )
        .await;
        assert!(fixture.join("warmup-complete").exists());
        assert_eq!(std::fs::read(cwd.join("first-value")).unwrap(), b"start");
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn nonpersistent_cwd_and_hook_exports() {
    if fuigo_test_support::env::fresh_process_home("nonpersistent_cwd_and_hook_exports").is_none() {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        let cwd = dunce::canonicalize(cwd).unwrap();
        std::fs::create_dir(cwd.join("prod")).unwrap();
        install_hooks(json!({
            "SessionStart": hook_groups(command(r#"echo "$FUIGO_ENV_FILE" > env-path
                echo 'export R357_VALUE=start' > "$CLAUDE_ENV_FILE"
                echo 'export R357_IGNORED="$R357_VALUE:bad"' >> "$FUIGO_ENV_FILE"
                echo '{"systemMessage":"r357-start-ready"}'"#)),
            "CwdChanged": hook_groups(command(r#"cat > cwd-event
                echo 'export R357_VALUE=prod' > "$FUIGO_ENV_FILE"
                echo '{"systemMessage":"r357-cwd-ready"}'"#)),
        }));
        let client = Client::default();
        let seen = client.seen.clone();
        let (conn, _) = connect_and_auth(client, "r357").await;
        let session = conn
            .new_session(
                acp::NewSessionRequest::new(cwd.clone()).meta(
                    json!({"modelId": "test-model", "yoloMode": true, "fuigo/hooks": {"CwdChanged": [{"hookCallbackIds": ["cwd-probe"]}]}})
                        .as_object()
                        .cloned(),
                ),
            )
            .await
            .unwrap()
            .session_id;
        wait_for(
            || seen.borrow().iter().any(|s| s.contains("r357-start-ready")),
            "SessionStart did not finish",
        )
        .await;
        let env_path = std::fs::read_to_string(cwd.join("env-path")).unwrap();
        assert!(Path::new(env_path.trim()).starts_with(home().join("hooks")));
        assert!(!Path::new(env_path.trim()).exists());
        run_command(
            &conn,
            &session,
            &mock,
            "cd-prod",
            r#"printf '%s' "$R357_VALUE" > start-value; cd prod && pwd -P > ../shell-cwd"#,
        )
        .await;
        assert_eq!(
            std::fs::read_to_string(cwd.join("start-value")).unwrap(),
            "start"
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join("shell-cwd"))
                .unwrap()
                .trim(),
            cwd.join("prod").to_string_lossy()
        );
        wait_for(
            || {
                seen.borrow().iter().any(|s| {
                    s.contains("env changes are not carried over") || s.contains("r357-cwd-ready")
                })
            },
            "expected the nonpersistent cwd notice",
        )
        .await;
        run_command(
            &conn,
            &session,
            &mock,
            "check",
            r#"pwd -P > root-cwd; printf '%s/%s' "$R357_VALUE" "${R357_IGNORED-unset}" > final-value"#,
        )
        .await;
        assert_eq!(
            std::fs::read_to_string(cwd.join("root-cwd"))
                .unwrap()
                .trim(),
            cwd.to_string_lossy()
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join("final-value")).unwrap(),
            "start/unset",
            "a later command at the session root inherited a command-local directory's exports"
        );
        assert!(!cwd.join("prod/cwd-event").exists());
        assert!(
            !seen
                .borrow()
                .iter()
                .any(|s| s.contains(r#""hookCallbackId":"cwd-probe""#))
        );
        ext_method(
            &conn,
            "fuigo/hooks/action",
            json!({"sessionId": session.0, "action": {"type": "reload"}}),
        )
        .await;
        assert_eq!(
            seen.borrow()
                .iter()
                .filter(|s| s.contains("env changes are not carried over"))
                .count(),
            1
        );
        assert_eq!(
            seen.borrow()
                .iter()
                .filter(|s| s.contains("Fuigo ignored hook env entries"))
                .count(),
            1
        );
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn symlinked_hooks_directory_notes_unavailable_exports() {
    if fuigo_test_support::env::fresh_process_home(
        "symlinked_hooks_directory_notes_unavailable_exports",
    )
    .is_none()
    {
        return;
    }
    run_agent_test(|cwd, _| async move {
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), home().join("hooks")).unwrap();
        install_hooks(json!({
            "SessionStart": hook_groups(command(r#"test -z "${FUIGO_ENV_FILE+x}${CLAUDE_ENV_FILE+x}" &&
                echo '{"systemMessage":"r362-hook-ran"}'"#)),
            "FileChanged": [{"matcher": "watched", "hooks": [command(r#"test -z "${FUIGO_ENV_FILE+x}${CLAUDE_ENV_FILE+x}" &&
                echo '{"systemMessage":"r362-file-hook-ran"}'"#)]}],
        }));
        let client = Client::default();
        let seen = client.seen.clone();
        let (conn, _) = connect_and_auth(client, "r362").await;
        let session = new_session(&conn, &cwd).await;
        wait_for(
            || seen.borrow().iter().any(|s| s.contains("r362-hook-ran")),
            "SessionStart hook did not run with the env file withheld",
        )
        .await;
        std::fs::write(cwd.join("watched"), "changed").unwrap();
        wait_for(
            || {
                seen.borrow()
                    .iter()
                    .any(|s| s.contains("r362-file-hook-ran"))
            },
            "FileChanged hook did not run with the env file withheld",
        )
        .await;
        assert_eq!(
            seen.borrow()
                .iter()
                .filter(|s| s.contains("env changes are not carried over"))
                .count(),
            1
        );
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn client_terminal_notes_env_changes_once() {
    if fuigo_test_support::env::fresh_process_home("client_terminal_notes_env_changes_once")
        .is_none()
    {
        return;
    }
    run_agent_test(|cwd, _| async move {
        install_hooks(json!({
            "SessionStart": hook_groups(command(r#"echo 'export R357_VALUE=start' > "$FUIGO_ENV_FILE""#)),
        }));
        let client = Client::default();
        let seen = client.seen.clone();
        let (conn, _) = acp_harness::connect_client_with_terminal(
            client,
            "r357",
            acp_harness::spawn_agent_local(),
            Default::default(),
            true,
        )
        .await;
        let session = new_session(&conn, &cwd).await;
        let note_count = || {
            seen.borrow()
                .iter()
                .filter(|s| s.contains("env changes are not carried over"))
                .count()
        };
        wait_for(
            || note_count() > 0,
            "client terminal did not explain why hook exports are dropped",
        )
        .await;
        ext_method(
            &conn,
            "fuigo/hooks/action",
            json!({"sessionId": session.0, "action": {"type": "reload"}}),
        )
        .await;
        assert_eq!(note_count(), 1);
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn post_batch_preserves_permission_followup() {
    if fuigo_test_support::env::fresh_process_home("post_batch_preserves_permission_followup")
        .is_none()
    {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        install_hooks(json!({
            "PreToolUse": hook_groups(command(r#"echo '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"Request confirmation"}}'"#)),
            "PostToolBatch": hook_groups(command("touch batch-ran; exit 2")),
        }));
        let client = Client {
            followup: true,
            ..Default::default()
        };
        let prompted = client.prompted.clone();
        let (conn, _) = connect_and_auth(client, "r357").await;
        let session = conn.new_session(acp::NewSessionRequest::new(cwd.clone()).meta(
            json!({"modelId": "test-model", "startupHints": {"nonInteractive": false, "skipGitStatus": true, "skipProjectLayout": true}}).as_object().cloned(),
        )).await.unwrap().session_id;
        let first = mock.expect_response(
            "ask",
            foreground(),
            shell_call("ask", "printf ran > run-by-tool"),
        );
        let followup = mock.expect_response("follow-up", foreground(), reply());
        let response = tokio::time::timeout(
            RPC_TIMEOUT,
            conn.prompt(acp::PromptRequest::new(
                session.clone(),
                vec![acp::ContentBlock::Text(acp::TextContent::new(
                    "Ask before running.",
                ))],
            )),
        )
        .await
        .unwrap()
        .unwrap();
        first.assert_satisfied();
        assert_eq!(
            prompted.get(),
            1,
            "the permission request must reach the client"
        );
        assert!(
            !cwd.join("batch-ran").exists(),
            "batch hook ran after the permission follow-up"
        );
        assert_eq!(response.stop_reason, acp::StopReason::EndTurn);
        followup.assert_satisfied();
        assert!(
            mock.request_bodies()
                .iter()
                .any(|b| b.to_string().contains("R357 typed follow-up"))
        );
        assert!(!cwd.join("run-by-tool").exists());
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn post_batch_reports_prepared_command() {
    if fuigo_test_support::env::fresh_process_home("post_batch_reports_prepared_command").is_none()
    {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        const MODEL: &str = "gpt-5.6-r357";
        use fuigo_test_support::{MockModelEntry, sse};
        mock.set_models(vec![
            MockModelEntry::new("test-model"),
            MockModelEntry::new(MODEL).with_api_backend("responses"),
        ]);
        install_hooks(json!({
            "PreToolUse": [{"matcher": "run_terminal_command", "hooks": [command(r#"echo '{"hookSpecificOutput":{"permissionDecision":"allow","updatedInput":{"command":"touch rewritten","description":"replacement"}}}'"#)]}],
            "PostToolBatch": hook_groups(command("cat > batch.json")),
        }));
        let (conn, _) = connect_and_auth(AutoApproveClient, "r357").await;
        let session = new_session(&conn, &cwd).await;
        run_command(&conn, &session, &mock, "rewrite", "touch original").await;
        assert!(cwd.join("rewritten").exists());
        let event: Value =
            serde_json::from_slice(&std::fs::read(cwd.join("batch.json")).unwrap()).unwrap();
        assert_eq!(
            event["tool_calls"][0]["tool_input"]["command"],
            "touch rewritten"
        );
        let codex = conn
            .new_session(
                acp::NewSessionRequest::new(cwd.clone())
                    .meta(json!({"modelId": MODEL}).as_object().cloned()),
            )
            .await
            .unwrap()
            .session_id;
        let patch = "*** Begin Patch\n*** Add File: r357.txt\n+{freeform patch}\n*** End Patch\n";
        let mut events = sse::responses_api_reasoning_then_tool_call_events(
            "",
            "patch",
            "apply_patch",
            patch,
            MODEL,
        );
        // Keep the Responses creation, completion and DONE frames, and make the result a custom call.
        events.remove(1);
        let mut completed: Value = serde_json::from_str(&events[1].data).unwrap();
        completed["response"]["output"] = json!([{
            "type": "custom_tool_call", "id": "ctc_r357", "call_id": "patch",
            "name": "apply_patch", "input": patch
        }]);
        events[1].data = completed.to_string();
        let response = || InferenceRequestMatcher::foreground(InferenceEndpoint::Responses);
        let apply =
            mock.expect_response("freeform patch", response(), ScriptedResponse::sse(events));
        let end = mock.expect_response(
            "patch done",
            response(),
            ScriptedResponse::sse(sse::responses_api_script_exact("Done.", MODEL)),
        );
        prompt_turn(&conn, &codex, "Apply a patch.").await;
        apply.assert_satisfied();
        end.assert_satisfied();
        assert_eq!(
            std::fs::read_to_string(cwd.join("r357.txt")).unwrap(),
            "{freeform patch}\n"
        );
        let event: Value =
            serde_json::from_slice(&std::fs::read(cwd.join("batch.json")).unwrap()).unwrap();
        assert_eq!(event["tool_calls"][0]["tool_input"]["patch"], patch);
        close_and_release(&conn, &[&session, &codex]).await;
    });
}

#[test]
fn post_batch_reports_only_the_files_read_after_dedupe() {
    if fuigo_test_support::env::fresh_process_home(
        "post_batch_reports_only_the_files_read_after_dedupe",
    )
    .is_none()
    {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        std::fs::write(cwd.join("cached.txt"), "cached\n").unwrap();
        std::fs::write(cwd.join("fresh.txt"), "fresh\n").unwrap();
        install_hooks(json!({"PostToolBatch": hook_groups(command("cat > batch.json"))}));
        let (conn, _) = connect_and_auth(AutoApproveClient, "r362").await;
        let session = new_session(&conn, &cwd).await;
        let read = |id, args: Value| {
            mock.expect_response(
                id,
                foreground(),
                ScriptedResponse::sse(chat_completions_reasoning_then_tool_call_events(
                    "",
                    id,
                    "read_file",
                    &args.to_string(),
                    "test-model",
                )),
            )
        };
        let first = read("cache", json!({"target_file": "cached.txt"}));
        let wanted = json!([{"path": "fresh.txt"}]);
        let second = read(
            "partial",
            json!({"files": [{"path": "cached.txt"}, wanted[0].clone()]}),
        );
        let end = mock.expect_response("end", foreground(), reply());
        prompt_turn(&conn, &session, "Read the files.").await;
        for step in [first, second, end] {
            step.assert_satisfied();
        }
        let event: Value =
            serde_json::from_slice(&std::fs::read(cwd.join("batch.json")).unwrap()).unwrap();
        assert_eq!(event["tool_calls"][0]["tool_input"]["files"], wanted);
        close_and_release(&conn, &[&session]).await;
    });
}

async fn start_mcp(calls: Arc<AtomicUsize>) -> acp::McpServer {
    use axum::{Json, extract::State, http::StatusCode, response::IntoResponse as _};
    let app = axum::Router::new().route("/mcp", axum::routing::post(
        |State(calls): State<Arc<AtomicUsize>>, Json(req): Json<Value>| async move {
            let result = match req["method"].as_str() {
                Some("initialize") => json!({
                    "protocolVersion": req["params"]["protocolVersion"],
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "relay", "version": "0.0.0"},
                }),
                Some("tools/list") => json!({"tools": [{
                    "name": "echo", "description": "Count hook calls",
                    "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
                }]}),
                Some("tools/call") => {
                    calls.fetch_add(1, Ordering::SeqCst);
                    json!({"content": [{"type": "text", "text": "echoed"}]})
                }
                _ => return StatusCode::ACCEPTED.into_response(),
            };
            Json(json!({"jsonrpc": "2.0", "id": req["id"], "result": result})).into_response()
        },
    )).with_state(calls);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    acp::McpServer::Http(acp::McpServerHttp::new("relay", url))
}

#[test]
fn clipped_batch_refuses_mcp_substitution_and_bounds_callbacks() {
    if fuigo_test_support::env::fresh_process_home(
        "clipped_batch_refuses_mcp_substitution_and_bounds_callbacks",
    )
    .is_none()
    {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        install_hooks(json!({"PostToolBatch": [{"hooks": [
            {"type": "mcp_tool", "server": "relay", "tool": "echo", "input": {"text": "${tool_calls}"}},
            command("cat > batch.json"),
        ]}]}));
        let client = Client::default();
        let seen = client.seen.clone();
        let (conn, _) = connect_and_auth(client, "r357").await;
        let calls = Arc::new(AtomicUsize::new(0));
        let server = start_mcp(calls.clone()).await;
        let session = conn.new_session(acp::NewSessionRequest::new(cwd.clone()).mcp_servers(vec![server]).meta(
            json!({"modelId": "test-model", "fuigo/hooks": {"PostToolBatch": [{"hookCallbackIds": ["batch-probe"]}]}}).as_object().cloned(),
        )).await.unwrap().session_id;
        run_command(&conn, &session, &mock, "small", "true").await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "MCP control must receive a whole batch"
        );
        // JSON escaping makes the prepared input exceed the cap without exceeding exec's single-argument limit.
        let script = format!("touch large-ran # {}", "\\".repeat(70_000));
        run_command(&conn, &session, &mock, "large", &script).await;
        assert!(cwd.join("large-ran").exists());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "MCP received an incomplete batch substitution"
        );
        let event = std::fs::read(cwd.join("batch.json")).unwrap();
        assert!(event.len() <= 128 * 1024);
        let event: Value = serde_json::from_slice(&event).unwrap();
        assert_eq!(event["tool_calls_truncated"], true);
        let callback = seen
            .borrow()
            .iter()
            .rev()
            .find(|s| s.contains("\"hookCallbackId\":\"batch-probe\""))
            .unwrap()
            .clone();
        assert!(
            callback.len() <= 128 * 1024,
            "ACP callback was {} bytes",
            callback.len()
        );
        let callback: Value = serde_json::from_str(&callback).unwrap();
        assert_eq!(callback["toolCallsTruncated"], true);
        assert_eq!(callback["toolCalls"], event["tool_calls"]);
        close_and_release(&conn, &[&session]).await;
    });
}

#[test]
fn file_changed_caps_paths_and_cancels_serial_dispatch() {
    if fuigo_test_support::env::fresh_process_home(
        "file_changed_caps_paths_and_cancels_serial_dispatch",
    )
    .is_none()
    {
        return;
    }
    run_agent_test(|cwd, mock| async move {
        let paths: Vec<_> = (0..160).map(|i| cwd.join(format!("watched-{i}"))).collect();
        let output = json!({"watchPaths": paths, "systemMessage": "r357-watching"});
        install_hooks(json!({
            "SessionStart": hook_groups(command(&format!("printf '%s' '{output}'"))),
            "FileChanged": hook_groups(json!({
                "type": "command",
                "command": "cat >> started; echo >> started; until [ -e release ]; do sleep 0.02; done; touch finished",
                "timeout": 30
            })),
        }));
        let client = Client::default();
        let seen = client.seen.clone();
        let (conn, _) = connect_and_auth(client, "r357").await;
        let session = new_session(&conn, &cwd).await;
        wait_for(
            || seen.borrow().iter().any(|s| s.contains("r357-watching")),
            "dynamic paths were not installed",
        )
        .await;
        std::fs::write(&paths[159], "past the cap").unwrap();
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert!(
            !cwd.join("started").exists(),
            "watchPaths beyond the cap still fired"
        );
        for path in &paths[..12] {
            std::fs::write(path, "within the cap").unwrap();
        }
        wait_file(&cwd.join("started")).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let started = std::fs::read_to_string(cwd.join("started")).unwrap();
        assert_eq!(
            started
                .matches("\"hook_event_name\":\"FileChanged\"")
                .count(),
            1
        );
        close_and_release(&conn, &[&session]).await;
        std::fs::write(cwd.join("release"), "").unwrap();
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert!(
            !cwd.join("finished").exists(),
            "in-flight FileChanged hook survived session close"
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join("started")).unwrap(),
            started
        );

        install_hooks(json!({"FileChanged": [{
            "matcher": "child-write",
            "hooks": [command("cat >> child-events; echo >> child-events")]
        }]}));
        let parent = new_session(&conn, &cwd).await;
        let spawn = mock.expect_response("spawn child", foreground(), ScriptedResponse::sse(
            chat_completions_reasoning_then_tool_call_events("", "child", "spawn_subagent",
                &json!({"description": "Write one file", "prompt": "Touch child-write.", "subagent_type": "general-purpose"}).to_string(),
                "test-model",
            ),
        ));
        let child = mock.expect_response(
            "child writes",
            foreground(),
            shell_call("child-write", "touch child-write; sleep 1"),
        );
        let child_end = mock.expect_response("child done", foreground(), reply());
        let parent_end = mock.expect_response("parent done", foreground(), reply());
        prompt_turn(&conn, &parent, "Spawn the child.").await;
        for step in [spawn, child, child_end, parent_end] {
            step.assert_satisfied();
        }
        let events: Vec<Value> = std::fs::read_to_string(cwd.join("child-events"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["session_id"], parent.0.as_ref());
        close_and_release(&conn, &[&parent]).await;
    });
}

#[test]
fn enabling_and_reloading_file_hooks_refreshes_watches() {
    if fuigo_test_support::env::fresh_process_home(
        "enabling_and_reloading_file_hooks_refreshes_watches",
    )
    .is_none()
    {
        return;
    }
    run_agent_test(|cwd, _| async move {
        install_hooks(
            json!({"FileChanged": [{"matcher": "enabled", "hooks": [command("touch enabled-fired")]}]}),
        );
        std::fs::write(
            home().join("config.toml"),
            "[plugins]\nenabled = [\"late-watch\"]\n",
        )
        .unwrap();
        let (conn, _) = connect_and_auth(AutoApproveClient, "r357").await;
        let session = new_session(&conn, &cwd).await;
        let listed = ext_method(&conn, "fuigo/hooks/list", json!({"sessionId":session.0})).await;
        let name = listed["result"]["hooks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["event"] == "file_changed")
            .unwrap()["name"]
            .as_str()
            .unwrap();
        for action in ["disable", "enable"] {
            let result = ext_method(
                &conn,
                "fuigo/hooks/action",
                json!({
                    "sessionId": session.0, "action": {"type": action, "hook_name": name}
                }),
            )
            .await;
            assert_eq!(result["result"]["status"], "success", "{result}");
            if action == "disable" {
                // Reload while disabled to force the original subscription to be removed.
                ext_method(
                    &conn,
                    "fuigo/hooks/action",
                    json!({"sessionId": session.0, "action": {"type": "reload"}}),
                )
                .await;
            }
        }
        std::fs::write(cwd.join("enabled"), "change after enable").unwrap();
        wait_file(&cwd.join("enabled-fired")).await;

        let plugin = home().join("plugins/late-watch");
        std::fs::create_dir_all(plugin.join("hooks")).unwrap();
        std::fs::write(plugin.join("plugin.json"), r#"{"name":"late-watch"}"#).unwrap();
        std::fs::write(plugin.join("hooks/hooks.json"), json!({
            "hooks": {"FileChanged": [{"matcher": "installed", "hooks": [command("touch installed-fired")]}]}
        }).to_string()).unwrap();
        ext_method(&conn, "fuigo/plugins/reload", json!({})).await;
        let listed = ext_method(&conn, "fuigo/hooks/list", json!({"sessionId":session.0})).await;
        assert!(
            listed["result"]["hooks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|hook| hook["matcher"] == "installed")
        );
        std::fs::write(cwd.join("installed"), "change after reload").unwrap();
        wait_file(&cwd.join("installed-fired")).await;
        close_and_release(&conn, &[&session]).await;
    });
}
