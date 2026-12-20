//! Parallel shell commands inside one session, and what an error or a cancel may and may not take down with it.
//!
//! - An ACP error while one call's result is being delivered must not drop its siblings: each one still completes (or is
//!   answered as cancelled), no process is left behind, and the error still surfaces. `bridge_fault` makes
//!   `handle_bridge_tool_success` report that error, because the real one is currently infallible.
//! - A subagent's cancel kills only the foreground commands that subagent owns. The parent's command, on the same
//!   terminal backend, keeps running to its own end.
// The probes are POSIX shell commands ($$, sleep) and ps.
#![cfg(unix)]
use super::support::*;
use super::*;
use fuigo_tools::computer::local::LocalTerminalBackend;
use fuigo_tools::implementations::fuigo_build::enter_plan_mode::EnterPlanModeTool;
use fuigo_tools::implementations::fuigo_build::exit_plan_mode::ExitPlanModeTool;
use fuigo_tools::registry::types::{ToolConfig, ToolServerConfig};
use std::path::Path;

fn shell_toolset() -> Vec<ToolConfig> {
    vec![ToolConfig {
        id: "FuigoBuild:run_terminal_cmd".into(),
        params: Some(
            serde_json::from_value(serde_json::json!({ "enabled_background": false })).unwrap(),
        ),
        name_override: None,
        params_name_overrides: None,
        description_override: None,
        behavior_version: None,
        kind: None,
    }]
}

fn shell_call(id: &str, command: &str) -> ToolCallResponse {
    ToolCallResponse {
        id: id.to_string(),
        kind: "function".to_string(),
        function: crate::sampling::types::ToolCallFunction::new(
            "run_terminal_cmd",
            serde_json::json!({ "command": command, "description": "batch isolation probe" })
                .to_string(),
        ),
    }
}

fn exit_plan_mode_call(id: &str) -> ToolCallResponse {
    ToolCallResponse {
        id: id.to_string(),
        kind: "function".to_string(),
        function: crate::sampling::types::ToolCallFunction::new("exit_plan_mode", "{}"),
    }
}

/// A session whose shell commands run for real on `backend`; two sessions given the same backend share one terminal.
async fn shell_actor(
    backend: &Arc<LocalTerminalBackend>,
    session_id: &str,
    subagent: bool,
    tools: Vec<ToolConfig>,
    gateway_tx: tokio::sync::mpsc::UnboundedSender<fuigo_acp_lib::AcpClientMessage>,
) -> SessionActor {
    shell_actor_ex(backend, session_id, subagent, tools, gateway_tx)
        .await
        .0
}

/// [`shell_actor`] that also hands back the session event stream.
async fn shell_actor_ex(
    backend: &Arc<LocalTerminalBackend>,
    session_id: &str,
    subagent: bool,
    tools: Vec<ToolConfig>,
    gateway_tx: tokio::sync::mpsc::UnboundedSender<fuigo_acp_lib::AcpClientMessage>,
) -> (
    SessionActor,
    tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
) {
    let (persistence_tx, _) = tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
    let (mut actor, event_rx) =
        create_test_actor_ex(0, 256_000, 85, gateway_tx, persistence_tx).await;
    actor.session_info.id = acp::SessionId::new(session_id);
    actor.startup_hints.is_subagent = subagent;
    *actor.agent.borrow_mut() = test_agent_from_config_owned(
        ToolServerConfig {
            tools,
            behavior_preset: None,
        },
        fuigo_agent::AgentDefinition::default_fuigo_build(),
        backend.clone(),
        Some(session_id.to_string()),
    )
    .await;
    actor
        .workspace_ops
        .bind_local_session(
            &actor.session_id_string(),
            actor.tool_context.cwd.as_path().to_path_buf(),
            actor.tool_context.hunk_tracker_handle.clone(),
            actor.agent.borrow().tool_bridge().toolset(),
            None,
            actor.tool_context.peer_influence.clone(),
        )
        .expect("bind_local_session must succeed");
    (actor, event_rx)
}

fn read_pid(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn pid_running(pid: u32) -> bool {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .expect("ps must run");
    let stat = String::from_utf8_lossy(&out.stdout);
    let stat = stat.trim();
    !stat.is_empty() && !stat.starts_with('Z')
}

async fn wait_for_file(path: &Path, secs: u64) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while std::time::Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    path.exists()
}

async fn results_by_call_id(
    actor: &SessionActor,
) -> std::collections::HashMap<String, Vec<String>> {
    let mut by_id: std::collections::HashMap<String, Vec<String>> = Default::default();
    for item in actor.chat_state_handle.get_conversation().await {
        if let fuigo_sampling_types::ConversationItem::ToolResult(tr) = &item {
            by_id
                .entry(tr.tool_call_id.clone())
                .or_default()
                .push(tr.content.to_string());
        }
    }
    by_id
}

