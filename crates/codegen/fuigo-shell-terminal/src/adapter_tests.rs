//! Wired into adapter.rs via `#[path = "adapter_tests.rs"] mod tests;` so the implementation there reads top-to-bottom.

use super::*;
use fuigo_tools::notification::types::ToolNotificationHandle;

fn make_tracked_task(command: &str) -> TrackedTask {
    TrackedTask {
        command: command.to_string(),
        cwd: "/tmp".to_string(),
        output_file: PathBuf::from("/tmp/out.log"),
        ..Default::default()
    }
}

fn out(output: &str, exit_code: Option<i32>, signal: Option<String>) -> SnapshotOutput {
    SnapshotOutput {
        output: output.into(),
        truncated: false,
        exit_code,
        signal,
    }
}

#[test]
fn wrap_command_quotes_shell_metacharacters() {
    let cmd = wrap_command("echo 'hello world' && ls").unwrap();
    #[cfg(unix)]
    {
        let shell = crate::default_shell_path();
        assert!(
            cmd.starts_with(&format!("{shell} -lc")),
            "expected wrapped cmd to begin with `{shell} -lc`, got: {cmd}"
        );
    }
    #[cfg(not(unix))]
    assert_eq!(cmd, "echo 'hello world' && ls");
    assert!(cmd.contains("echo"));
}

#[test]
fn parse_exit_maps_code_signal_and_none() {
    let code = Some(acp::TerminalExitStatus::new().exit_code(Some(42)));
    assert_eq!(parse_exit(&code), (Some(42), None));
    let signal = Some(acp::TerminalExitStatus::new().signal(Some("SIGKILL".into())));
    assert_eq!(parse_exit(&signal), (None, Some("SIGKILL".into())));
    assert_eq!(parse_exit(&None), (None, None));
}

#[test]
fn to_snapshot_derives_completed_and_end_time() {
    let running = make_tracked_task("ls -la").to_snapshot("t-1", out("partial", None, None));
    assert!(!running.completed);
    assert!(running.end_time.is_none());

    // An exit code or a signal marks the snapshot complete and stamps end_time.
    let exited = make_tracked_task("fast").to_snapshot("t-2", out("", Some(1), None));
    assert!(exited.completed);
    assert!(exited.end_time.is_some());
    assert_eq!(exited.exit_code, Some(1));

    let signaled =
        make_tracked_task("killed").to_snapshot("t-3", out("", None, Some("SIGTERM".into())));
    assert!(signaled.completed);
    assert!(signaled.end_time.is_some());
}

/// Scripted client side of the terminal protocol: each `terminal/output` serves the next snapshot; `wait_for_exit` resolves after the last one.
fn scripted_gateway(outputs: Vec<(String, bool)>) -> GatewaySender {
    use fuigo_acp_lib::AcpClientMessage;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut next = 0usize;
        let mut wait_reply: Option<
            tokio::sync::oneshot::Sender<
                fuigo_acp_lib::AcpResult<acp::WaitForTerminalExitResponse>,
            >,
        > = None;
        let mut exited = false;
        while let Some(msg) = rx.recv().await {
            match msg {
                AcpClientMessage::CreateTerminal(args) => {
                    let _ = args
                        .response_tx
                        .send(Ok(acp::CreateTerminalResponse::new("term-1")));
                }
                AcpClientMessage::WaitForTerminalExit(args) => {
                    wait_reply = Some(args.response_tx);
                }
                AcpClientMessage::TerminalOutput(args) => {
                    let idx = next.min(outputs.len() - 1);
                    let (text, truncated) = outputs[idx].clone();
                    let mut response = acp::TerminalOutputResponse::new(text, truncated);
                    if exited {
                        response = response
                            .exit_status(Some(acp::TerminalExitStatus::new().exit_code(Some(0))));
                    }
                    next += 1;
                    let _ = args.response_tx.send(Ok(response));
                    if next >= outputs.len()
                        && let Some(reply) = wait_reply.take()
                    {
                        exited = true;
                        let _ = reply.send(Ok(acp::WaitForTerminalExitResponse::new(
                            acp::TerminalExitStatus::new().exit_code(Some(0)),
                        )));
                    }
                }
                AcpClientMessage::ReleaseTerminal(args) => {
                    let _ = args
                        .response_tx
                        .send(Ok(acp::ReleaseTerminalResponse::new()));
                    break;
                }
                AcpClientMessage::KillTerminalCommand(args) => {
                    let _ = args.response_tx.send(Ok(acp::KillTerminalResponse::new()));
                }
                _ => {}
            }
        }
    });
    GatewaySender::new(tx)
}

fn background_request(output_file: PathBuf) -> TerminalRunRequest {
    TerminalRunRequest {
        request_cwd: None,
        approved_without_grant: false,
        command: "watch-something".into(),
        working_directory: PathBuf::from("/tmp"),
        env: HashMap::new(),
        timeout: Duration::from_secs(60),
        output_byte_limit: 1024 * 1024,
        output_file,
        output_log: Default::default(),
        notification_handle: ToolNotificationHandle::noop(),
        tool_call_id: "call-1".into(),
        display_command: Some("[monitor] watch".into()),
        auto_background_on_timeout: false,
        foreground_block_budget: None,
        kind: TaskKind::Monitor,
        owner_session_id: Some("owner-1".into()),
        description: None,
    }
}

#[tokio::test(start_paused = true)]
async fn run_background_records_snapshots_and_threads_task_kind() {
    use fuigo_tools::notification::types::ToolNotification;

    let dir = tempfile::tempdir().unwrap();
    let output_file = dir.path().join("terminal").join("monitor-call-1.log");

    let gateway = scripted_gateway(vec![
        ("line1\n".into(), false),
        ("line1\nline2\n".into(), false),
        ("line1\nline2\nline3\n".into(), false),
    ]);
    let adapter = AcpTerminalAdapter::new(gateway, acp::SessionId::new("sess-1"));

    let (handle, mut notifications) = ToolNotificationHandle::channel();
    let mut request = background_request(output_file.clone());
    request.notification_handle = handle;

    let bg = adapter.run_background(request).await.unwrap();
    assert_eq!(bg.task_id, "term-1");
    assert!(output_file.exists());

    let snapshot = adapter.get_task(&bg.task_id).await.unwrap();
    assert_eq!(snapshot.kind, TaskKind::Monitor);
    assert_eq!(snapshot.owner_session_id.as_deref(), Some("owner-1"));

    let completed = loop {
        match notifications.recv().await.expect("completion notification") {
            ToolNotification::TaskCompleted(snapshot) => break snapshot,
            _ => continue,
        }
    };
    assert_eq!(completed.kind, TaskKind::Monitor);
    assert_eq!(completed.owner_session_id.as_deref(), Some("owner-1"));
    assert_eq!(completed.exit_code, Some(0));

    assert_eq!(
        std::fs::read_to_string(&output_file).unwrap(),
        "line1\nline2\nline3\n"
    );
}

/// A gateway whose `terminal/output` never replies, so live polls fail and `get_task` exercises its offline fallback.
fn output_unavailable_gateway() -> GatewaySender {
    use fuigo_acp_lib::AcpClientMessage;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if let AcpClientMessage::ReleaseTerminal(args) = msg {
                let _ = args
                    .response_tx
                    .send(Ok(acp::ReleaseTerminalResponse::new()));
            }
        }
    });
    GatewaySender::new(tx)
}

fn insert_task(adapter: &AcpTerminalAdapter, task_id: &str, task: TrackedTask) {
    adapter
        .tasks
        .lock()
        .unwrap()
        .insert(task_id.to_string(), task);
}