/// A command that records its pid, runs for a second and prints `<name>-output`.
fn slow_command(dir: &str, name: &str) -> String {
    format!("echo $$ > {dir}/{name}.pid; sleep 1; echo ran > {dir}/{name}.done; echo {name}-output")
}

#[tokio::test(flavor = "current_thread")]
async fn an_acp_error_on_one_call_neither_loses_nor_orphans_its_siblings() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path().display().to_string();
            let backend = Arc::new(LocalTerminalBackend::new());
            let (gateway_tx, _) = tokio::sync::mpsc::unbounded_channel();
            let actor = shell_actor(&backend, "parent-session", false, shell_toolset(), gateway_tx).await;

            super::tool_calls::bridge_fault::arm("call_fail");
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                actor.execute_tool_calls(vec![
                    shell_call("call_fail", "sleep 0.3; echo fail-output"),
                    shell_call("call_b", &slow_command(&d, "b")),
                    shell_call("call_c", &slow_command(&d, "c")),
                ]),
            )
            .await;

            let hung = outcome.is_err();
            let surfaced = matches!(&outcome, Ok(Err(_)));
            let alive_at_return: Vec<bool> = ["b", "c"]
                .iter()
                .map(|n| {
                    read_pid(&dir.path().join(format!("{n}.pid"))).is_some_and(pid_running)
                })
                .collect();
            // Anything still running now would finish by itself within this window.
            tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
            let finished_unattended: Vec<bool> = ["b", "c"]
                .iter()
                .map(|n| dir.path().join(format!("{n}.done")).exists())
                .collect();
            let results = results_by_call_id(&actor).await;
            eprintln!(
                "SAFE1C-FACTS hung={hung} error_surfaced={surfaced} sibling_alive_at_return={alive_at_return:?} \
                 sibling_ran_to_end={finished_unattended:?} results={results:?}"
            );

            assert!(!hung, "the batch must not hang");
            assert!(surfaced, "the ACP error must still surface to the caller");
            for id in ["call_fail", "call_b", "call_c"] {
                assert_eq!(
                    results.get(id).map(Vec::len),
                    Some(1),
                    "{id} must have exactly one tool result: {results:?}"
                );
            }
            assert_eq!(
                alive_at_return,
                vec![false, false],
                "no sibling process may outlive the batch"
            );
            for (id, name) in [("call_b", "b"), ("call_c", "c")] {
                assert!(
                    results[id][0].contains(&format!("{name}-output")),
                    "a sibling either completes or is answered as cancelled; this one completed, so it must carry its output: {:?}",
                    results[id]
                );
            }
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn an_acp_error_in_the_body_still_answers_the_exit_plan_tail() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path().display().to_string();
            let backend = Arc::new(LocalTerminalBackend::new());
            let (gateway_tx, mut gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let mut tools = shell_toolset();
            tools.push(ToolConfig::for_tool::<EnterPlanModeTool>());
            tools.push(ToolConfig::for_tool::<ExitPlanModeTool>());
            let actor = shell_actor(&backend, "parent-session", false, tools, gateway_tx).await;
            let plan_path = dir.path().join("plan.md");
            std::fs::write(&plan_path, "# plan").unwrap();
            {
                let mut tracker = actor.plan_mode.lock();
                *tracker =
                    crate::session::plan_mode::PlanModeTracker::new(dir.path().to_path_buf());
                tracker.activate_from_tool();
            }
            actor
                .tool_bridge_handle()
                .update_resource(fuigo_tools::types::resources::PlanFilePath(plan_path))
                .await;

            let exit_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let exit_fired_task = exit_fired.clone();
            let responder = tokio::task::spawn_local(async move {
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        fuigo_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            if args.request.method.as_ref() == "fuigo/exit_plan_mode" {
                                exit_fired_task.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            let raw: Arc<serde_json::value::RawValue> =
                                serde_json::value::to_raw_value(
                                    &serde_json::json!({ "outcome": "approved" }),
                                )
                                .unwrap()
                                .into();
                            let _ = args.response_tx.send(Ok(acp::ExtResponse::new(raw)));
                        }
                        fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });

            super::tool_calls::bridge_fault::arm("call_fail");
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                actor.execute_tool_calls(vec![
                    shell_call("call_fail", "sleep 0.3; echo fail-output"),
                    shell_call("call_b", &slow_command(&d, "b")),
                    exit_plan_mode_call("call_exit"),
                ]),
            )
            .await;
            let results = results_by_call_id(&actor).await;
            eprintln!(
                "SAFE1C-FACTS tail hung={} error_surfaced={} exit_fired={} results={results:?}",
                outcome.is_err(),
                matches!(&outcome, Ok(Err(_))),
                exit_fired.load(std::sync::atomic::Ordering::SeqCst)
            );
            responder.abort();

            assert!(
                matches!(&outcome, Ok(Err(_))),
                "the ACP error must still surface"
            );
            for id in ["call_fail", "call_b", "call_exit"] {
                assert_eq!(
                    results.get(id).map(Vec::len),
                    Some(1),
                    "{id} must have exactly one tool result: {results:?}"
                );
            }
            assert!(
                !exit_fired.load(std::sync::atomic::Ordering::SeqCst),
                "the exit tail must not ask for approval after the body failed"
            );
            assert!(
                results["call_exit"][0].contains("cancelled"),
                "the tail is answered as cancelled: {:?}",
                results["call_exit"]
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_subagents_cancel_kills_only_its_own_foreground_commands() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path().display().to_string();
            // One terminal backend, as in a real run where a subagent shares its parent's.
            let backend = Arc::new(LocalTerminalBackend::new());
            let (parent_gateway_tx, _) = tokio::sync::mpsc::unbounded_channel();
            let (child_gateway_tx, _) = tokio::sync::mpsc::unbounded_channel();
            let parent = shell_actor(&backend, "parent-session", false, shell_toolset(), parent_gateway_tx).await;
            let child = shell_actor(&backend, "child-session", true, shell_toolset(), child_gateway_tx).await;

            // The parent's command runs until the test releases it after the check: a fixed short sleep ends on its own
            // when the machine is slow, and that reads as a kill.
            let parent_run = parent.execute_tool_calls(vec![shell_call(
                "call_parent",
                &format!(
                    "echo $$ > {d}/parent.pid; i=0; while [ ! -f {d}/release ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done; echo ran > {d}/parent.done; echo parent-output"
                ),
            )]);
            let child_run = child.execute_tool_calls(vec![shell_call(
                "call_child",
                &format!("echo $$ > {d}/child.pid; sleep 60; echo ran > {d}/child.done; echo child-output"),
            )]);
            let driver = async {
                assert!(wait_for_file(&dir.path().join("parent.pid"), 20).await, "parent command never started");
                assert!(wait_for_file(&dir.path().join("child.pid"), 20).await, "child command never started");
                let parent_pid = read_pid(&dir.path().join("parent.pid")).expect("parent pid");
                let child_pid = read_pid(&dir.path().join("child.pid")).expect("child pid");
                assert!(pid_running(parent_pid) && pid_running(child_pid), "both commands run before the cancel");

                let _ = child
                    .cancel_running_task(crate::session::CancelOptions {
                        user_initiated: true,
                        ..Default::default()
                    })
                    .await;

                let parent_alive_after_cancel = pid_running(parent_pid);
                std::fs::write(dir.path().join("release"), "").expect("release the parent");
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while pid_running(child_pid) && std::time::Instant::now() < deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                (pid_running(child_pid), parent_alive_after_cancel)
            };

            let (parent_outcome, child_outcome, (child_alive, parent_alive)) = tokio::time::timeout(
                std::time::Duration::from_secs(40),
                async {
                    tokio::join!(
                        parent_run, child_run, driver
                    )
                },
            )
            .await
            .expect("neither session may hang");
            eprintln!(
                "SAFE1C-FACTS subagent_cancel child_alive={child_alive} parent_alive_right_after_cancel={parent_alive}"
            );

            assert!(!child_alive, "the subagent's cancel must kill the subagent's own command");
            assert!(parent_alive, "the subagent's cancel must not kill the parent's command");
            parent_outcome.expect("the parent's run keeps going");
            child_outcome.expect("the child's turn ends cleanly");
            assert!(
                dir.path().join("parent.done").exists(),
                "the parent's command ran to its own end"
            );
            assert!(
                !dir.path().join("child.done").exists(),
                "the child's command was cut short"
            );
            let parent_results = results_by_call_id(&parent).await;
            assert!(
                parent_results["call_parent"][0].contains("parent-output"),
                "the parent's tool result carries its command's output: {parent_results:?}"
            );
        })
        .await;
}

#[tokio::test]
async fn post_tool_batch_fires_once_with_every_call_and_block_stops_the_loop() {
    use fuigo_hooks::event::HookEventName::PostToolBatch;
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("batch");
            let (tx, _) = tokio::sync::mpsc::unbounded_channel();
            let mut actor = shell_actor(
                &Arc::new(LocalTerminalBackend::new()),
                "batch-hook",
                false,
                shell_toolset(),
                tx,
            )
            .await;
            let mut spec = pre_tool_use_spec(
                "batch",
                None,
                &format!("cat >> '{}'; echo batch-halt >&2; exit 2", log.display()),
            );
            spec.event = PostToolBatch;
            install_pre_tool_use_hooks(&mut actor, vec![spec]);
            let result = actor
                .execute_tool_calls(vec![
                    shell_call("a", "echo first"),
                    shell_call("b", "echo second"),
                ])
                .await
                .unwrap();
            let ToolLoop::HookStop {
                reason: Some(reason),
                ..
            } = result
            else {
                panic!("batch hook did not stop the loop");
            };
            assert!(reason.contains("batch-halt"));
            let envelope: serde_json::Value =
                serde_json::from_slice(&std::fs::read(log).unwrap()).unwrap();
            let calls = envelope["tool_calls"].as_array().unwrap();
            assert_eq!(calls.len(), 2);
            for (call, id, command) in [
                (&calls[0], "a", "echo first"),
                (&calls[1], "b", "echo second"),
            ] {
                assert_eq!(call["tool_use_id"], id);
                assert_eq!(call["tool_input"]["command"], command);
                assert_eq!(call["tool_response"], tool_result_text(&actor, id).await);
            }
            let history = actor.chat_state_handle.get_conversation_for_model().await;
            assert!(history.iter().any(|item| {
                matches!(item, ConversationItem::User(_))
                    && item.text_content().contains("batch-halt")
            }));
            let script = r#"echo '{"hookSpecificOutput":{"additionalContext":"batch-noted"}}'"#;
            let mut spec = pre_tool_use_spec("allow", None, script);
            spec.event = PostToolBatch;
            install_pre_tool_use_hooks(&mut actor, vec![spec]);
            let result = actor
                .execute_tool_calls(vec![shell_call("c", "echo ok")])
                .await
                .unwrap();
            assert!(matches!(result, ToolLoop::Continue));
            let history = actor.chat_state_handle.get_conversation_for_model().await;
            assert_eq!(
                history
                    .iter()
                    .map(|item| item.text_content().matches("batch-noted").count())
                    .sum::<usize>(),
                1
            );
        })
        .await;
}