#[tokio::test]
async fn get_task_completed_keeps_completion_buffer_over_log() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("done.log");
    tokio::fs::write(&log, "stale mirrored bytes")
        .await
        .unwrap();

    let adapter = AcpTerminalAdapter::new(output_unavailable_gateway(), acp::SessionId::new("s"));
    let mut task = TrackedTask {
        output_file: log,
        ..Default::default()
    };
    task.mark_completed(out("authoritative output", Some(0), None));
    insert_task(&adapter, "t-done", task);

    let snap = adapter.get_task("t-done").await.unwrap();
    assert_eq!(snap.output, "authoritative output");
    assert!(snap.completed);
}

/// A scripted client for the kill/wait paths: `terminal/output` and `terminal/kill` each answer from a fixed script.
/// Every request's method is recorded so tests can assert which round trips happened.
fn kill_wait_gateway(
    output_reply: Option<Option<u32>>,
    kill_ok: bool,
    sent: std::sync::Arc<Mutex<Vec<&'static str>>>,
) -> GatewaySender {
    use fuigo_acp_lib::AcpClientMessage;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                AcpClientMessage::TerminalOutput(args) => {
                    sent.lock().unwrap().push("output");
                    let reply = match output_reply {
                        None => Err(fuigo_acp_lib::acp_internal_error("unknown terminal")),
                        Some(exit_code) => {
                            let mut response =
                                acp::TerminalOutputResponse::new(String::new(), false);
                            if let Some(code) = exit_code {
                                response = response.exit_status(Some(
                                    acp::TerminalExitStatus::new().exit_code(Some(code)),
                                ));
                            }
                            Ok(response)
                        }
                    };
                    let _ = args.response_tx.send(reply);
                }
                AcpClientMessage::KillTerminalCommand(args) => {
                    sent.lock().unwrap().push("kill");
                    let reply = if kill_ok {
                        Ok(acp::KillTerminalResponse::new())
                    } else {
                        Err(fuigo_acp_lib::acp_internal_error("unknown terminal"))
                    };
                    let _ = args.response_tx.send(reply);
                }
                AcpClientMessage::WaitForTerminalExit(_) => {
                    sent.lock().unwrap().push("wait");
                }
                _ => {}
            }
        }
    });
    GatewaySender::new(tx)
}

/// A kill for a task id this adapter never started must answer `NotFound`, even against a client whose kill succeeds for any id.
#[tokio::test]
async fn kill_task_unknown_id_answers_not_found_despite_lenient_client_kill() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(None, true, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );

    let outcome = adapter.kill_task("never-existed").await;

    assert!(matches!(outcome, KillOutcome::NotFound));
    assert_eq!(*sent.lock().unwrap(), vec!["output"]);
}

/// A probe that dies at the transport level (the client dropped the response channel) proves nothing about the terminal's existence.
/// The kill proceeds; `NotFound` is reserved for a client that answered and disowned the id.
#[tokio::test]
async fn kill_task_unknown_id_probe_transport_failure_still_kills() {
    use fuigo_acp_lib::AcpClientMessage;

    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&sent);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                AcpClientMessage::TerminalOutput(args) => {
                    recorded.lock().unwrap().push("output");
                    drop(args.response_tx);
                }
                AcpClientMessage::KillTerminalCommand(args) => {
                    recorded.lock().unwrap().push("kill");
                    let _ = args.response_tx.send(Ok(acp::KillTerminalResponse::new()));
                }
                _ => {}
            }
        }
    });
    let adapter = AcpTerminalAdapter::new(GatewaySender::new(tx), acp::SessionId::new("s"));

    let outcome = adapter.kill_task("probe-disconnected").await;

    assert!(matches!(outcome, KillOutcome::Killed));
    assert_eq!(*sent.lock().unwrap(), vec!["output", "kill"]);
}

#[tokio::test]
async fn kill_task_tracked_running_kills_and_marks_explicitly_killed() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(Some(None), true, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );
    insert_task(&adapter, "t-run", make_tracked_task("sleep 999"));

    let outcome = adapter.kill_task("t-run").await;

    assert!(matches!(outcome, KillOutcome::Killed));
    assert_eq!(*sent.lock().unwrap(), vec!["kill"]);
    let snap = adapter.get_task("t-run").await.expect("tracked task");
    assert!(snap.explicitly_killed);
    assert!(
        snap.kill_result_delivered,
        "bare kill_task is a model-tool kill"
    );
}

#[tokio::test]
async fn kill_task_with_source_client_ui_does_not_mark_delivered() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(Some(None), true, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );
    insert_task(&adapter, "t-ui", make_tracked_task("sleep 999"));

    let outcome = adapter
        .kill_task_with_source("t-ui", KillSource::ClientUi)
        .await;

    assert!(matches!(outcome, KillOutcome::Killed));
    let snap = adapter.get_task("t-ui").await.expect("tracked task");
    assert!(snap.explicitly_killed);
    assert!(
        !snap.kill_result_delivered,
        "UI kill with no waiter must leave kill_result_delivered false"
    );
}

#[tokio::test]
async fn kill_task_with_source_teardown_marks_delivered() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(Some(None), true, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );
    insert_task(&adapter, "t-td", make_tracked_task("sleep 999"));

    let outcome = adapter
        .kill_task_with_source("t-td", KillSource::Teardown)
        .await;

    assert!(matches!(outcome, KillOutcome::Killed));
    let snap = adapter.get_task("t-td").await.expect("tracked task");
    assert!(snap.explicitly_killed);
    assert!(snap.kill_result_delivered);
}

#[tokio::test]
async fn kill_task_with_source_client_ui_live_waiter_marks_delivered() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(Some(None), true, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );
    let mut tracked = make_tracked_task("sleep 999");
    tracked.block_waited = true;
    tracked.live_waiters = 1;
    insert_task(&adapter, "t-wait", tracked);

    let outcome = adapter
        .kill_task_with_source("t-wait", KillSource::ClientUi)
        .await;

    assert!(matches!(outcome, KillOutcome::Killed));
    let snap = adapter.get_task("t-wait").await.expect("tracked task");
    assert!(
        snap.kill_result_delivered,
        "UI kill with a live waiter must mark delivered"
    );
}

#[tokio::test]
async fn kill_task_with_source_client_ui_stale_block_waited_does_not_mark_delivered() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(Some(None), true, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );
    let mut tracked = make_tracked_task("sleep 999");
    tracked.block_waited = true;
    tracked.live_waiters = 0;
    insert_task(&adapter, "t-stale", tracked);

    let outcome = adapter
        .kill_task_with_source("t-stale", KillSource::ClientUi)
        .await;

    assert!(matches!(outcome, KillOutcome::Killed));
    let snap = adapter.get_task("t-stale").await.expect("tracked task");
    assert!(
        !snap.kill_result_delivered,
        "cancelled ACP wait must not count as delivered"
    );
    assert!(!snap.block_waited);
}

#[tokio::test]
async fn wait_for_completion_increments_live_waiters_and_drop_decrements() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(Some(None), true, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );
    insert_task(&adapter, "t-inc", make_tracked_task("sleep 999"));

    {
        let wait = adapter.wait_for_completion("t-inc", Some(Duration::from_secs(30)));
        tokio::pin!(wait);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut wait)
                .await
                .is_err(),
            "wait must stay pending so Drop can be observed"
        );
        assert_eq!(
            adapter.tasks.lock().unwrap()["t-inc"].live_waiters,
            1,
            "wait_for_completion must increment live_waiters"
        );
    }
    assert_eq!(
        adapter.tasks.lock().unwrap()["t-inc"].live_waiters,
        0,
        "dropping the wait must decrement live_waiters"
    );

    let outcome = adapter
        .kill_task_with_source("t-inc", KillSource::ClientUi)
        .await;
    assert!(matches!(outcome, KillOutcome::Killed));
    let snap = adapter.get_task("t-inc").await.expect("tracked task");
    assert!(
        !snap.kill_result_delivered,
        "ClientUi kill after the waiter dropped must not count as delivered"
    );
}