async fn change_actor(
    subagent: bool,
    cwd: &Path,
    specs: Vec<fuigo_hooks::config::HookSpec>,
) -> Arc<SessionActor> {
    let backend = Arc::new(LocalTerminalBackend::with_persistent_shell());
    let (tx, _) = tokio::sync::mpsc::unbounded_channel();
    let mut actor = shell_actor(
        &backend,
        &uuid::Uuid::new_v4().to_string(),
        subagent,
        shell_toolset(),
        tx,
    )
    .await;
    Arc::get_mut(&mut actor.rebuild_spec)
        .unwrap()
        .terminal_backend = backend;
    install_pre_tool_use_hooks(&mut actor, specs);
    actor.session_info.cwd = cwd.to_string_lossy().into_owned();
    actor.hook_resolved_workspace_root = actor.session_info.cwd.clone();
    let actor = Arc::new(actor);
    actor.init_hook_watch(&mut fs_watch::FsWatchCapabilities::none());
    actor
}

#[tokio::test]
async fn cwd_changed_fires_after_cd_in_main_session_only() {
    tokio::task::LocalSet::new()
        .run_until(async {
            use fuigo_hooks::event::HookEventName::CwdChanged;
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("moved");
            let cwd = dunce::canonicalize(dir.path()).unwrap();
            let mut spec = pre_tool_use_spec("moved", None, "cat >> moved");
            spec.event = CwdChanged;
            for subagent in [true, false] {
                let actor = change_actor(
                    subagent,
                    &crate::test_support::abs_tmp(),
                    vec![spec.clone()],
                )
                .await;
                let command = format!("cd '{}'", cwd.display());
                actor
                    .execute_tool_calls(vec![shell_call("move", &command)])
                    .await
                    .unwrap();
                actor
                    .execute_tool_calls(vec![shell_call("stay", "true")])
                    .await
                    .unwrap();
                if subagent {
                    assert!(!log.exists());
                } else {
                    assert!(wait_for_file(&log, 5).await);
                    let payload: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(&log).unwrap()).unwrap();
                    assert_eq!(payload["old_cwd"], actor.session_info.cwd);
                    assert_eq!(payload["new_cwd"], cwd.to_string_lossy().as_ref());
                }
            }
        })
        .await;
}

#[tokio::test]
async fn file_changed_fires_for_a_gitignored_dot_env() {
    tokio::task::LocalSet::new()
        .run_until(async {
            use fuigo_hooks::event::HookEventName::FileChanged;
            let dir = tempfile::tempdir().unwrap();
            let root = dunce::canonicalize(dir.path()).unwrap();
            std::fs::write(root.join(".gitignore"), ".env\n").unwrap();
            let mut spec =
                pre_tool_use_spec("file", Some(".env|.envrc"), "cat >> events; echo >> events");
            spec.event = FileChanged;
            let _actor = change_actor(false, &root, vec![spec]).await;
            let path = root.join(".env");
            for (i, kind) in ["add", "change", "unlink"].into_iter().enumerate() {
                if kind == "unlink" {
                    std::fs::remove_file(&path).unwrap();
                } else {
                    std::fs::write(&path, kind).unwrap();
                }
                let event = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    loop {
                        let log = std::fs::read_to_string(root.join("events")).unwrap_or_default();
                        if let Some(event) = log
                            .lines()
                            .nth(i)
                            .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                        {
                            break event;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                })
                .await
                .unwrap();
                assert_eq!(event["event"], kind);
                assert_eq!(event["file_path"], path.to_string_lossy().as_ref());
            }
        })
        .await;
}