#[tokio::test]
async fn wait_for_completion_live_waiter_makes_client_ui_kill_delivered() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(Some(None), true, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );
    insert_task(&adapter, "t-live", make_tracked_task("sleep 999"));

    let wait = adapter.wait_for_completion("t-live", Some(Duration::from_secs(30)));
    tokio::pin!(wait);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut wait)
            .await
            .is_err(),
        "wait must stay pending"
    );
    assert_eq!(adapter.tasks.lock().unwrap()["t-live"].live_waiters, 1);

    let outcome = adapter
        .kill_task_with_source("t-live", KillSource::ClientUi)
        .await;
    assert!(matches!(outcome, KillOutcome::Killed));
    let snap = adapter.get_task("t-live").await.expect("tracked task");
    assert!(
        snap.kill_result_delivered,
        "ClientUi kill while wait_for_completion is live must mark delivered"
    );
}

/// A waiter dropped while the kill RPC is in flight must not count as delivered.
/// ACP has no oneshot, so we re-sample `live_waiters` after the await (local backend uses `reply.send().is_ok()`).
#[tokio::test]
async fn client_ui_kill_does_not_mark_delivered_if_waiter_drops_during_kill() {
    use fuigo_acp_lib::AcpClientMessage;

    let (release_kill, hold_kill) = tokio::sync::oneshot::channel::<()>();
    let kill_seen = std::sync::Arc::new(tokio::sync::Notify::new());
    let kill_seen_gateway = Arc::clone(&kill_seen);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut hold_kill = Some(hold_kill);
        while let Some(msg) = rx.recv().await {
            if let AcpClientMessage::KillTerminalCommand(args) = msg {
                kill_seen_gateway.notify_one();
                if let Some(hold) = hold_kill.take() {
                    let _ = hold.await;
                }
                let _ = args.response_tx.send(Ok(acp::KillTerminalResponse::new()));
            }
        }
    });
    let adapter = AcpTerminalAdapter::new(GatewaySender::new(tx), acp::SessionId::new("s"));
    insert_task(&adapter, "t-race", make_tracked_task("sleep 999"));

    let mut wait = Box::pin(adapter.wait_for_completion("t-race", Some(Duration::from_secs(30))));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), wait.as_mut())
            .await
            .is_err(),
        "wait must stay pending so it is live when kill starts"
    );
    assert_eq!(adapter.tasks.lock().unwrap()["t-race"].live_waiters, 1);

    let kill = adapter.kill_task_with_source("t-race", KillSource::ClientUi);
    tokio::pin!(kill);
    tokio::select! {
        biased;
        () = kill_seen.notified() => {}
        _ = &mut kill => panic!("kill finished before the waiter was dropped"),
    }
    drop(wait);
    {
        let task = &adapter.tasks.lock().unwrap()["t-race"];
        assert_eq!(task.live_waiters, 0);
        assert!(
            !task.block_waited,
            "cancelled waiter must clear block_waited before the kill RPC returns, or an exit-watcher TaskCompleted in that gap still suppresses wake"
        );
        assert!(
            !task.kill_result_delivered,
            "ClientUi has not finished the RPC yet"
        );
    }
    let _ = release_kill.send(());
    let outcome = kill.await;
    assert!(matches!(outcome, KillOutcome::Killed));
    let snap = adapter.get_task("t-race").await.expect("tracked task");
    assert!(
        !snap.kill_result_delivered,
        "ClientUi kill must not count a waiter that dropped during the RPC"
    );
    assert!(
        !snap.is_auto_wake_suppressed(),
        "UI kill after a cancelled wait must still wake"
    );
}

/// ModelTool must mark delivered *before* the kill RPC returns, so an exit-watcher TaskCompleted in that window still suppresses auto-wake.
#[tokio::test]
async fn model_tool_kill_marks_delivered_before_kill_rpc_returns() {
    use fuigo_acp_lib::AcpClientMessage;

    let (release_kill, hold_kill) = tokio::sync::oneshot::channel::<()>();
    let kill_seen = std::sync::Arc::new(tokio::sync::Notify::new());
    let kill_seen_gateway = Arc::clone(&kill_seen);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut hold_kill = Some(hold_kill);
        while let Some(msg) = rx.recv().await {
            if let AcpClientMessage::KillTerminalCommand(args) = msg {
                kill_seen_gateway.notify_one();
                if let Some(hold) = hold_kill.take() {
                    let _ = hold.await;
                }
                let _ = args.response_tx.send(Ok(acp::KillTerminalResponse::new()));
            }
        }
    });
    let adapter = AcpTerminalAdapter::new(GatewaySender::new(tx), acp::SessionId::new("s"));
    insert_task(&adapter, "t-model", make_tracked_task("sleep 999"));

    let kill = adapter.kill_task_with_source("t-model", KillSource::ModelTool);
    tokio::pin!(kill);
    tokio::select! {
        biased;
        () = kill_seen.notified() => {}
        _ = &mut kill => panic!("kill finished before mid-RPC snapshot"),
    }
    {
        let tasks = adapter.tasks.lock().unwrap();
        let task = &tasks["t-model"];
        assert!(task.explicitly_killed);
        assert!(
            task.kill_result_delivered,
            "ModelTool must suppress auto-wake while the kill RPC is in flight"
        );
        let snap = task.to_snapshot("t-model", out("", None, None));
        assert!(snap.is_auto_wake_suppressed());
    }
    let _ = release_kill.send(());
    assert!(matches!(kill.await, KillOutcome::Killed));
}

#[tokio::test]
async fn kill_task_tracked_completed_answers_already_exited_without_round_trips() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(None, false, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );
    let mut task = make_tracked_task("true");
    task.mark_completed(out("", Some(0), None));
    insert_task(&adapter, "t-done", task);

    let outcome = adapter.kill_task("t-done").await;

    assert!(matches!(outcome, KillOutcome::AlreadyExited));
    assert!(sent.lock().unwrap().is_empty());
    assert!(!adapter.tasks.lock().unwrap()["t-done"].explicitly_killed);
}

/// A resumed session rebuilds the adapter with an empty map while the client still holds live terminals.
/// An untracked id whose probe answers without an exit status is genuinely running, and the kill proceeds.
#[tokio::test]
async fn kill_task_untracked_live_terminal_still_kills() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(Some(None), true, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );

    let outcome = adapter.kill_task("resumed-live").await;

    assert!(matches!(outcome, KillOutcome::Killed));
    assert_eq!(*sent.lock().unwrap(), vec!["output", "kill"]);
}

#[tokio::test]
async fn kill_task_untracked_exited_terminal_answers_already_exited() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(Some(Some(0)), true, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );

    let outcome = adapter.kill_task("resumed-exited").await;

    assert!(matches!(outcome, KillOutcome::AlreadyExited));
    assert_eq!(*sent.lock().unwrap(), vec!["output"]);
}