#[tokio::test]
async fn stale_watch_paths_and_exports_from_an_earlier_cd_are_dropped() {
    use fuigo_hooks::event::{HookEventName::CwdChanged, HookEventName::FileChanged, HookPayload};
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let root = dunce::canonicalize(dir.path()).unwrap();
            let mut watch = pre_tool_use_spec("file", None, "cat > changed");
            watch.event = FileChanged;
            let actor = change_actor(false, &root, vec![watch]).await;
            let old = actor.hook_watch.borrow_mut().begin(true);
            let new = actor.hook_watch.borrow_mut().begin(true);
            let envelope = actor.make_hook_envelope(
                CwdChanged,
                None,
                HookPayload::CwdChanged {
                    old_cwd: "/a".into(),
                    new_cwd: "/b".into(),
                },
            );
            for (generation, name) in [(new, "new"), (old, "old")] {
                let mut registry = fuigo_hooks::discovery::HookRegistry::default();
                let paths = serde_json::json!({"watchPaths": [root.join(name), "relative"]});
                let mut spec = pre_tool_use_spec(
                    "move",
                    None,
                    &format!(
                        "echo 'export FUIGO_H3_FRESH={name}' > \"$FUIGO_ENV_FILE\"; echo '{paths}'"
                    ),
                );
                spec.event = CwdChanged;
                registry.append_specs(vec![spec]);
                actor
                    .run_change_hooks(&registry, &envelope, generation)
                    .await;
            }
            std::fs::write(root.join("new"), "x").unwrap();
            assert!(wait_for_file(&root.join("changed"), 5).await);
            actor
                .execute_tool_calls(vec![shell_call(
                    "probe",
                    r#"printf 'hook-generation=%s' "$FUIGO_H3_FRESH""#,
                )])
                .await
                .unwrap();
            assert!(
                tool_result_text(&actor, "probe")
                    .await
                    .contains("hook-generation=new")
            );
        })
        .await;
}