/// A blocking wait on a task the exit watcher already stamped complete answers immediately from the tracked snapshot.
/// It must not send a gateway wait for the released terminal and burn the full requested budget polling it.
#[tokio::test]
async fn wait_for_completion_answers_a_completed_task_immediately() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(None, false, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );
    let mut task = make_tracked_task("true");
    task.mark_completed(out("finished output", Some(0), None));
    insert_task(&adapter, "t-done", task);

    let snapshot = adapter
        .wait_for_completion("t-done", Some(Duration::from_secs(600)))
        .await
        .expect("completed task answers a snapshot");

    assert!(snapshot.completed);
    assert_eq!(snapshot.output, "finished output");
    assert!(snapshot.block_waited);
    assert_eq!(*sent.lock().unwrap(), vec!["output"]);
    assert!(
        !sent.lock().unwrap().contains(&"wait"),
        "already-completed wait must not send WaitForTerminalExit"
    );
}

#[tokio::test]
async fn wait_for_completion_answers_a_killed_task_immediately() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(None, false, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );
    let mut task = make_tracked_task("sleep 999");
    task.explicitly_killed = true;
    task.mark_completed(out("", None, Some("SIGTERM".into())));
    insert_task(&adapter, "t-killed", task);

    let started = std::time::Instant::now();
    let snapshot = adapter
        .wait_for_completion("t-killed", Some(Duration::from_secs(600)))
        .await
        .expect("killed task answers a snapshot");

    assert!(snapshot.completed);
    assert!(snapshot.explicitly_killed);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(*sent.lock().unwrap(), vec!["output"]);
}

/// An id this adapter is not tracking gets one probe, then the wait returns.
/// It must not send WaitForTerminalExit and burn a 600s budget.
#[tokio::test]
async fn wait_for_completion_untracked_exited_terminal_returns_immediately() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(Some(Some(0)), false, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );

    let started = std::time::Instant::now();
    let snapshot = adapter
        .wait_for_completion("resumed-exited", Some(Duration::from_secs(600)))
        .await
        .expect("exited untracked terminal");

    assert!(snapshot.completed);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(*sent.lock().unwrap(), vec!["output"]);
}

#[tokio::test]
async fn wait_for_completion_unknown_id_returns_immediately() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(None, false, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );

    let started = std::time::Instant::now();
    let snapshot = adapter
        .wait_for_completion("never-existed", Some(Duration::from_secs(600)))
        .await;

    assert!(snapshot.is_none());
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(*sent.lock().unwrap(), vec!["output"]);
}

#[tokio::test]
async fn wait_for_completion_still_running_stays_pending() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(Some(None), false, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );
    insert_task(&adapter, "t-run", make_tracked_task("sleep 999"));

    let wait = adapter.wait_for_completion("t-run", Some(Duration::from_secs(600)));
    tokio::pin!(wait);
    assert!(
        tokio::time::timeout(Duration::from_millis(80), &mut wait)
            .await
            .is_err(),
        "a still-running tracked task must not take the already-terminal path"
    );
}

#[tokio::test]
async fn wait_for_completion_untracked_live_terminal_stays_pending() {
    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        kill_wait_gateway(Some(None), false, Arc::clone(&sent)),
        acp::SessionId::new("s"),
    );

    let wait = adapter.wait_for_completion("resumed-live", Some(Duration::from_secs(2)));
    tokio::pin!(wait);
    assert!(
        tokio::time::timeout(Duration::from_millis(80), &mut wait)
            .await
            .is_err(),
        "an untracked live terminal must send WaitForTerminalExit, not return after one probe"
    );
    assert!(
        sent.lock().unwrap().contains(&"wait"),
        "untracked live wait must send WaitForTerminalExit; sent {:?}",
        sent.lock().unwrap()
    );
}

/// A probe that dies at the transport level (the client dropped the response channel) proves nothing about the terminal's existence.
/// Same as kill: do not treat it as not-found and skip WaitForTerminalExit.
#[tokio::test]
async fn wait_for_completion_untracked_probe_transport_failure_still_waits() {
    use fuigo_acp_lib::AcpClientMessage;

    let sent = std::sync::Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&sent);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                AcpClientMessage::TerminalOutput(args) => {
                    recorded.lock().unwrap().push("output");
                    drop(args.response_tx);
                }
                AcpClientMessage::WaitForTerminalExit(_) => {
                    recorded.lock().unwrap().push("wait");
                }
                _ => {}
            }
        }
    });
    let adapter = AcpTerminalAdapter::new(GatewaySender::new(tx), acp::SessionId::new("s"));

    let wait = adapter.wait_for_completion("probe-disconnected", Some(Duration::from_secs(2)));
    tokio::pin!(wait);
    assert!(
        tokio::time::timeout(Duration::from_millis(80), &mut wait)
            .await
            .is_err(),
        "a transport-failed untracked probe must not abort the wait"
    );
    assert_eq!(*sent.lock().unwrap(), vec!["output", "wait"]);
}

/// The wait can lose a race with the exit watcher: the task completes and its terminal is released between the entry check and the gateway send.
/// A stamped completion is an answer: the fallback must not poll the released terminal until the deadline.
#[tokio::test]
async fn wait_for_completion_race_with_exit_watcher_skips_the_polling_fallback() {
    use fuigo_acp_lib::AcpClientMessage;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let adapter = AcpTerminalAdapter::new(GatewaySender::new(tx), acp::SessionId::new("s"));
    insert_task(&adapter, "t-race", make_tracked_task("sleep 999"));

    let tasks = Arc::clone(&adapter.tasks);
    let output_polls = std::sync::Arc::new(Mutex::new(0usize));
    let polls = Arc::clone(&output_polls);
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                AcpClientMessage::WaitForTerminalExit(args) => {
                    tasks
                        .lock()
                        .unwrap()
                        .get_mut("t-race")
                        .unwrap()
                        .mark_completed(SnapshotOutput {
                            output: "raced to completion".into(),
                            truncated: false,
                            exit_code: Some(0),
                            signal: None,
                        });
                    let _ = args
                        .response_tx
                        .send(Err(fuigo_acp_lib::acp_internal_error("terminal released")));
                }
                AcpClientMessage::TerminalOutput(args) => {
                    *polls.lock().unwrap() += 1;
                    let _ = args
                        .response_tx
                        .send(Err(fuigo_acp_lib::acp_internal_error("unknown terminal")));
                }
                _ => {}
            }
        }
    });

    let snapshot = adapter
        .wait_for_completion("t-race", Some(Duration::from_secs(600)))
        .await
        .expect("raced task answers its stamped snapshot");

    assert!(snapshot.completed);
    assert_eq!(snapshot.output, "raced to completion");
    assert_eq!(*output_polls.lock().unwrap(), 1);
}

#[tokio::test]
async fn get_task_running_fills_output_from_log() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("run.log");
    tokio::fs::write(&log, "live streamed bytes").await.unwrap();

    let adapter = AcpTerminalAdapter::new(output_unavailable_gateway(), acp::SessionId::new("s"));
    insert_task(
        &adapter,
        "t-run",
        TrackedTask {
            output_file: log,
            output_byte_limit: 1024,
            ..Default::default()
        },
    );

    let snap = adapter.get_task("t-run").await.unwrap();
    assert_eq!(snap.output, "live streamed bytes");
    assert!(!snap.completed);
    assert!(!snap.truncated);
}

/// A gateway that receives `terminal/output` and never answers (the held connection of a parked session).
fn output_held_gateway() -> GatewaySender {
    use fuigo_acp_lib::AcpClientMessage;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Some(msg) = rx.recv().await {
            if let AcpClientMessage::TerminalOutput(args) = msg {
                held.push(args);
            }
        }
    });
    GatewaySender::new(tx)
}

/// Astra r2 NEW-5: a task list against a client that holds `terminal/output` answers from the log files within
/// one bound (concurrently for all tasks), instead of waiting for the unpark.
#[tokio::test]
async fn list_tasks_with_a_held_client_answers_from_the_log_files() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = AcpTerminalAdapter::new(output_held_gateway(), acp::SessionId::new("s"));
    for name in ["a", "b", "c"] {
        let log = dir.path().join(format!("{name}.log"));
        tokio::fs::write(&log, format!("log of {name}"))
            .await
            .unwrap();
        insert_task(
            &adapter,
            name,
            TrackedTask {
                output_file: log,
                ..Default::default()
            },
        );
    }
    let started = std::time::Instant::now();
    let snaps = tokio::time::timeout(std::time::Duration::from_secs(4), adapter.list_tasks())
        .await
        .expect("the task list waited for a held terminal/output");
    assert!(started.elapsed() < std::time::Duration::from_secs(4));
    assert_eq!(snaps.len(), 3);
    assert!(snaps.iter().any(|s| s.output == "log of a"));
}

/// Astra r3 F9: a log file that never answers (a FIFO nobody writes: `open` blocks) ends the log read at the same
/// bound as the live poll; the snapshot is answered with what it has instead of stalling the caller.
#[cfg(unix)]
#[tokio::test]
async fn get_task_with_a_log_that_never_answers_is_bounded() {
    use std::os::unix::ffi::OsStrExt as _;
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("stalled.log");
    let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c_path` is a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

    let adapter = AcpTerminalAdapter::new(output_unavailable_gateway(), acp::SessionId::new("s"));
    insert_task(
        &adapter,
        "t-stalled",
        TrackedTask {
            output_file: fifo.clone(),
            output_byte_limit: 1024,
            ..Default::default()
        },
    );
    let snap = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        adapter.get_task("t-stalled"),
    )
    .await
    .expect("the log read was not bounded")
    .expect("task is tracked");
    assert!(snap.output.is_empty());
    assert!(!snap.completed);
    // Let the blocked `open` finish so the runtime can shut down.
    let _unblock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fifo)
        .unwrap();
}

/// The env of every `terminal/create` a [`recording_gateway`] received, in order.
#[cfg(unix)]
type CreatedEnvs = Arc<Mutex<Vec<Vec<(String, String)>>>>;

/// A client that records the env of every `terminal/create` and runs each command to exit 0 at once.
#[cfg(unix)]
fn recording_gateway(creates: CreatedEnvs) -> GatewaySender {
    use fuigo_acp_lib::AcpClientMessage;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                AcpClientMessage::CreateTerminal(args) => {
                    let env = args
                        .env
                        .iter()
                        .map(|v| (v.name.clone(), v.value.clone()))
                        .collect();
                    creates.lock().unwrap().push(env);
                    let _ = args
                        .response_tx
                        .send(Ok(acp::CreateTerminalResponse::new("term-1")));
                }
                AcpClientMessage::WaitForTerminalExit(args) => {
                    let exit = acp::TerminalExitStatus::new().exit_code(Some(0));
                    let _ = args
                        .response_tx
                        .send(Ok(acp::WaitForTerminalExitResponse::new(exit)));
                }
                AcpClientMessage::TerminalOutput(args) => {
                    let exit = acp::TerminalExitStatus::new().exit_code(Some(0));
                    let response = acp::TerminalOutputResponse::new(String::new(), false)
                        .exit_status(Some(exit));
                    let _ = args.response_tx.send(Ok(response));
                }
                AcpClientMessage::ReleaseTerminal(args) => {
                    let _ = args
                        .response_tx
                        .send(Ok(acp::ReleaseTerminalResponse::new()));
                }
                _ => {}
            }
        }
    });
    GatewaySender::new(tx)
}

/// The `PATH` rule installed for this crate's tests (process-wide): an empty or relative entry, or one inside the
/// directory the command runs in, steers.
#[cfg(unix)]
fn u37_path_judge(
    _command: &str,
    env: &[(String, String)],
    dir: &std::path::Path,
) -> Option<String> {
    let path = &env
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))?
        .1;
    std::env::split_paths(path)
        .any(|entry| !entry.is_absolute() || entry.starts_with(dir))
        .then(|| "PATH".to_owned())
}

#[cfg(unix)]
fn sorted(mut env: Vec<(String, String)>) -> Vec<(String, String)> {
    env.sort();
    env
}

/// u37 (round 2): an editor terminal gets the local runner's environment check, on the env `terminal/create` sends.
/// For a call approved without a grant, a session `PATH` that puts `.` or a folder of the workspace first is refused
/// before anything is sent, with the local runner's error; a grant sends it as it is; with no override (or a clean
/// one) the request env is sent unchanged. `run` and `run_background` both. Unix only: on Windows the runner shell is
/// detected from the host (pwsh first), which this crate's tests cannot pin; the shared check is proved there by
/// `fuigo_tools::sandbox_launch` `u37_client_terminal_env_is_judged_as_sent` with the shell pinned.
#[cfg(unix)]
#[tokio::test]
async fn u37_client_terminal_create_is_judged_as_the_local_runner_judges() {
    fuigo_tools::sandbox_launch::install_trust_judge(|_, _| true);
    fuigo_tools::sandbox_launch::install_env_judge(u37_path_judge);
    let dir = tempfile::tempdir().unwrap();
    let workdir = dir.path().to_path_buf();
    let inherited = std::env::var_os("PATH").expect("the test process has a PATH");
    assert_eq!(
        u37_path_judge(
            "ls",
            &[("PATH".into(), inherited.to_string_lossy().into_owned())],
            &workdir
        ),
        None,
        "precondition: the test process's own PATH is clean"
    );
    let prepend = |first: PathBuf| {
        let paths = std::iter::once(first).chain(std::env::split_paths(&inherited));
        std::env::join_paths(paths)
            .unwrap()
            .to_string_lossy()
            .into_owned()
    };
    let creates = Arc::new(Mutex::new(Vec::new()));
    let adapter = AcpTerminalAdapter::new(
        recording_gateway(Arc::clone(&creates)),
        acp::SessionId::new("s"),
    );
    let request = |path: Option<&str>, approved_without_grant: bool| {
        let mut request = background_request(workdir.join("out.log"));
        request.command = "ls".into();
        request.working_directory = workdir.clone();
        request.approved_without_grant = approved_without_grant;
        request.env = HashMap::from([("FOO".to_owned(), "1".to_owned())]);
        if let Some(path) = path {
            request.env.insert("PATH".to_owned(), path.to_owned());
        }
        request
    };
    let last_create = || creates.lock().unwrap().last().cloned().map(sorted);
    let expected = |request: &TerminalRunRequest| {
        sorted(fuigo_tools::sandbox_launch::client_terminal_env(
            request.env.clone(),
        ))
    };

    // No override: allowed, and the request's own variables go out unchanged (nothing added on Unix).
    let clean = request(None, true);
    let want = expected(&clean);
    #[cfg(unix)]
    assert_eq!(want, vec![("FOO".to_owned(), "1".to_owned())]);
    adapter.run(clean).await.expect("a clean environment runs");
    assert_eq!(last_create(), Some(want));

    // A clean session PATH: allowed, sent as it is.
    let same = inherited.to_string_lossy().into_owned();
    let clean = request(Some(&same), true);
    let want = expected(&clean);
    adapter.run(clean).await.expect("a clean session PATH runs");
    assert_eq!(last_create(), Some(want));

    for path in [prepend(PathBuf::from(".")), prepend(workdir.join("bin"))] {
        let sent = creates.lock().unwrap().len();
        let Err(err) = adapter.run(request(Some(&path), true)).await else {
            panic!("{path}: a steering session PATH must be refused");
        };
        let local = std::io::Error::from(fuigo_tools::sandbox_launch::SandboxLaunchError::new(
            fuigo_tools::sandbox_launch::ChildEnvSteers {
                name: "PATH".to_owned(),
            },
        ));
        let local = ComputerError::from(local).to_string();
        assert_eq!(err.to_string(), local, "{path}");
        assert_eq!(
            creates.lock().unwrap().len(),
            sent,
            "{path}: nothing reaches the client"
        );
        let Err(err) = adapter.run_background(request(Some(&path), true)).await else {
            panic!("{path}: a steering session PATH must be refused in the background too");
        };
        assert_eq!(err.to_string(), local, "{path}: background");
        assert_eq!(
            creates.lock().unwrap().len(),
            sent,
            "{path}: nothing reaches the client from the background"
        );

        // A grant approved it: not judged, sent as it is.
        let granted = request(Some(&path), false);
        let want = expected(&granted);
        adapter.run(granted).await.expect("a granted call runs");
        assert_eq!(last_create(), Some(want), "{path}");
    }
}

#[tokio::test]
async fn batch_kill_settles_an_acp_terminal_even_if_create_was_in_flight() {
    use fuigo_acp_lib::AcpClientMessage;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let adapter = Arc::new(AcpTerminalAdapter::new(
        GatewaySender::new(tx),
        acp::SessionId::new("batch"),
    ));
    let dir = tempfile::tempdir().unwrap();
    let request = background_request(dir.path().join("output.log"));
    let runner = adapter.clone();
    let task = tokio::spawn(
        fuigo_tools::batch::FOREGROUND_ONLY.scope((), async move { runner.run(request).await }),
    );
    let Some(AcpClientMessage::CreateTerminal(create)) = rx.recv().await else {
        panic!("missing terminal/create");
    };
    task.abort();
    assert!(matches!(task.await, Err(error) if error.is_cancelled()));

    let task = tokio::spawn(async move {
        adapter.settle_foreground_commands_by_owner("owner-1").await;
    });
    let _ = create
        .response_tx
        .send(Ok(acp::CreateTerminalResponse::new("late")));
    let Some(AcpClientMessage::KillTerminalCommand(kill)) = rx.recv().await else {
        panic!("missing terminal/kill");
    };
    assert_eq!(kill.request.terminal_id.0.as_ref(), "late");
    let _ = kill.response_tx.send(Ok(acp::KillTerminalResponse::new()));
    let Some(AcpClientMessage::ReleaseTerminal(release)) = rx.recv().await else {
        panic!("missing terminal/release");
    };
    assert_eq!(release.request.terminal_id.0.as_ref(), "late");
    assert!(!task.is_finished());
    let _ = release
        .response_tx
        .send(Ok(acp::ReleaseTerminalResponse::new()));
    task.await.unwrap();
}

/// A parent batch and a subagent's batch each hold a client terminal on the shared adapter; returns the terminals
/// the batch-end kill (`by_owner`) or the session-wide cancel kill stops.
async fn terminals_killed_at_parent_batch_end(by_owner: bool) -> Vec<String> {
    use fuigo_acp_lib::AcpClientMessage;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let adapter = Arc::new(AcpTerminalAdapter::new(
        GatewaySender::new(tx),
        acp::SessionId::new("shared"),
    ));
    let dir = tempfile::tempdir().unwrap();
    let mut runs = Vec::new();
    for owner in ["parent", "sub-a"] {
        let mut request = background_request(dir.path().join(format!("{owner}.log")));
        request.owner_session_id = Some(owner.into());
        let runner = adapter.clone();
        runs.push(tokio::spawn(
            fuigo_tools::batch::FOREGROUND_ONLY.scope((), async move { runner.run(request).await }),
        ));
        let Some(AcpClientMessage::CreateTerminal(create)) = rx.recv().await else {
            panic!("missing terminal/create");
        };
        let _ = create
            .response_tx
            .send(Ok(acp::CreateTerminalResponse::new(format!(
                "{owner}-term"
            ))));
        let Some(AcpClientMessage::WaitForTerminalExit(wait)) = rx.recv().await else {
            panic!("missing terminal/wait_for_exit");
        };
        // Keep the exit wait pending: the command is still running.
        std::mem::forget(wait);
    }

    let killer = adapter.clone();
    let kill = tokio::spawn(async move {
        if by_owner {
            killer.settle_foreground_commands_by_owner("parent").await;
        } else {
            killer.kill_foreground_commands().await;
        }
    });
    let mut killed = Vec::new();
    while !kill.is_finished() {
        let message = tokio::select! {
            message = rx.recv() => message.expect("gateway open"),
            _ = tokio::time::sleep(Duration::from_millis(50)) => continue,
        };
        match message {
            AcpClientMessage::KillTerminalCommand(kill) => {
                killed.push(kill.request.terminal_id.0.to_string());
                let _ = kill.response_tx.send(Ok(acp::KillTerminalResponse::new()));
            }
            AcpClientMessage::ReleaseTerminal(release) => {
                let _ = release
                    .response_tx
                    .send(Ok(acp::ReleaseTerminalResponse::new()));
            }
            _ => {}
        }
    }
    kill.await.unwrap();
    for run in runs {
        run.abort();
    }
    killed
}

#[tokio::test]
async fn parent_batch_end_kills_only_its_own_acp_terminal() {
    assert_eq!(
        terminals_killed_at_parent_batch_end(true).await,
        ["parent-term"],
        "a subagent's terminal on the shared adapter must survive the parent's batch end"
    );
}

#[derive(Clone, Copy, Debug)]
enum Unanswered {
    Create,
    Kill,
    Release,
}

/// A batch command's client never answers `stalled`. Returns how long the batch-end settle waited, the gateway,
/// and the held `terminal/create` when that is the unanswered request.
async fn settle_with_unanswered(
    stalled: Unanswered,
) -> (
    Duration,
    tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
    Option<fuigo_acp_lib::AcpArgs<acp::CreateTerminalRequest>>,
) {
    use fuigo_acp_lib::AcpClientMessage;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let adapter = Arc::new(AcpTerminalAdapter::new(
        GatewaySender::new(tx),
        acp::SessionId::new("stalled"),
    ));
    let dir = tempfile::tempdir().unwrap();
    let request = background_request(dir.path().join("output.log"));
    let runner = adapter.clone();
    let run = tokio::spawn(
        fuigo_tools::batch::FOREGROUND_ONLY.scope((), async move { runner.run(request).await }),
    );
    let Some(AcpClientMessage::CreateTerminal(create)) = rx.recv().await else {
        panic!("missing terminal/create");
    };
    let mut held = Vec::new();
    let create = if let Unanswered::Create = stalled {
        Some(create)
    } else {
        let _ = create
            .response_tx
            .send(Ok(acp::CreateTerminalResponse::new("running")));
        let Some(AcpClientMessage::WaitForTerminalExit(wait)) = rx.recv().await else {
            panic!("missing terminal/wait_for_exit");
        };
        held.push(wait);
        None
    };
    // The batch ended: its driver dropped the command's waiter.
    run.abort();

    let started = tokio::time::Instant::now();
    let settle = adapter.settle_foreground_commands_by_owner("owner-1");
    tokio::pin!(settle);
    let settled = {
        let answer = async {
            loop {
                match rx.recv().await.expect("gateway open") {
                    AcpClientMessage::KillTerminalCommand(kill) => {
                        if let Unanswered::Kill = stalled {
                            std::mem::forget(kill);
                        } else {
                            let _ = kill.response_tx.send(Ok(acp::KillTerminalResponse::new()));
                        }
                    }
                    AcpClientMessage::ReleaseTerminal(release) => {
                        if let Unanswered::Release = stalled {
                            std::mem::forget(release);
                        } else {
                            let _ = release
                                .response_tx
                                .send(Ok(acp::ReleaseTerminalResponse::new()));
                        }
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
        };
        let answer = std::pin::pin!(answer);
        tokio::time::timeout(fuigo_tools::batch::END_BOUND * 4, async {
            tokio::select! {
                () = &mut settle => {}
                () = answer => {}
            }
        })
        .await
    };
    assert!(
        settled.is_ok(),
        "{stalled:?}: the batch end waited on a client that never answers"
    );
    drop(held);
    (started.elapsed(), rx, create)
}

#[tokio::test(start_paused = true)]
async fn batch_end_does_not_wait_past_its_bound_on_an_unanswered_create() {
    use fuigo_acp_lib::AcpClientMessage;

    let (waited, mut rx, create) = settle_with_unanswered(Unanswered::Create).await;
    assert!(waited <= fuigo_tools::batch::END_BOUND, "waited {waited:?}");

    // The client answers after the batch ended: that terminal is killed and released then.
    let _ = create
        .expect("held terminal/create")
        .response_tx
        .send(Ok(acp::CreateTerminalResponse::new("late")));
    let Some(AcpClientMessage::KillTerminalCommand(kill)) = rx.recv().await else {
        panic!("a late terminal must be killed");
    };
    assert_eq!(kill.request.terminal_id.0.as_ref(), "late");
    let _ = kill.response_tx.send(Ok(acp::KillTerminalResponse::new()));
    let Some(AcpClientMessage::ReleaseTerminal(release)) = rx.recv().await else {
        panic!("a late terminal must be released");
    };
    assert_eq!(release.request.terminal_id.0.as_ref(), "late");
}

#[tokio::test(start_paused = true)]
async fn batch_end_does_not_wait_past_its_bound_on_an_unanswered_kill() {
    let (waited, ..) = settle_with_unanswered(Unanswered::Kill).await;
    assert!(waited <= fuigo_tools::batch::END_BOUND, "waited {waited:?}");
}

#[tokio::test(start_paused = true)]
async fn batch_end_does_not_wait_past_its_bound_on_an_unanswered_release() {
    let (waited, ..) = settle_with_unanswered(Unanswered::Release).await;
    assert!(waited <= fuigo_tools::batch::END_BOUND, "waited {waited:?}");
}

/// Starts `owner`'s command on the shared adapter (a batch command when `batch`) and keeps its exit wait pending, so
/// it is a running command. Returns the run's task.
async fn start_running_command(
    adapter: &Arc<AcpTerminalAdapter>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
    dir: &std::path::Path,
    owner: &str,
    id: &str,
    batch: bool,
) -> tokio::task::JoinHandle<Result<TerminalRunResult, ComputerError>> {
    use fuigo_acp_lib::AcpClientMessage;

    let mut request = background_request(dir.join(format!("{id}.log")));
    request.owner_session_id = Some(owner.into());
    let runner = adapter.clone();
    let run = if batch {
        tokio::spawn(
            fuigo_tools::batch::FOREGROUND_ONLY.scope((), async move { runner.run(request).await }),
        )
    } else {
        tokio::spawn(async move { runner.run(request).await })
    };
    let Some(AcpClientMessage::CreateTerminal(create)) = rx.recv().await else {
        panic!("missing terminal/create");
    };
    let _ = create
        .response_tx
        .send(Ok(acp::CreateTerminalResponse::new(id.to_string())));
    let Some(AcpClientMessage::WaitForTerminalExit(wait)) = rx.recv().await else {
        panic!("missing terminal/wait_for_exit");
    };
    // Keep the exit wait pending: the command is still running.
    std::mem::forget(wait);
    run
}

/// Answers every kill and release the adapter sends until `call` finishes; returns the killed terminal ids.
async fn killed_by(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
    call: impl std::future::Future<Output = ()>,
) -> Vec<String> {
    use fuigo_acp_lib::AcpClientMessage;

    let mut killed = Vec::new();
    let mut call = std::pin::pin!(call);
    loop {
        tokio::select! {
            () = &mut call => break,
            message = rx.recv() => match message.expect("gateway open") {
                AcpClientMessage::KillTerminalCommand(kill) => {
                    killed.push(kill.request.terminal_id.0.to_string());
                    let _ = kill.response_tx.send(Ok(acp::KillTerminalResponse::new()));
                }
                AcpClientMessage::ReleaseTerminal(release) => {
                    let _ = release.response_tx.send(Ok(acp::ReleaseTerminalResponse::new()));
                }
                other => panic!("unexpected {other:?}"),
            },
        }
    }
    killed
}

/// R-427: the owner kill used when a batch was ending reaches only this owner's ordinary foreground command; a batch
/// terminal, another session's command, and a normal Stop's kill are left as they are.
#[tokio::test(start_paused = true)]
async fn after_batch_kill_reaches_only_the_owners_ordinary_command() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let adapter = Arc::new(AcpTerminalAdapter::new(
        GatewaySender::new(tx),
        acp::SessionId::new("shared"),
    ));
    let dir = tempfile::tempdir().unwrap();
    let mut runs = Vec::new();
    for (owner, id, batch) in [
        ("parent", "parent-batch", true),
        ("parent", "parent-later", false),
        ("sub-a", "sub-later", false),
    ] {
        runs.push(start_running_command(&adapter, &mut rx, dir.path(), owner, id, batch).await);
    }

    let a = adapter.clone();
    let settled = killed_by(&mut rx, async move {
        a.settle_foreground_commands_by_owner("parent").await;
    })
    .await;
    assert_eq!(
        settled,
        ["parent-batch"],
        "a batch end must not reach ordinary commands"
    );

    let a = adapter.clone();
    let after = killed_by(&mut rx, async move {
        a.kill_foreground_commands_after_batch("parent").await;
    })
    .await;
    assert_eq!(
        after,
        ["parent-later"],
        "only this owner's ordinary command"
    );

    // A subagent's normal Stop (the by-owner kill) sends nothing to the client terminal, as before.
    let a = adapter.clone();
    let by_owner = killed_by(&mut rx, async move {
        a.kill_foreground_commands_by_owner("sub-a").await;
    })
    .await;
    assert!(by_owner.is_empty(), "{by_owner:?}");
    let a = adapter.clone();
    let forgotten = killed_by(&mut rx, async move {
        a.kill_foreground_commands_after_batch("sub-a").await;
    })
    .await;
    assert!(
        forgotten.is_empty(),
        "a stopped subagent's command is no longer remembered: {forgotten:?}"
    );

    let a = adapter.clone();
    let normal = killed_by(&mut rx, async move { a.kill_foreground_commands().await }).await;
    assert!(
        normal.is_empty(),
        "a normal Stop kills no ordinary client command: {normal:?}"
    );
    for run in runs {
        run.abort();
    }
}

/// R-427: the kill and the release go out together, so a client that never answers the kill still gets the release.
#[tokio::test(start_paused = true)]
async fn an_unanswered_kill_does_not_hold_back_the_release() {
    use fuigo_acp_lib::AcpClientMessage;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let adapter = Arc::new(AcpTerminalAdapter::new(
        GatewaySender::new(tx),
        acp::SessionId::new("shared"),
    ));
    let dir = tempfile::tempdir().unwrap();
    let run = start_running_command(&adapter, &mut rx, dir.path(), "parent", "held", true).await;
    let a = adapter.clone();
    let settle = tokio::spawn(async move { a.settle_foreground_commands_by_owner("parent").await });
    let Some(AcpClientMessage::KillTerminalCommand(kill)) = rx.recv().await else {
        panic!("missing terminal/kill");
    };
    // Never answered.
    std::mem::forget(kill);
    let released = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await;
    assert!(
        matches!(released, Ok(Some(AcpClientMessage::ReleaseTerminal(_)))),
        "the release must not wait for the kill's answer"
    );
    settle.await.unwrap();
    run.abort();
}

/// R-427: a late create whose id a newer running command already holds is left alone.
#[tokio::test(start_paused = true)]
async fn a_late_create_with_an_id_in_use_leaves_the_newer_command_alone() {
    use fuigo_acp_lib::AcpClientMessage;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let adapter = Arc::new(AcpTerminalAdapter::new(
        GatewaySender::new(tx),
        acp::SessionId::new("shared"),
    ));
    let dir = tempfile::tempdir().unwrap();
    let mut request = background_request(dir.path().join("batch.log"));
    request.owner_session_id = Some("parent".into());
    let runner = adapter.clone();
    let batch = tokio::spawn(
        fuigo_tools::batch::FOREGROUND_ONLY.scope((), async move { runner.run(request).await }),
    );
    let Some(AcpClientMessage::CreateTerminal(late)) = rx.recv().await else {
        panic!("missing terminal/create");
    };
    batch.abort();
    let a = adapter.clone();
    // The batch ended with its create unanswered.
    a.settle_foreground_commands_by_owner("parent").await;

    // The client reuses the id for the step's next, running command.
    let run = start_running_command(&adapter, &mut rx, dir.path(), "parent", "dup", false).await;
    let _ = late
        .response_tx
        .send(Ok(acp::CreateTerminalResponse::new("dup")));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        rx.try_recv().is_err(),
        "the late create killed or released the newer command that holds its id"
    );
    run.abort();
}

/// Starts an ordinary (not batch) command of `owner-1` whose `terminal/create` the client holds, then aborts the run
/// as a turn abort does. Returns the held create.
async fn aborted_with_create_unanswered(
    adapter: &Arc<AcpTerminalAdapter>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
    dir: &std::path::Path,
) -> fuigo_acp_lib::AcpArgs<acp::CreateTerminalRequest> {
    use fuigo_acp_lib::AcpClientMessage;

    let request = background_request(dir.join("ordinary.log"));
    let runner = adapter.clone();
    let run = tokio::spawn(async move { runner.run(request).await });
    let Some(AcpClientMessage::CreateTerminal(create)) = rx.recv().await else {
        panic!("missing terminal/create");
    };
    run.abort();
    assert!(matches!(run.await, Err(error) if error.is_cancelled()));
    create
}

/// A batch ended while an ordinary command's create was unanswered: when the client answers, the command is killed
/// and released, as a batch's own creates are.
#[tokio::test(start_paused = true)]
async fn an_ordinary_create_unanswered_at_a_batch_end_is_killed_once_answered() {
    use fuigo_acp_lib::AcpClientMessage;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let adapter = Arc::new(AcpTerminalAdapter::new(
        GatewaySender::new(tx),
        acp::SessionId::new("shared"),
    ));
    let dir = tempfile::tempdir().unwrap();
    let held = aborted_with_create_unanswered(&adapter, &mut rx, dir.path()).await;

    let a = adapter.clone();
    let mut after =
        Box::pin(async move { a.kill_foreground_commands_after_batch("owner-1").await });
    // The first poll marks the create; the answer then finds it marked.
    assert!(futures::poll!(after.as_mut()).is_pending());
    let after = tokio::spawn(after);
    let _ = held
        .response_tx
        .send(Ok(acp::CreateTerminalResponse::new("late")));
    let Some(AcpClientMessage::KillTerminalCommand(kill)) = rx.recv().await else {
        panic!("a late ordinary command must be killed");
    };
    assert_eq!(kill.request.terminal_id.0.as_ref(), "late");
    let _ = kill.response_tx.send(Ok(acp::KillTerminalResponse::new()));
    let Some(AcpClientMessage::ReleaseTerminal(release)) = rx.recv().await else {
        panic!("a late ordinary command must be released");
    };
    assert_eq!(release.request.terminal_id.0.as_ref(), "late");
    let _ = release
        .response_tx
        .send(Ok(acp::ReleaseTerminalResponse::new()));
    after.await.unwrap();
}

#[derive(Clone, Copy, Debug)]
enum Stopped {
    Normal,
    Subagent,
    Nothing,
}

/// R-427 (2): without a batch ending, the late answer to an ordinary command's create sends nothing, as on main.
#[tokio::test(start_paused = true)]
async fn an_ordinary_create_unanswered_without_a_batch_end_sends_nothing() {
    for stopped in [Stopped::Normal, Stopped::Subagent, Stopped::Nothing] {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let adapter = Arc::new(AcpTerminalAdapter::new(
            GatewaySender::new(tx),
            acp::SessionId::new("shared"),
        ));
        let dir = tempfile::tempdir().unwrap();
        let held = aborted_with_create_unanswered(&adapter, &mut rx, dir.path()).await;
        match stopped {
            Stopped::Normal => adapter.kill_foreground_commands().await,
            Stopped::Subagent => adapter.kill_foreground_commands_by_owner("owner-1").await,
            Stopped::Nothing => {}
        }
        let _ = held
            .response_tx
            .send(Ok(acp::CreateTerminalResponse::new("late")));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            rx.try_recv().is_err(),
            "{stopped:?}: a request went out for the late command"
        );
        if !matches!(stopped, Stopped::Nothing) {
            // A stopped command is no longer remembered: a later batch end does not reach it.
            adapter
                .kill_foreground_commands_after_batch("owner-1")
                .await;
            assert!(
                rx.try_recv().is_err(),
                "{stopped:?}: the stopped command was killed later"
            );
        }
    }
}

/// A late create whose id belongs to a running background command leaves that command alone.
#[tokio::test(start_paused = true)]
async fn a_late_create_with_the_id_of_a_background_command_leaves_it_alone() {
    use fuigo_acp_lib::AcpClientMessage;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let adapter = Arc::new(AcpTerminalAdapter::new(
        GatewaySender::new(tx),
        acp::SessionId::new("shared"),
    ));
    let dir = tempfile::tempdir().unwrap();
    let mut request = background_request(dir.path().join("batch.log"));
    request.owner_session_id = Some("parent".into());
    let runner = adapter.clone();
    let batch = tokio::spawn(
        fuigo_tools::batch::FOREGROUND_ONLY.scope((), async move { runner.run(request).await }),
    );
    let Some(AcpClientMessage::CreateTerminal(late)) = rx.recv().await else {
        panic!("missing terminal/create");
    };
    batch.abort();
    // The batch ended with its create unanswered.
    adapter.settle_foreground_commands_by_owner("parent").await;

    // The client reuses the id for a background command, which keeps running.
    let background = adapter.clone();
    let output = dir.path().join("background.log");
    let started =
        tokio::spawn(async move { background.run_background(background_request(output)).await });
    let Some(AcpClientMessage::CreateTerminal(create)) = rx.recv().await else {
        panic!("missing terminal/create for the background command");
    };
    let _ = create
        .response_tx
        .send(Ok(acp::CreateTerminalResponse::new("dup")));
    started.await.unwrap().expect("background command starts");

    let _ = late
        .response_tx
        .send(Ok(acp::CreateTerminalResponse::new("dup")));
    tokio::time::sleep(Duration::from_secs(1)).await;
    // The background command's own watcher may be asking for its exit; only a kill or release would be wrong.
    while let Ok(message) = rx.try_recv() {
        assert!(
            !matches!(
                message,
                AcpClientMessage::KillTerminalCommand(_) | AcpClientMessage::ReleaseTerminal(_)
            ),
            "the late create killed or released the background command that holds its id"
        );
    }
}