#[tokio::test]
async fn hook_exports_from_session_start_reach_the_terminal_and_note_denied_names_once() {
    use fuigo_hooks::event::{HookEventName::SessionStart, HookPayload};
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let mut start = pre_tool_use_spec(
                "start",
                None,
                r#"echo 'export FUIGO_H3_OK=from-hook HTTPS_PROXY=ignored' > "$CLAUDE_ENV_FILE""#,
            );
            start.event = SessionStart;
            let actor = change_actor(false, dir.path(), vec![start]).await;
            let registry = actor.hook_registry.borrow().clone().unwrap();
            let envelope = actor.make_hook_envelope(
                SessionStart,
                None,
                HookPayload::SessionStart {
                    source: "new".into(),
                    model_id: None,
                    agent_type: None,
                },
            );
            for _ in 0..2 {
                let generation = actor.hook_watch.borrow_mut().begin(false);
                actor
                    .run_change_hooks(&registry, &envelope, generation)
                    .await;
            }
            assert_eq!(
                actor
                    .hook_load_errors
                    .borrow()
                    .iter()
                    .filter(|e| e.contains("protected variable names"))
                    .count(),
                1
            );
            actor
                .execute_tool_calls(vec![shell_call("probe", r#"printf '%s' "$FUIGO_H3_OK""#)])
                .await
                .unwrap();
            assert!(
                tool_result_text(&actor, "probe")
                    .await
                    .contains("from-hook")
            );
        })
        .await;
}

// ---------------------------------------------------------------------------------------------------------
// R-429: a user item is never stored while a call of the running batch has no result.
// ---------------------------------------------------------------------------------------------------------

use crate::session::quiesce::{self, ParkMode};

/// Like `slow_command`, but long enough that the test's commands reach the run loop while the batch still runs, and with
/// the first call finishing before the second so results arrive in call order.
fn timed_command(dir: &str, name: &str, secs: u32) -> String {
    format!("echo $$ > {dir}/{name}.pid; sleep {secs}; echo {name}-output")
}

/// A session with a run loop whose turn is running (`running`), after an assistant message that made `ids` calls.
async fn midbatch_actor(
    backend: &Arc<LocalTerminalBackend>,
    ids: &[&str],
    running: bool,
) -> (
    Arc<SessionActor>,
    tokio::sync::mpsc::UnboundedSender<SessionCommand>,
    Box<dyn std::any::Any>,
) {
    let (gateway_tx, _) = tokio::sync::mpsc::unbounded_channel();
    let id = format!("midbatch-{}", uuid::Uuid::new_v4());
    let actor = Arc::new(shell_actor(backend, &id, false, shell_toolset(), gateway_tx).await);
    if !ids.is_empty() {
        actor.chat_state_handle.push_assistant_response(
            fuigo_sampling_types::ConversationItem::assistant_tool_calls(
                ids.iter()
                    .map(|id| fuigo_sampling_types::ToolCall {
                        id: (*id).into(),
                        name: "run_terminal_cmd".into(),
                        arguments: "{}".into(),
                    })
                    .collect(),
            ),
        );
    }
    if running {
        *actor
            .current_prompt_id
            .lock()
            .expect("current_prompt_id mutex poisoned") = Some("turn-1".to_string());
    }
    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<SessionEvent>();
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<SessionCommand>();
    let (chat_tx, chat_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::task::spawn_local(super::run_session(
        actor.clone(),
        cmd_rx,
        chat_rx,
        event_rx,
        None,
        Arc::new(parking_lot::Mutex::new(
            fuigo_workspace::file_system::CodebaseIndexManager::new(),
        )),
        std::path::PathBuf::from("/tmp"),
        crate::session::fs_watch::FsWatchCapabilities::none(),
    ));
    (actor, cmd_tx, Box::new((event_tx, chat_tx)))
}

/// Returns once the run loop has handled every command sent before it.
async fn loop_barrier(cmd_tx: &tokio::sync::mpsc::UnboundedSender<SessionCommand>) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    cmd_tx
        .send(SessionCommand::KillBackgroundTask {
            task_id: "no-such-task".into(),
            source: fuigo_tools::types::KillSource::Teardown,
            park: None,
            respond_to: tx,
        })
        .expect("loop receiving");
    let _ = rx.await;
}

/// The history in order: `other`, `result:<id>:<content>`, `user:<text>`.
async fn history_labels(actor: &SessionActor) -> Vec<String> {
    use fuigo_sampling_types::{ContentPart, ConversationItem};
    actor
        .chat_state_handle
        .get_conversation()
        .await
        .iter()
        .map(|item| match item {
            ConversationItem::ToolResult(tr) => {
                format!("result:{}:{}", tr.tool_call_id, tr.content)
            }
            ConversationItem::User(u) => format!(
                "user:{}",
                u.content
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::Text { text } => Some(&text[..]),
                        _ => None,
                    })
                    .collect::<String>()
            ),
            _ => "other".to_string(),
        })
        .collect()
}

fn assert_one_real_result_each_then_one_reminder(labels: &[String], ids: &[&str], reminder: &str) {
    assert!(
        !labels.iter().any(|l| l.contains("cancelled by the user")),
        "nothing may say cancelled by the user: {labels:?}"
    );
    // the assistant message, each call's result directly after it, then the reminder
    assert_eq!(labels.len(), 1 + ids.len() + 1, "{labels:?}");
    for (i, id) in ids.iter().enumerate() {
        let name = id.trim_start_matches("call_");
        assert!(
            labels[1 + i].starts_with(&format!("result:{id}:"))
                && labels[1 + i].contains(&format!("{name}-output")),
            "{id} must keep its one real result in place: {labels:?}"
        );
    }
    let last = &labels[labels.len() - 1];
    assert!(
        last.starts_with("user:") && last.contains(reminder),
        "{labels:?}"
    );
}

/// A scheduled prompt is folded while a park waits for the running turn, then the wait ends (the park is withdrawn
/// on timeout, or the client unparks). The release's reminder reaches the run loop while the batch still runs.
async fn release_during_batch(unpark: bool) {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path().display().to_string();
            let backend = Arc::new(LocalTerminalBackend::new());
            let (actor, cmd_tx, _keep) =
                midbatch_actor(&backend, &["call_a", "call_b"], true).await;
            let id = actor.session_info.id.0.to_string();
            let batch = {
                let actor = actor.clone();
                let calls = vec![
                    shell_call("call_a", &timed_command(&d, "a", 2)),
                    shell_call("call_b", &timed_command(&d, "b", 3)),
                ];
                tokio::task::spawn_local(async move { actor.execute_tool_calls(calls).await })
            };
            assert!(
                wait_for_file(&dir.path().join("a.pid"), 20).await,
                "the batch never started"
            );
            let op = quiesce::begin_park(&id, ParkMode::Hold).expect("not parked yet");
            assert!(quiesce::fold_fire_if_holding(&id, "nightly job".into()));
            let entry = if unpark {
                quiesce::unpark(&id)
            } else {
                quiesce::withdraw(&id, op)
            }
            .expect("the park entry");
            let reminder =
                crate::extensions::session_park::fires_reminder(&entry.fires.into_texts())
                    .expect("a folded fire makes a reminder");
            cmd_tx
                .send(SessionCommand::QuiesceRelease {
                    op,
                    owed: entry.owed,
                    reopen_spawns: false,
                    kick: false,
                    reminder: Some(reminder),
                })
                .expect("loop receiving");
            loop_barrier(&cmd_tx).await;
            let mid = history_labels(&actor).await;
            assert_eq!(
                mid,
                vec!["other".to_string()],
                "the reminder was stored mid-batch: {mid:?}"
            );
            batch.await.unwrap().expect("the batch must finish");
            let labels = history_labels(&actor).await;
            assert_one_real_result_each_then_one_reminder(
                &labels,
                &["call_a", "call_b"],
                "nightly job",
            );
            assert!(actor.pending_skill_reminders.lock().is_empty());
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_park_withdrawn_during_a_batch_stores_its_reminder_after_the_results() {
    release_during_batch(false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn an_unpark_during_a_batch_stores_its_reminder_after_the_results() {
    release_during_batch(true).await;
}

#[tokio::test(flavor = "current_thread")]
async fn with_no_turn_running_the_release_reminder_is_stored_at_once() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let backend = Arc::new(LocalTerminalBackend::new());
            let (actor, cmd_tx, _keep) = midbatch_actor(&backend, &[], false).await;
            cmd_tx
                .send(SessionCommand::QuiesceRelease {
                    op: 0,
                    owed: quiesce::OwedWork::default(),
                    reopen_spawns: false,
                    kick: false,
                    reminder: Some("idle reminder".into()),
                })
                .expect("loop receiving");
            loop_barrier(&cmd_tx).await;
            let labels = history_labels(&actor).await;
            assert_eq!(labels.len(), 1, "{labels:?}");
            assert!(labels[0].starts_with("user:") && labels[0].contains("idle reminder"));
            assert!(actor.pending_skill_reminders.lock().is_empty());
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_turn_cancelled_with_a_reminder_queued_stores_it_once() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path().display().to_string();
            let backend = Arc::new(LocalTerminalBackend::new());
            let (actor, cmd_tx, _keep) = midbatch_actor(&backend, &["call_a"], true).await;
            let batch = {
                let actor = actor.clone();
                let calls = vec![shell_call("call_a", &timed_command(&d, "a", 2))];
                tokio::task::spawn_local(async move {
                    let _ = actor.execute_tool_calls(calls).await;
                })
            };
            {
                let mut state = actor.state.lock().await;
                state.running_task = Some(AgentTask::new("turn-1", batch.abort_handle()));
                state.pending_inputs.push_back(user_item("turn-1", "test"));
            }
            assert!(
                wait_for_file(&dir.path().join("a.pid"), 20).await,
                "the batch never started"
            );
            cmd_tx
                .send(SessionCommand::QuiesceRelease {
                    op: 0,
                    owed: quiesce::OwedWork::default(),
                    reopen_spawns: false,
                    kick: false,
                    reminder: Some("queued reminder".into()),
                })
                .expect("loop receiving");
            loop_barrier(&cmd_tx).await;
            assert_eq!(actor.pending_skill_reminders.lock().len(), 1);
            let _ = actor
                .cancel_running_task(crate::session::CancelOptions {
                    cancel_subagents: true,
                    trigger: Some(crate::session::CancelTrigger::CtrlC),
                    user_initiated: true,
                    ..Default::default()
                })
                .await;
            let labels = history_labels(&actor).await;
            let stored = labels
                .iter()
                .filter(|l| l.contains("queued reminder"))
                .count();
            assert_eq!(
                stored, 1,
                "the reminder must be stored exactly once: {labels:?}"
            );
            assert!(
                labels.last().is_some_and(|l| l.contains("queued reminder")),
                "the reminder comes after the repair of the aborted call: {labels:?}"
            );
            assert!(actor.pending_skill_reminders.lock().is_empty());
        })
        .await;
}

/// Preparing the second call fails after the first was prepared: every call that did not run has one result naming the
/// error, so a later user item repairs nothing.
#[tokio::test(flavor = "current_thread")]
async fn a_prepare_error_answers_every_call_that_did_not_run() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path().display().to_string();
            let backend = Arc::new(LocalTerminalBackend::new());
            let (actor, _cmd_tx, _keep) =
                midbatch_actor(&backend, &["call_a", "call_b", "call_c"], true).await;
            super::tool_calls::bridge_fault::arm_prepare("call_b");
            let outcome = actor
                .execute_tool_calls(vec![
                    shell_call("call_a", &timed_command(&d, "a", 2)),
                    shell_call("call_b", &timed_command(&d, "b", 3)),
                    shell_call("call_c", &timed_command(&d, "c", 3)),
                ])
                .await;
            assert!(outcome.is_err(), "the prepare error must still surface");
            actor.chat_state_handle.push_user_message(
                fuigo_sampling_types::ConversationItem::system_reminder(
                    "a later user item".to_string(),
                ),
            );
            let labels = history_labels(&actor).await;
            assert!(
                !labels.iter().any(|l| l.contains("cancelled by the user")),
                "{labels:?}"
            );
            assert_eq!(labels.len(), 5, "{labels:?}");
            for (i, id) in ["call_a", "call_b", "call_c"].iter().enumerate() {
                assert!(
                    labels[1 + i].starts_with(&format!("result:{id}:"))
                        && labels[1 + i].contains("injected ACP error while preparing a call"),
                    "{id} must have one result naming the error: {labels:?}"
                );
            }
            assert!(labels[4].starts_with("user:"));
        })
        .await;
}

/// A prepare error inside a skill's nested task has no assistant tool_use to pair with: every call that did not run
/// answers the skill (the last result is the one it gets), and nothing is written to the parent conversation.
/// The text is the readable error (`acp_error_text`), not the pretty-printed `data`.
#[tokio::test(flavor = "current_thread")]
async fn a_prepare_error_in_a_skill_task_writes_no_orphan_result() {
    use fuigo_tools::implementations::skills::types::SkillInfo;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, gateway) = build_actor().await;
            spawn_gateway_loop(gateway);
            let _backend = install_fork_skill(&actor).await;
            let skill = SkillInfo {
                context: Some("fork".into()),
                name: "check".into(),
                ..Default::default()
            };
            let mut task = skill.fork_task("Inspect".into());
            task.task_id = Some("skill_task".into());
            super::tool_calls::bridge_fault::arm_prepare("skill_task");
            let error = actor
                .run_skill_task(task, &mut Vec::new(), &mut None)
                .await
                .expect_err("the prepare error must reach the skill");
            assert!(error.contains("did not run"), "{error}");
            let labels = history_labels(&actor).await;
            assert!(
                !labels.iter().any(|l| l.starts_with("result:")),
                "no orphan result in the parent conversation: {labels:?}"
            );
        })
        .await;
}

/// Every call that did not run is shown to the client as Failed (Pending first when it was never registered), and its
/// result reads as text (`acp_error_text`), not as the pretty-printed `data`. `call_a` is approved and unrun,
/// `call_b` fails to prepare, `call_c` is never prepared.
#[tokio::test(flavor = "current_thread")]
async fn a_prepare_error_marks_every_call_that_did_not_run_failed() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let backend = Arc::new(LocalTerminalBackend::new());
            let (gateway_tx, _gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let (actor, mut event_rx) = shell_actor_ex(
                &backend,
                "prepare-failed",
                false,
                shell_toolset(),
                gateway_tx,
            )
            .await;
            super::tool_calls::bridge_fault::arm_prepare("call_b");
            let outcome = actor
                .execute_tool_calls(vec![
                    shell_call("call_a", "true"),
                    shell_call("call_b", "true"),
                    shell_call("call_c", "true"),
                ])
                .await;
            assert!(outcome.is_err());
            let mut statuses: Vec<(String, acp::ToolCallStatus)> = Vec::new();
            while let Ok(event) = event_rx.try_recv() {
                let SessionEvent::Notification(SessionNotification::Acp(n)) = event else {
                    continue;
                };
                match n.update {
                    acp::SessionUpdate::ToolCall(tc) => {
                        statuses.push((tc.tool_call_id.0.as_ref().to_string(), tc.status));
                    }
                    acp::SessionUpdate::ToolCallUpdate(u) => {
                        if let Some(s) = u.fields.status {
                            statuses.push((u.tool_call_id.0.as_ref().to_string(), s));
                        }
                    }
                    _ => {}
                }
            }
            for id in ["call_a", "call_b", "call_c"] {
                let for_id: Vec<_> = statuses
                    .iter()
                    .filter(|(c, _)| c == id)
                    .map(|(_, s)| *s)
                    .collect();
                assert_eq!(
                    for_id
                        .iter()
                        .filter(|s| **s == acp::ToolCallStatus::Pending)
                        .count(),
                    1,
                    "{id} is registered once: {statuses:?}"
                );
                assert_eq!(
                    for_id.first(),
                    Some(&acp::ToolCallStatus::Pending),
                    "{id}: {statuses:?}"
                );
                assert_eq!(
                    for_id.last(),
                    Some(&acp::ToolCallStatus::Failed),
                    "{id} must end Failed: {statuses:?}"
                );
            }
            for label in history_labels(&actor).await {
                assert!(
                    label.contains("injected ACP error while preparing a call")
                        && !label.contains("\"injected"),
                    "the error must read as text, not as pretty-printed data: {label}"
                );
            }
        })
        .await;
}
