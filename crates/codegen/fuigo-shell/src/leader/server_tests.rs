use std::time::Duration;

use super::*;
use crate::leader::protocol::read_message;
use crate::leader::transport::LeaderListener;
use tempfile::TempDir;

/// Parse a raw payload for the parse-once helper APIs.
/// Panics on invalid JSON: the routing loop parses once up front, so non-JSON payloads never reach the helpers (they forward or drop verbatim).
fn pv(payload: &str) -> serde_json::Value {
    serde_json::from_str(payload).expect("test payload must be valid JSON")
}

/// The relaunch drain must wait on the `AgentActivity` signal, because relay-driven turns never set the IPC `agent_busy` flag.
/// It must also flush registered session actors before cancelling.
#[tokio::test]
async fn relaunch_drain_waits_for_agent_activity_and_flushes_sessions() {
    let (shutdown_tx, _shutdown_rx) =
        watch::channel(super::super::protocol::ShutdownReason::Manual);
    let cancel = CancellationToken::new();
    let agent_busy = Arc::new(AtomicBool::new(false)); // IPC view: idle
    let activity = AgentActivity::default();
    let (mut cmd_rx, prompt_id, _pending) = activity.register_for_test("s1");

    // Agent view: a relay-driven turn is running.
    *prompt_id.lock().unwrap() = Some("prompt-1".to_string());

    // Simulated session actor: exits on Shutdown, asserting cancel order.
    let cancel_for_actor = cancel.clone();
    let actor = tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            if matches!(cmd, crate::session::SessionCommand::Shutdown(_)) {
                assert!(
                    !cancel_for_actor.is_cancelled(),
                    "flush must run before the leader cancels"
                );
                return;
            }
        }
    });

    spawn_relaunch_drain(shutdown_tx, cancel.clone(), agent_busy, activity);

    // Drain must hold while the turn is running.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !cancel.is_cancelled(),
        "drain must not cancel while a relay-driven turn is running"
    );

    // The turn ends: the drain flushes the session, then cancels
    *prompt_id.lock().unwrap() = None;
    tokio::time::timeout(Duration::from_secs(5), cancel.cancelled())
        .await
        .expect("drain should cancel once the agent goes idle");
    actor.await.expect("session actor should get Shutdown");
}

/// `ServerMessageRef::Acp` is the borrowed serialize-only mirror the client writer uses for shared payloads.
/// It must stay byte-identical on the wire to `ServerMessage::Acp`, or clients would fail to decode ACP frames.
#[test]
fn server_message_ref_is_wire_identical() {
    let payload = r#"{"jsonrpc":"2.0","method":"session/update","params":{"x":1}}"#;
    let owned = serde_json::to_vec(&ServerMessage::Acp {
        payload: payload.to_string(),
    })
    .unwrap();
    let borrowed = serde_json::to_vec(&ServerMessageRef::Acp { payload }).unwrap();
    assert_eq!(owned, borrowed);

    // And the client-side decode of the borrowed form round-trips.
    let decoded: ServerMessage = serde_json::from_slice(&borrowed).unwrap();
    match decoded {
        ServerMessage::Acp { payload: p } => assert_eq!(p, payload),
        other => panic!("expected Acp, got {other:?}"),
    }
}

/// An UNMUTATED payload forwards to the agent byte-for-byte.
/// Parsing for classification must never normalize key order or whitespace of pass-through traffic.
#[test]
fn outbound_payload_verbatim_when_unmutated() {
    let original = r#"{ "b" : 1,    "a": 2 }"#.to_string();
    let json = pv(&original);
    let out = select_outbound_payload(Some(&json), false, original.clone());
    assert_eq!(
        out, original,
        "unmutated payloads must forward verbatim (exact bytes, not re-serialized)"
    );
}

/// A MUTATED payload is re-serialized from the injected/rewritten `Value` (semantically equal, but no longer the original odd formatting).
#[test]
fn outbound_payload_reserialized_when_mutated() {
    let original = r#"{ "b" : 1,    "a": 2 }"#.to_string();
    let json = pv(&original);
    let out = select_outbound_payload(Some(&json), true, original.clone());
    assert_ne!(
        out, original,
        "mutated payloads must be re-serialized from the Value, not the stale original"
    );
    assert_eq!(
        pv(&out),
        json,
        "the re-serialized payload must be semantically identical to the mutated Value"
    );
}

/// A non-JSON payload (`json = None`) is never parsed or re-serialized.
/// It passes through untouched, the same as when each helper parsed for itself and hit a parse failure.
#[test]
fn outbound_payload_non_json_passthrough() {
    let original = "not json".to_string();
    let out = select_outbound_payload(None, false, original.clone());
    assert_eq!(
        out, original,
        "non-JSON payloads must pass through verbatim"
    );
}

#[test]
fn decide_relaunch_is_idempotent_and_directional() {
    let temp = TempDir::new().unwrap();
    let sock = temp.path().join("leader.sock");
    let control_state = LeaderServerControlState::new(LeaderServerMetadata {
        pid: std::process::id(),
        socket_path: sock.clone(),
        lock_path: sock.with_extension("lock"),
        ws_url_suffix: String::new(),
        leader_binary_version: "0.1.100".to_string(),
    });
    let relaunching = AtomicBool::new(false);

    // An equal version is declined, and the flag is NOT set
    assert!(matches!(
        decide_relaunch_for_update(&control_state, "0.1.100".to_string(), &relaunching),
        Ok(ControlPayload::RelaunchDeclined { .. })
    ));
    assert!(!relaunching.load(Ordering::SeqCst));

    // A strictly-older target (a downgrade) is declined; never downgrade
    assert!(matches!(
        decide_relaunch_for_update(&control_state, "0.1.0".to_string(), &relaunching),
        Ok(ControlPayload::RelaunchDeclined { .. })
    ));
    // An unparseable target is declined (dev "unknown" builds)
    assert!(matches!(
        decide_relaunch_for_update(&control_state, "unknown".to_string(), &relaunching),
        Ok(ControlPayload::RelaunchDeclined { .. })
    ));
    assert!(!relaunching.load(Ordering::SeqCst));

    // A newer target is accepted and sets the flag
    assert!(matches!(
        decide_relaunch_for_update(&control_state, "0.2.0".to_string(), &relaunching),
        Ok(ControlPayload::Relaunching { .. })
    ));
    assert!(relaunching.load(Ordering::SeqCst));

    // A second request while the flag is set is declined (idempotent)
    assert!(matches!(
        decide_relaunch_for_update(&control_state, "0.3.0".to_string(), &relaunching),
        Ok(ControlPayload::RelaunchDeclined { .. })
    ));
}

/// P124: `StopForDowngrade` is the mirror of `RelaunchForUpdate`: only a target strictly OLDER than the leader is accepted.
#[test]
fn decide_stop_for_downgrade_is_directional_and_idempotent() {
    let temp = TempDir::new().unwrap();
    let sock = temp.path().join("leader.sock");
    let control_state = LeaderServerControlState::new(LeaderServerMetadata {
        pid: std::process::id(),
        socket_path: sock.clone(),
        lock_path: sock.with_extension("lock"),
        ws_url_suffix: String::new(),
        leader_binary_version: "0.1.100".to_string(),
    });
    let relaunching = AtomicBool::new(false);
    for not_older in ["0.1.100", "0.2.0", "unknown"] {
        assert!(
            matches!(
                decide_stop_for_downgrade(&control_state, not_older.to_string(), &relaunching),
                Ok(ControlPayload::RelaunchDeclined { .. })
            ),
            "{not_older}"
        );
        assert!(!relaunching.load(Ordering::SeqCst), "{not_older}");
    }
    assert!(matches!(
        decide_stop_for_downgrade(&control_state, "0.1.0".to_string(), &relaunching),
        Ok(ControlPayload::Relaunching { .. })
    ));
    assert!(relaunching.load(Ordering::SeqCst));
    assert!(matches!(
        decide_stop_for_downgrade(&control_state, "0.0.9".to_string(), &relaunching),
        Ok(ControlPayload::RelaunchDeclined { .. })
    ));
    // The ordinary relaunch keeps its never-downgrade guard.
    let other = AtomicBool::new(false);
    assert!(matches!(
        decide_relaunch_for_update(&control_state, "0.1.0".to_string(), &other),
        Ok(ControlPayload::RelaunchDeclined { .. })
    ));
}

#[derive(Debug)]
struct TestAuth;
impl AuthProvider for TestAuth {
    fn current(&self) -> AuthCredential {
        AuthCredential::bearer("test-token")
    }
}

#[tokio::test]
async fn wait_for_leader_auth_returns_when_already_wired() {
    let ws = WorkspaceControl::new(None);
    ws.auth.send_replace(Some(Arc::new(TestAuth)));
    let cancel = CancellationToken::new();
    let auth = wait_for_leader_auth(&ws, &cancel).await.expect("wired");
    assert!(matches!(auth.current(), AuthCredential::Bearer { .. }));
}

#[tokio::test]
async fn wait_for_leader_auth_resolves_when_wired_late() {
    // A command can arrive before auth is wired; it must wait, not fail.
    let ws = Arc::new(WorkspaceControl::new(None));
    let cancel = CancellationToken::new();
    let waiter = {
        let ws = ws.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move { wait_for_leader_auth(&ws, &cancel).await.is_ok() })
    };
    tokio::task::yield_now().await;
    ws.auth.send_replace(Some(Arc::new(TestAuth)));
    assert!(waiter.await.unwrap(), "auth wired late should resolve Ok");
}

#[tokio::test]
async fn workspace_start_errors_when_cancelled_before_auth() {
    // Cancelling while auth is unwired returns a clean error, no hang
    let state = default_test_control_state(Path::new("/tmp/fuigo-ws-auth-test.sock"));
    let cancel = CancellationToken::new();
    cancel.cancel();
    let err = handle_workspace_start(state, None, "/tmp".to_string(), cancel)
        .await
        .unwrap_err();
    assert!(
        err.message.contains("shutting down"),
        "unexpected error: {}",
        err.message
    );
}

async fn setup_test_server(
    temp: &TempDir,
) -> (PathBuf, CancellationToken, mpsc::UnboundedReceiver<String>) {
    let sock_path = temp.path().join("test.sock");
    let handle = spawn_leader_server(sock_path.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    (sock_path, handle.cancel, handle.acp_rx)
}

async fn setup_test_server_with_client_count(
    temp: &TempDir,
) -> (
    PathBuf,
    CancellationToken,
    mpsc::UnboundedReceiver<String>,
    Arc<AtomicUsize>,
) {
    let sock_path = temp.path().join("test.sock");
    let handle = spawn_leader_server(sock_path.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    (sock_path, handle.cancel, handle.acp_rx, handle.client_count)
}

/// Like `setup_test_server` but uses `no_exit_on_disconnect=true` and exposes `response_tx` for injecting agent responses.
async fn setup_persistent_server(
    temp: &TempDir,
) -> (PathBuf, CancellationToken, mpsc::UnboundedSender<String>) {
    let (sock_path, cancel, response_tx, _acp_rx) = setup_persistent_server_with_agent(temp).await;
    (sock_path, cancel, response_tx)
}

/// Like `setup_persistent_server` but also returns the agent-side receiver (`acp_rx`) so a test can observe forwarded requests.
/// That lets a test read a `session/load`'s namespaced id and echo a matching load response.
/// Completing the load matters because the leader buffers live broadcasts to a loading client until its load response arrives (see `complete_load`).
async fn setup_persistent_server_with_agent(
    temp: &TempDir,
) -> (
    PathBuf,
    CancellationToken,
    mpsc::UnboundedSender<String>,
    mpsc::UnboundedReceiver<String>,
) {
    let sock_path = temp.path().join("test.sock");
    let control = default_test_control_state(&sock_path);
    setup_machine_test_server(sock_path, control).await
}

async fn setup_machine_test_server(
    sock_path: PathBuf,
    control_state: LeaderServerControlState,
) -> (
    PathBuf,
    CancellationToken,
    mpsc::UnboundedSender<String>,
    mpsc::UnboundedReceiver<String>,
) {
    let (acp_tx, acp_rx) = mpsc::unbounded_channel();
    let (response_tx, response_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let sock_clone = sock_path.clone();
    let cancel_clone = cancel.clone();
    let (_ready_tx, ready_rx) = watch::channel(true);
    let (shutdown_tx, _shutdown_rx) =
        watch::channel(super::super::protocol::ShutdownReason::Manual);
    tokio::spawn(async move {
        let _ = run_leader_server(
            sock_clone,
            acp_tx,
            response_rx,
            cancel_clone,
            true,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
            AgentActivity::default(),
            ready_rx,
            watch::channel(false).0,
            shutdown_tx,
            None, // use LEADER_VERSION constant
            control_state,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    (sock_path, cancel, response_tx, acp_rx)
}

/// Complete an in-flight `session/load` in a test.
/// Reads the forwarded load request to learn its leader-assigned namespaced id, then echoes a `LoadSessionResponse` with that id.
/// That routes the response back to the loading client AND flushes any live notifications the leader buffered during the load window.
async fn complete_load(
    acp_rx: &mut mpsc::UnboundedReceiver<String>,
    response_tx: &mpsc::UnboundedSender<String>,
) {
    loop {
        let forwarded = tokio::time::timeout(Duration::from_secs(1), acp_rx.recv())
            .await
            .expect("timed out waiting for forwarded session/load")
            .expect("agent channel closed");
        let json: serde_json::Value = serde_json::from_str(&forwarded).unwrap();
        if json.get("method").and_then(|m| m.as_str()) == Some("session/load") {
            let id = json.get("id").cloned().unwrap();
            let response = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "models": [] },
            });
            response_tx.send(response.to_string()).unwrap();
            return;
        }
    }
}

/// Connect and register a client, returning the split stream.
async fn connect_and_register(
    sock_path: &std::path::Path,
    client_type: &str,
) -> (
    tokio::io::ReadHalf<LeaderStream>,
    tokio::io::WriteHalf<LeaderStream>,
) {
    connect_and_register_with_mode(sock_path, client_type, ClientMode::Stdio).await
}

/// Like [`connect_and_register`] but with an explicit [`ClientMode`], for tests that exercise mode-dependent server behavior (relay demand).
async fn connect_and_register_with_mode(
    sock_path: &std::path::Path,
    client_type: &str,
    mode: ClientMode,
) -> (
    tokio::io::ReadHalf<LeaderStream>,
    tokio::io::WriteHalf<LeaderStream>,
) {
    let stream = LeaderStream::connect(sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: client_type.into(),
            mode,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();
    (reader, writer)
}

/// A Stdio registration must NOT signal relay demand: a leader serving only interactive clients (TUI dashboard, IDE) keeps the grok.com relay off.
/// The first Headless registration (the devbox / `fuigo agent headless` flow) flips the watch so `run_leader` starts the deferred relay connection.
#[tokio::test]
async fn relay_demand_signals_only_on_headless_registration() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("relay-demand.sock");
    let handle = spawn_leader_server(sock_path.clone()).await.unwrap();
    let mut relay_demand_rx = handle.relay_demand_rx.clone();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // A Stdio (interactive) client registers: demand must stay false.
    // Hold the connection open so the server doesn't exit on disconnect.
    let _stdio = connect_and_register_with_mode(&sock_path, "fuigo-tui", ClientMode::Stdio).await;
    // The Registered server-event is processed asynchronously after the wire ack
    // Give the server loop a beat before asserting the negative
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !*relay_demand_rx.borrow(),
        "stdio registration must not signal relay demand"
    );

    // A Headless (devbox-flow) client registers: demand flips to true.
    let _headless =
        connect_and_register_with_mode(&sock_path, "fuigo-headless", ClientMode::Headless).await;
    tokio::time::timeout(Duration::from_secs(5), relay_demand_rx.wait_for(|d| *d))
        .await
        .expect("relay demand must flip after headless registration")
        .expect("relay demand channel must stay open");

    handle.cancel.cancel();
}

/// P93: every later headless registration notifies the relay-demand watch again (the value stays `true`), so a leader
/// that refused a relay nobody had opted in to decides again when the next headless client attaches. A stdio
/// registration still does not.
#[tokio::test]
async fn p93_every_headless_registration_signals_relay_demand() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("relay-demand-p93.sock");
    let handle = spawn_leader_server(sock_path.clone()).await.unwrap();
    let mut relay_demand_rx = handle.relay_demand_rx.clone();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let _first =
        connect_and_register_with_mode(&sock_path, "fuigo-headless-1", ClientMode::Headless).await;
    tokio::time::timeout(Duration::from_secs(5), relay_demand_rx.wait_for(|d| *d))
        .await
        .expect("the first headless registration signals demand")
        .expect("relay demand channel must stay open");
    let _stdio = connect_and_register_with_mode(&sock_path, "fuigo-tui", ClientMode::Stdio).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !relay_demand_rx.has_changed().expect("open"),
        "a stdio registration must not signal relay demand"
    );
    let _second =
        connect_and_register_with_mode(&sock_path, "fuigo-headless-2", ClientMode::Headless).await;
    tokio::time::timeout(Duration::from_secs(5), relay_demand_rx.changed())
        .await
        .expect("a later headless registration signals demand again")
        .expect("relay demand channel must stay open");
    assert!(*relay_demand_rx.borrow());
    handle.cancel.cancel();
}

#[tokio::test]
async fn client_registration_flow() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, _acp_rx) = setup_test_server(&temp).await;

    let stream = LeaderStream::connect(&sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);

    // Register
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "test".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();

    let response: ServerMessage = read_message(&mut reader).await.unwrap();
    match response {
        ServerMessage::Registered {
            client_id,
            ready,
            leader_protocol_version,
            leader_binary_version,
            leader_capabilities,
        } => {
            assert!(ready);
            assert!(client_id > 0);
            assert_eq!(leader_protocol_version, Some(LEADER_PROTOCOL_VERSION));
            assert_eq!(
                leader_binary_version.as_deref(),
                Some(env!("CARGO_PKG_VERSION"))
            );
            let capabilities = leader_capabilities.expect("leader capabilities metadata");
            assert!(capabilities.control_v1);
            assert_eq!(
                capabilities.runtime_cpu_profile,
                CpuProfileManager::new().runtime_cpu_profile()
            );
        }
        _ => panic!("Expected Registered response"),
    }

    cancel.cancel();
}

#[tokio::test]
async fn control_requests_bypass_acp_routing() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("test.sock");

    let mut handle = spawn_leader_server(sock_path.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let stream = LeaderStream::connect(&sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);

    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "test".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();

    write_message(
        &mut writer,
        &ClientMessage::Control {
            request_id: "status-1".into(),
            command: ControlCommand::CpuProfileStatus,
        },
    )
    .await
    .unwrap();

    let response: ServerMessage = read_message(&mut reader).await.unwrap();
    assert!(matches!(
        response,
        ServerMessage::ControlResult {
            request_id,
            result: Ok(ControlPayload::CpuProfileStatus {
                active: false,
                stopping: false,
                started_at: None,
                svg_path: None,
                frequency_hz: None,
            }),
        } if request_id == "status-1"
    ));

    assert!(
        tokio::time::timeout(Duration::from_millis(100), handle.acp_rx.recv())
            .await
            .is_err()
    );

    handle.cancel.cancel();
}

/// A profiler engine whose `stop` blocks until the test releases it, so "the
/// stop is still in flight" is a state the test holds open rather than a race
/// against how long pprof takes to symbolize a large test binary.
#[derive(Debug)]
struct GatedProfilerEngine {
    entered_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release_rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    output: PathBuf,
}

impl crate::cpu_profile::ProfilerEngine for GatedProfilerEngine {
    fn stop(self: Box<Self>) -> Result<(), ControlError> {
        if let Some(tx) = self.entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let release = self
            .release_rx
            .lock()
            .unwrap()
            .take()
            .expect("release receiver");
        release.recv().expect("release signal");
        std::fs::write(&self.output, "main;work 1\n").unwrap();
        Ok(())
    }
}

/// Shutdown must not finish while a stop that started before it is still
/// writing the profile, and must finish once that stop completes.
///
/// The previous version drove a real pprof profiler and only bounded the
/// shutdown wait by a 5 s timer: under a loaded full-workspace run the real
/// `report().build()` (symbolizing a ~1 GB test binary while thousands of
/// tests run) outlived the timer. It also never checked that shutdown had
/// actually waited — returning immediately would have passed.
#[tokio::test]
async fn shutdown_waits_for_in_flight_cpu_profile_stop() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("test.sock");
    let output_path = temp.path().join("shutdown-runtime-profile.folded");
    let control_state = default_test_control_state(&sock_path);

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let stop_handle = {
        let mut manager = control_state.cpu_profile.lock();
        manager
            .start_with_engine_for_test(
                CpuProfileStartOptions {
                    output: Some(output_path.clone()),
                    frequency_hz: Some(200),
                },
                Box::new(GatedProfilerEngine {
                    entered_tx: std::sync::Mutex::new(Some(entered_tx)),
                    release_rx: std::sync::Mutex::new(Some(release_rx)),
                    output: output_path.clone(),
                }),
            )
            .expect("start with gated engine");
        manager.take_stop_handle().unwrap()
    };

    let control_state_for_stop = control_state.clone();
    let in_flight_stop = tokio::spawn(async move {
        let result = tokio::task::spawn_blocking(move || stop_handle.finish())
            .await
            .unwrap()
            .unwrap();
        control_state_for_stop.cpu_profile.lock().complete_stop();
        result
    });
    entered_rx
        .await
        .expect("the in-flight stop reached the engine");

    let control_state_for_shutdown = control_state.clone();
    let mut shutdown_wait = tokio::spawn(async move {
        finalize_cpu_profile_on_shutdown(control_state_for_shutdown).await;
    });

    // While the stop is held open, shutdown must still be waiting. Ten
    // scheduler turns plus a short sleep give a shutdown that does not wait
    // every chance to finish; one that does wait cannot finish at all.
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !shutdown_wait.is_finished(),
        "shutdown returned while a CPU profile stop was still in flight"
    );
    assert!(matches!(
        control_state.cpu_profile.lock().status(),
        CpuProfileStatus::Stopping { .. }
    ));

    release_tx.send(()).unwrap();
    // Hang guards only: nothing below is timing-sensitive once released.
    let stop_result = tokio::time::timeout(Duration::from_secs(60), in_flight_stop)
        .await
        .expect("in-flight stop should complete")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(60), &mut shutdown_wait)
        .await
        .expect("shutdown wait should complete once the stop finishes")
        .unwrap();

    assert_eq!(stop_result.svg_path, output_path);
    assert!(output_path.exists());
    assert!(matches!(
        control_state.cpu_profile.lock().status(),
        CpuProfileStatus::Inactive
    ));
}

#[tokio::test]
async fn runtime_profile_reports_unsupported_build_end_to_end() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("leader-unsupported.sock");
    let handle = spawn_leader_server(sock_path.clone()).await.unwrap();
    {
        let mut manager = handle.control_state.cpu_profile.lock();
        manager.force_unsupported_for_test();
    }
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = super::super::client::LeaderClient::connect(
        sock_path,
        "client",
        ClientMode::Stdio,
        ClientCapabilities::default(),
    )
    .await
    .unwrap();

    let runtime_cpu_profile = client
        .registration()
        .leader_capabilities
        .as_ref()
        .is_some_and(|capabilities| capabilities.runtime_cpu_profile);
    assert!(
        !runtime_cpu_profile,
        "unsupported stub server must report runtime_cpu_profile=false"
    );

    let status = client
        .send_control(ControlCommand::CpuProfileStatus)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        status,
        ControlPayload::CpuProfileStatus {
            active: false,
            stopping: false,
            started_at: None,
            svg_path: None,
            frequency_hz: None,
        }
    ));

    let start_err = client
        .send_control(ControlCommand::StartCpuProfile {
            output: None,
            frequency_hz: None,
        })
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        start_err.code,
        crate::cpu_profile::ControlErrorCode::RuntimeProfilingUnsupported
    );

    let stop_err = client
        .send_control(ControlCommand::StopCpuProfile)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        stop_err.code,
        crate::cpu_profile::ControlErrorCode::ProfileNotActive
    );

    client.cancel();
    handle.cancel.cancel();
}

#[tokio::test]
async fn ping_pong() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, _acp_rx) = setup_test_server(&temp).await;

    let stream = LeaderStream::connect(&sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);

    // Register first
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "test".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();

    // Ping
    write_message(&mut writer, &ClientMessage::Ping { xpeer_v1: false })
        .await
        .unwrap();

    let response: ServerMessage = read_message(&mut reader).await.unwrap();
    assert!(matches!(response, ServerMessage::Pong));

    cancel.cancel();
}

#[tokio::test]
async fn acp_message_forwarding() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, mut acp_rx) = setup_test_server(&temp).await;

    let stream = LeaderStream::connect(&sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);

    // Register
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "test".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();

    // Send ACP message
    let payload = r#"{"jsonrpc":"2.0","method":"test"}"#;
    write_message(
        &mut writer,
        &ClientMessage::Acp {
            payload: payload.into(),
        },
    )
    .await
    .unwrap();

    // Verify it was forwarded
    let received = acp_rx.recv().await.unwrap();
    assert_eq!(received, payload);

    cancel.cancel();
}

#[tokio::test]
async fn initialize_gets_client_identifier_injected() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, mut acp_rx) = setup_test_server(&temp).await;

    let stream = LeaderStream::connect(&sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);

    // Register with client_type "fuigo-tui"
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "fuigo-tui".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();

    // Send initialize without clientIdentifier
    let payload =
        r#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{"protocolVersion":"0.1"}}"#;
    write_message(
        &mut writer,
        &ClientMessage::Acp {
            payload: payload.into(),
        },
    )
    .await
    .unwrap();

    // Verify the forwarded message has clientIdentifier injected
    let received = acp_rx.recv().await.unwrap();
    let json: serde_json::Value = serde_json::from_str(&received).unwrap();
    assert_eq!(
        json["params"]["_meta"]["clientIdentifier"], "fuigo-tui",
        "Leader should inject clientIdentifier from IPC registration"
    );
    // Injection leaves the rest of the message intact (the id is now namespaced)
    assert_eq!(json["method"], "initialize");

    cancel.cancel();
}

#[tokio::test]
async fn initialize_preserves_existing_client_identifier() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, mut acp_rx) = setup_test_server(&temp).await;

    let stream = LeaderStream::connect(&sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);

    // Register with client_type "fuigo-tui"
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "fuigo-tui".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();

    // Send initialize WITH clientIdentifier already set
    let payload = r#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{"protocolVersion":"0.1","_meta":{"clientIdentifier":"fuigo-web"}}}"#;
    write_message(
        &mut writer,
        &ClientMessage::Acp {
            payload: payload.into(),
        },
    )
    .await
    .unwrap();

    // Verify the forwarded message kept the original clientIdentifier
    let received = acp_rx.recv().await.unwrap();
    let json: serde_json::Value = serde_json::from_str(&received).unwrap();
    assert_eq!(
        json["params"]["_meta"]["clientIdentifier"], "fuigo-web",
        "Leader should not override existing clientIdentifier"
    );

    cancel.cancel();
}

#[test]
fn rewrite_request_id_rewrites_requests() {
    // JSON-RPC Request: has "method" and "id", so it is rewritten
    let mut json = pv(r#"{"jsonrpc":"2.0","method":"test","id":42,"params":{}}"#);
    let client_id = ClientId(123);
    let (namespaced_id, original_id) = rewrite_request_id(&mut json, client_id).unwrap();

    assert_eq!(original_id, serde_json::json!(42));
    assert_eq!(namespaced_id, "123|42");
    assert_eq!(json["id"], "123|42");
    assert_eq!(json["method"], "test");
}

#[test]
fn is_session_attach_request_detects_load_and_resume() {
    assert!(is_session_attach_request(&pv(
        r#"{"jsonrpc":"2.0","id":1,"method":"session/load","params":{"sessionId":"s1","cwd":"/tmp"}}"#
    )));
    // Resume attaches too, so it needs the same live buffering and the replay of a pending modal on the response
    assert!(is_session_attach_request(&pv(
        r#"{"jsonrpc":"2.0","id":1,"method":"session/resume","params":{"sessionId":"s1","cwd":"/tmp"}}"#
    )));
    assert!(!is_session_attach_request(&pv(
        r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}"#
    )));
    assert!(!is_session_attach_request(&pv(
        r#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s1"}}"#
    )));
    // A response (no "method") is not a request.
    assert!(!is_session_attach_request(&pv(
        r#"{"jsonrpc":"2.0","id":1,"result":{}}"#
    )));
}

#[test]
fn is_scheduled_task_inject_prompt_detects_only_inject() {
    assert!(is_scheduled_task_inject_prompt(&pv(
        r#"{"method":"fuigo/scheduled_task_inject_prompt","params":{"sessionId":"s1","taskId":"t1","prompt":"echo hi"}}"#
    )));
    // Gateway-wrapped form (the actual wire shape): `_`-prefixed top-level method with the real method and params nested under `params`
    assert!(is_scheduled_task_inject_prompt(&pv(
        r#"{"method":"_fuigo/scheduled_task_inject_prompt","params":{"method":"fuigo/scheduled_task_inject_prompt","params":{"sessionId":"s1","taskId":"t1","prompt":"echo hi"}}}"#
    )));
    // The sibling informational notification is NOT driver-routed (it fans out so every dashboard updates its tasks pane)
    assert!(!is_scheduled_task_inject_prompt(&pv(
        r#"{"method":"fuigo/scheduled_task_fired","params":{"sessionId":"s1"}}"#
    )));
    assert!(!is_scheduled_task_inject_prompt(&pv(
        r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1"}}"#
    )));
}

#[test]
fn is_interaction_request_detects_only_interaction_methods() {
    for m in [
        "session/request_permission",
        "fuigo/ask_user_question",
        "fuigo/exit_plan_mode",
        "fuigo/mcp/elicit",
    ] {
        let payload = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{m}","params":{{}}}}"#);
        assert!(
            is_interaction_request(&pv(&payload)),
            "{m} (direct) must be an interaction"
        );
    }
    // Gateway-wrapped ext methods (the actual wire shape for ask_user_question / exit_plan_mode): `_`-prefixed top-level method, real method nested
    for m in [
        "fuigo/ask_user_question",
        "fuigo/exit_plan_mode",
        "fuigo/mcp/elicit",
    ] {
        let payload = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"_{m}","params":{{"method":"{m}","params":{{}}}}}}"#
        );
        assert!(
            is_interaction_request(&pv(&payload)),
            "wrapped {m} must be an interaction"
        );
    }
    // A regular reverse-request is NOT a shared interaction (driver-only).
    assert!(!is_interaction_request(&pv(
        r#"{"jsonrpc":"2.0","id":1,"method":"fs/read_text_file","params":{}}"#
    )));
    // `is_interaction_request` keys only on method; the caller gates on `is_reverse_request` (id present) before treating it as a shared modal
    assert!(!is_interaction_request(&pv(
        r#"{"jsonrpc":"2.0","method":"fuigo/sessions/changed","params":{}}"#
    )));
}

#[test]
fn extract_interaction_tool_call_id_handles_direct_and_nested() {
    // ext-methods carry it directly under params.
    assert_eq!(
        extract_interaction_tool_call_id(&pv(
            r#"{"id":1,"method":"fuigo/ask_user_question","params":{"sessionId":"s","toolCallId":"tc-q"}}"#
        ))
        .as_deref(),
        Some("tc-q")
    );
    // request_permission nests it under params.toolCall.
    assert_eq!(
        extract_interaction_tool_call_id(&pv(
            r#"{"id":1,"method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"tc-p"}}}"#
        ))
        .as_deref(),
        Some("tc-p")
    );
    // Gateway-wrapped ask_user_question: real toolCallId lives at params.params.toolCallId
    assert_eq!(
        extract_interaction_tool_call_id(&pv(
            r#"{"id":1,"method":"_fuigo/ask_user_question","params":{"method":"fuigo/ask_user_question","params":{"sessionId":"s","toolCallId":"tc-w"}}}"#
        ))
        .as_deref(),
        Some("tc-w")
    );
    assert_eq!(
        extract_interaction_tool_call_id(&pv(r#"{"params":{}}"#)),
        None
    );
}

#[test]
fn extract_interaction_resolved_tool_call_id_matches_only_resolved() {
    assert_eq!(
        extract_interaction_resolved_tool_call_id(&pv(
            r#"{"method":"fuigo/session_notification","params":{"sessionId":"s","update":{"sessionUpdate":"interaction_resolved","tool_call_id":"tc-r"}}}"#
        ))
        .as_deref(),
        Some("tc-r")
    );
    // Gateway-wrapped form (the actual wire shape).
    assert_eq!(
        extract_interaction_resolved_tool_call_id(&pv(
            r#"{"method":"_fuigo/session_notification","params":{"method":"fuigo/session_notification","params":{"sessionId":"s","update":{"sessionUpdate":"interaction_resolved","tool_call_id":"tc-rw"}}}}"#
        ))
        .as_deref(),
        Some("tc-rw")
    );
    // A different session update is not a resolution.
    assert_eq!(
        extract_interaction_resolved_tool_call_id(&pv(
            r#"{"method":"fuigo/session_notification","params":{"sessionId":"s","update":{"sessionUpdate":"pending_interaction","tool_call_id":"tc-r","kind":"permission"}}}"#
        )),
        None
    );
}

#[test]
fn session_load_request_id_matches_response_id_for_buffer_flush() {
    // The live-buffer flush keys on the namespaced load-request id and matches it against the raw id echoed on the load response
    // Pin that invariant: the id stored at request time equals the id seen at response time, and parse_response_id still recovers the client and id
    let mut req = pv(
        r#"{"jsonrpc":"2.0","id":7,"method":"session/load","params":{"sessionId":"sess-x","cwd":"/tmp"}}"#,
    );
    assert!(is_session_attach_request(&req));
    assert_eq!(extract_session_id(&req).as_deref(), Some("sess-x"));

    let client = ClientId(3);
    let (stored_ns_id, _orig) = rewrite_request_id(&mut req, client).unwrap();
    assert_eq!(stored_ns_id, "3|7");
    // The rewritten payload carries exactly the namespaced id the loop stores.
    assert_eq!(req["id"], stored_ns_id.as_str());

    // The agent echoes the namespaced id verbatim on the response
    // `parse_response_id` recovers (client, namespaced id) and restores the original id in place
    let mut response = pv(&format!(
        r#"{{"jsonrpc":"2.0","id":"{stored_ns_id}","result":{{"models":[]}}}}"#
    ));
    let (parsed_client, raw_response_id) = parse_response_id(&mut response).unwrap();
    assert_eq!(parsed_client, client);
    assert_eq!(raw_response_id, stored_ns_id);
    assert_eq!(response["id"], serde_json::json!(7));
}

#[test]
fn live_buffer_holds_during_load_and_flushes_in_order() {
    // Mirrors the request/intercept/flush/disconnect bookkeeping the leader loop performs on `pending_load_by_req` and `load_live_buffer`
    let client = ClientId(5);
    let sid = "sess-y".to_string();
    let mut pending_load_by_req: HashMap<String, (ClientId, String)> = HashMap::new();
    let mut load_live_buffer: HashMap<(ClientId, String), Vec<BufferedLive>> = HashMap::new();

    // Request path: register the pending load and an empty buffer
    pending_load_by_req.insert("5|1".to_string(), (client, sid.clone()));
    load_live_buffer.entry((client, sid.clone())).or_default();

    // Intercept path: live broadcasts during the load are buffered in order.
    for p in ["e1", "e2", "e3"] {
        if let Some(buf) = load_live_buffer.get_mut(&(client, sid.clone())) {
            buf.push((Arc::from(p), None));
        }
    }
    assert_eq!(
        load_live_buffer
            .get(&(client, sid.clone()))
            .unwrap()
            .iter()
            .map(|(p, _)| p.as_ref())
            .collect::<Vec<_>>(),
        ["e1", "e2", "e3"]
    );

    // Flush path: a matching response id flushes (in order) and clears state
    let flushed = pending_load_by_req
        .remove("5|1")
        .and_then(|(c, s)| load_live_buffer.remove(&(c, s)))
        .unwrap();
    assert_eq!(
        flushed.iter().map(|(p, _)| p.as_ref()).collect::<Vec<_>>(),
        ["e1", "e2", "e3"]
    );
    assert!(pending_load_by_req.is_empty());
    assert!(load_live_buffer.is_empty());

    // A non-matching response id leaves state untouched (no false flush).
    pending_load_by_req.insert("5|2".to_string(), (client, sid.clone()));
    load_live_buffer.entry((client, sid.clone())).or_default();
    assert!(pending_load_by_req.remove("9|9").is_none());
    assert!(load_live_buffer.contains_key(&(client, sid.clone())));

    // Disconnect path: the gone client's state is dropped.
    pending_load_by_req.retain(|_, (c, _)| *c != client);
    load_live_buffer.retain(|(c, _), _| *c != client);
    assert!(pending_load_by_req.is_empty());
    assert!(load_live_buffer.is_empty());
}

/// An `agent_message_chunk` `session/update` carrying `eventId` at `params._meta.eventId` (the live-broadcast wire shape).
fn live_chunk(sid: &str, seq: u64) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"{sid}","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"x"}}}},"_meta":{{"eventId":"{sid}-{seq}"}}}}}}"#
    )
}

#[test]
fn event_seq_of_parses_acp_and_ext_and_handles_missing() {
    // ACP session/update: eventId at params._meta.eventId
    // The session id itself contains '-', so the suffix parse must split on the LAST '-'
    let acp = pv(r#"{"params":{"sessionId":"019e-aa","_meta":{"eventId":"019e-aa-42"}}}"#);
    assert_eq!(event_seq_of(&acp), Some(42));
    // ExtNotification (Ferrox Labs): nested under params.params._meta.eventId.
    let ext = pv(
        r#"{"params":{"method":"fuigo/session/update","params":{"sessionId":"019e-aa","_meta":{"eventId":"019e-aa-7"}}}}"#,
    );
    assert_eq!(event_seq_of(&ext), Some(7));
    // No eventId (Ferrox Labs one-shot / older shell) yields None, so dedup cannot drop the event
    let none = pv(r#"{"params":{"sessionId":"019e-aa","_meta":{}}}"#);
    assert_eq!(event_seq_of(&none), None);
}

/// Regression: on a mid-turn attach, the in-flight turn streams and persists between subscribe and gate close.
/// Its chunks are therefore BOTH buffered live for the loading client AND read back by replay (same eventId).
/// The post-load flush must drop the buffered copies replay already delivered (`event_seq <= replay max`) and forward only the newer tail.
/// Each event then reaches the client exactly once.
#[test]
fn buffer_flush_drops_replay_overlap_by_event_seq() {
    let client = ClientId(5);
    let sid = "sess-z".to_string();
    let mut load_live_buffer: HashMap<(ClientId, String), Vec<BufferedLive>> = HashMap::new();
    let mut load_replay_max_seq: HashMap<(ClientId, String), u64> = HashMap::new();

    // Unicast replay path records the max seq delivered to this client (7..=21).
    for seq in 7..=21u64 {
        let json = pv(&live_chunk(&sid, seq));
        if let Some(s) = extract_session_id(&json)
            && let Some(n) = event_seq_of(&json)
        {
            let e = load_replay_max_seq.entry((client, s)).or_insert(0);
            *e = (*e).max(n);
        }
    }
    assert_eq!(load_replay_max_seq.get(&(client, sid.clone())), Some(&21));

    // Buffered-live holds the overlap (7..=21) AND the genuine tail (22,23).
    // Mirrors the production intercept: the seq is computed at buffer time (from the already-parsed message) and stored alongside the payload
    let buf = load_live_buffer.entry((client, sid.clone())).or_default();
    for seq in 7..=23u64 {
        let payload = live_chunk(&sid, seq);
        let event_seq = event_seq_of(&pv(&payload));
        buf.push((payload.into(), event_seq));
    }

    // Flush filter (mirrors the leader loop): drop seq <= cutoff, keep rest.
    let cutoff: Option<u64> = load_replay_max_seq.remove(&(client, sid.clone()));
    let buffered = load_live_buffer.remove(&(client, sid.clone())).unwrap();
    // Mirror the production for-loop: drop the overlap, forward the rest, using only the stored seq (the flush never re-parses payloads)
    let mut forwarded: Vec<u64> = Vec::new();
    for (_, buffered_seq) in &buffered {
        if let Some(c) = cutoff
            && buffered_seq.is_some_and(|s| s <= c)
        {
            continue;
        }
        if let Some(s) = buffered_seq {
            forwarded.push(*s);
        }
    }
    assert_eq!(
        forwarded,
        vec![22, 23],
        "only the post-replay tail is forwarded (overlap 7..=21 dropped)"
    );
}

/// Edge case: a fresh process's very first event has `event_seq == 0`.
/// The cutoff must be an `Option` (not a `> 0` sentinel), so a genuine max of 0 still drops the buffered-live seq-0 duplicate.
#[test]
fn buffer_flush_drops_replay_overlap_at_seq_zero() {
    let client = ClientId(5);
    let sid = "sess-0".to_string();
    let mut load_live_buffer: HashMap<(ClientId, String), Vec<BufferedLive>> = HashMap::new();
    let mut load_replay_max_seq: HashMap<(ClientId, String), u64> = HashMap::new();

    // Replay delivered exactly one event: seq 0.
    let json = pv(&live_chunk(&sid, 0));
    if let Some(s) = extract_session_id(&json)
        && let Some(n) = event_seq_of(&json)
    {
        let e = load_replay_max_seq.entry((client, s)).or_insert(0);
        *e = (*e).max(n);
    }
    assert_eq!(load_replay_max_seq.get(&(client, sid.clone())), Some(&0));

    // Buffered-live holds the seq-0 duplicate and the genuine tail (seq 1)
    let buf = load_live_buffer.entry((client, sid.clone())).or_default();
    for seq in [0u64, 1] {
        let payload = live_chunk(&sid, seq);
        let event_seq = event_seq_of(&pv(&payload));
        buf.push((payload.into(), event_seq));
    }

    let cutoff: Option<u64> = load_replay_max_seq.remove(&(client, sid.clone()));
    assert_eq!(
        cutoff,
        Some(0),
        "a genuine cutoff of 0 must be Some(0), not absent"
    );
    let buffered = load_live_buffer.remove(&(client, sid.clone())).unwrap();
    // Mirror the production for-loop: drop the overlap, forward the rest, using only the stored seq (the flush never re-parses payloads)
    let mut forwarded: Vec<u64> = Vec::new();
    for (_, buffered_seq) in &buffered {
        if let Some(c) = cutoff
            && buffered_seq.is_some_and(|s| s <= c)
        {
            continue;
        }
        if let Some(s) = buffered_seq {
            forwarded.push(*s);
        }
    }
    assert_eq!(
        forwarded,
        vec![1],
        "seq-0 duplicate dropped, seq-1 tail forwarded (Option cutoff, not > 0)"
    );
}

#[test]
fn rewrite_request_id_skips_responses_with_result() {
    // JSON-RPC Response (success): has "result" and "id", no "method", so it is NOT rewritten
    let mut json = pv(r#"{"jsonrpc":"2.0","result":{"content":"hello"},"id":42}"#);
    let before = json.clone();
    assert!(rewrite_request_id(&mut json, ClientId(123)).is_none());
    assert_eq!(json, before, "payload unchanged");
}

#[test]
fn rewrite_request_id_skips_responses_with_error() {
    // JSON-RPC Response (error): has "error" and "id", no "method", so it is NOT rewritten
    let mut json = pv(r#"{"jsonrpc":"2.0","error":{"code":-32600,"message":"Invalid"},"id":5}"#);
    let before = json.clone();
    assert!(rewrite_request_id(&mut json, ClientId(123)).is_none());
    assert_eq!(json, before, "payload unchanged");
}

#[test]
fn rewrite_request_id_handles_notifications() {
    // JSON-RPC Notification: has "method" but no "id", so nothing to rewrite
    let mut json = pv(r#"{"jsonrpc":"2.0","method":"session/update","params":{}}"#);
    let before = json.clone();
    assert!(rewrite_request_id(&mut json, ClientId(123)).is_none());
    assert_eq!(json, before, "payload unchanged");
    assert!(json.get("id").is_none());
}

#[test]
fn rewrite_request_id_handles_string_ids() {
    // JSON-RPC Request with string id
    let mut json = pv(r#"{"jsonrpc":"2.0","method":"test","id":"abc-123"}"#);
    let (namespaced_id, original_id) = rewrite_request_id(&mut json, ClientId(456)).unwrap();

    assert_eq!(original_id, serde_json::json!("abc-123"));
    // String IDs get JSON-serialized with quotes: "abc-123" becomes "\"abc-123\""
    assert_eq!(namespaced_id, "456|\"abc-123\"");
    assert_eq!(json["id"], "456|\"abc-123\"");
}

#[test]
fn inject_capabilities_adds_yolo_mode_to_session_new() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp"}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities {
        yolo_mode: true,
        default_model: None,
        ..Default::default()
    };

    let mut json = pv(&payload);
    assert!(inject_session_request_context(
        &mut json,
        &caps,
        "",
        ClientId(1)
    ));

    assert_eq!(json["params"]["_meta"]["yoloMode"], true);
}

/// Leader capabilities.auto_mode seeds `_meta.autoMode` on session/new (the real ConnectFlags.default_auto_mode entry path).
#[test]
fn inject_capabilities_adds_auto_mode_to_session_new() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp"}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities {
        auto_mode: true,
        yolo_mode: false,
        default_model: None,
        ..Default::default()
    };

    let mut json = pv(&payload);
    assert!(inject_session_request_context(
        &mut json,
        &caps,
        "",
        ClientId(1)
    ));
    assert_eq!(json["params"]["_meta"]["autoMode"], true);
    assert!(json["params"]["_meta"].get("yoloMode").is_none());
}

/// session/load also receives autoMode (reconnect path).
#[test]
fn inject_capabilities_adds_auto_mode_to_session_load() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"sessionId":"sess-1"}}}}"#,
        AGENT_METHOD_NAMES.session_load
    );
    let caps = ClientCapabilities {
        auto_mode: true,
        yolo_mode: false,
        ..Default::default()
    };
    let mut json = pv(&payload);
    assert!(inject_session_request_context(
        &mut json,
        &caps,
        "fuigo-tui",
        ClientId(1)
    ));
    assert_eq!(json["params"]["_meta"]["autoMode"], true);
}

#[test]
fn inject_capabilities_adds_auto_mode_to_session_resume() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"sessionId":"sess-1"}}}}"#,
        AGENT_METHOD_NAMES.session_resume
    );
    let caps = ClientCapabilities {
        auto_mode: true,
        yolo_mode: false,
        ..Default::default()
    };
    let mut json = pv(&payload);
    assert!(inject_session_request_context(
        &mut json,
        &caps,
        "fuigo-tui",
        ClientId(1)
    ));
    assert_eq!(json["params"]["_meta"]["autoMode"], true);
}

/// Yolo suppresses autoMode injection even when auto_mode capability is set.
#[test]
fn inject_capabilities_yolo_suppresses_auto_mode() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp"}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities {
        auto_mode: true,
        yolo_mode: true,
        ..Default::default()
    };
    let mut json = pv(&payload);
    assert!(inject_session_request_context(
        &mut json,
        &caps,
        "",
        ClientId(1)
    ));
    assert_eq!(json["params"]["_meta"]["yoloMode"], true);
    assert!(
        json["params"]["_meta"].get("autoMode").is_none(),
        "yolo must not also inject autoMode"
    );
}

#[test]
fn inject_capabilities_preserves_explicit_auto_over_stale_yolo() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp","_meta":{{"yoloMode":false,"autoMode":true}}}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities {
        auto_mode: false,
        yolo_mode: true,
        ..Default::default()
    };
    let mut json = pv(&payload);

    assert!(inject_session_request_context(
        &mut json,
        &caps,
        "fuigo-tui",
        ClientId(1)
    ));
    assert_eq!(json["params"]["_meta"]["yoloMode"], false);
    assert_eq!(json["params"]["_meta"]["autoMode"], true);
}

#[test]
fn inject_capabilities_skips_non_session_new() {
    let mut json = pv(r#"{"jsonrpc":"2.0","method":"other/method","id":1,"params":{}}"#);
    let caps = ClientCapabilities {
        yolo_mode: true,
        default_model: None,
        ..Default::default()
    };

    assert!(!inject_session_request_context(
        &mut json,
        &caps,
        "",
        ClientId(1)
    ));
    assert!(json["params"].get("_meta").is_none());
}

#[test]
fn inject_capabilities_skips_when_yolo_mode_false() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp"}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities {
        yolo_mode: false,
        default_model: None,
        ..Default::default()
    };

    let mut json = pv(&payload);
    let before = json.clone();
    assert!(!inject_session_request_context(
        &mut json,
        &caps,
        "",
        ClientId(1)
    ));
    assert_eq!(json, before);
}

#[test]
fn inject_capabilities_adds_status_line_when_it_is_the_only_capability() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp"}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities {
        status_line: true,
        ..Default::default()
    };

    let mut json = pv(&payload);
    assert!(inject_session_request_context(
        &mut json,
        &caps,
        "",
        ClientId(1)
    ));
    assert_eq!(
        json["params"]["_meta"][fuigo_status_line::CLIENT_STATUS_LINE_META],
        true,
        "a status-line client that states nothing else must still get its own capability, \
         not the process-wide initialize one"
    );
}

#[test]
fn inject_capabilities_omits_user_message_echo_when_false() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp"}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities {
        yolo_mode: true,
        user_message_echo: false,
        ..Default::default()
    };

    let mut json = pv(&payload);
    assert!(inject_session_request_context(
        &mut json,
        &caps,
        "",
        ClientId(1)
    ));
    assert!(
        json["params"]["_meta"]
            .get(crate::session::CLIENT_USER_MESSAGE_ECHO_META)
            .is_none(),
        "fuigo agent (echo false) must not inject clientUserMessageEcho=false over initialize"
    );
}

#[test]
fn inject_capabilities_adds_user_message_echo_when_it_is_the_only_capability() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp"}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities {
        user_message_echo: true,
        ..Default::default()
    };

    let mut json = pv(&payload);
    assert!(inject_session_request_context(
        &mut json,
        &caps,
        "",
        ClientId(1)
    ));
    assert_eq!(
        json["params"]["_meta"][crate::session::CLIENT_USER_MESSAGE_ECHO_META],
        true,
        "a pager that states nothing else must still get live user-message echo, \
         not the process-wide initialize default"
    );
}

/// A Ghostty pager and an IDE on one leader session. The session saves previews while the pager is on
/// it, whichever attached last; an IDE alone does not ask for them. (No client is ever sent a path: the tool output
/// carries none, see fuigo-tools `assert_no_path_in`.)
#[test]
fn a_session_saves_previews_while_any_client_on_it_draws_them() {
    let key = crate::session::notifications::CLIENT_INLINE_IMAGE_PREVIEWS_META;
    let ghostty = ClientCapabilities {
        inline_image_previews: true,
        ..Default::default()
    };
    let ide = ClientCapabilities::default();
    let injected = |caps: &ClientCapabilities, others_draw: bool| {
        let payload = format!(
            r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp","sessionId":"s1"}}}}"#,
            AGENT_METHOD_NAMES.session_load
        );
        let mut json = pv(&payload);
        inject_session_request_context(
            &mut json,
            &session_request_caps(caps, others_draw),
            "",
            ClientId(1),
        );
        json["params"]["_meta"].get(key).cloned()
    };
    assert_eq!(injected(&ghostty, false), Some(serde_json::json!(true)));
    assert_eq!(
        injected(&ide, true),
        Some(serde_json::json!(true)),
        "an IDE attaching after the pager keeps the pager's thumbnails"
    );
    assert_eq!(injected(&ghostty, true), Some(serde_json::json!(true)));
    assert_eq!(injected(&ide, false), None, "an IDE alone saves nothing");
}

/// R-449 review: the predicate the select loop stamps session requests with, and the
/// disconnect clear uses: another subscriber that draws counts; `me`, a subscriber that does not draw, and a session
/// with no subscribers do not.
#[test]
fn others_draw_previews_counts_only_other_drawing_subscribers() {
    let (me, ghostty, ide) = (ClientId(1), ClientId(2), ClientId(3));
    let draws = |c: ClientId| c == me || c == ghostty;
    let subs = |ids: &[ClientId]| ids.iter().copied().collect::<HashSet<_>>();
    assert!(others_draw_previews(
        Some(&subs(&[me, ghostty, ide])),
        me,
        draws
    ));
    assert!(
        !others_draw_previews(Some(&subs(&[me, ide])), me, draws),
        "me does not count"
    );
    assert!(!others_draw_previews(Some(&subs(&[ide])), ide, draws));
    assert!(!others_draw_previews(None, me, draws));
}

/// R-449 review, through a live leader: an IDE that attaches after a Ghostty pager is stamped to
/// keep saving previews; when a drawing client leaves while another drawing client stays, nothing changes; when the
/// last drawing client leaves an IDE behind, the agent is told the session stops saving them.
#[tokio::test]
async fn the_last_drawing_client_leaving_stops_the_sessions_previews() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("test.sock");
    let (acp_tx, mut acp_rx) = mpsc::unbounded_channel();
    let (_response_tx, response_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let control_state = default_test_control_state(&sock_path);
    let sock_clone = sock_path.clone();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        let _ = run_leader_server(
            sock_clone,
            acp_tx,
            response_rx,
            cancel_clone,
            true,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
            AgentActivity::default(),
            watch::channel(true).1,
            watch::channel(false).0,
            watch::channel(super::super::protocol::ShutdownReason::Manual).0,
            None,
            control_state,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut next_method = async |method: &str| loop {
        let line = tokio::time::timeout(Duration::from_secs(5), acp_rx.recv())
            .await
            .expect("the agent should be told")
            .expect("channel should not be closed");
        let json: serde_json::Value = serde_json::from_str(&line).expect("valid JSON");
        if json["method"].as_str().map(|m| m.trim_start_matches('_')) == Some(method) {
            return json;
        }
    };
    let key = crate::session::notifications::CLIENT_INLINE_IMAGE_PREVIEWS_META;
    let load = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":2,"params":{{"cwd":"/tmp","sessionId":"s1","mcpServers":[]}}}}"#,
        AGENT_METHOD_NAMES.session_load
    );
    let init = r#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{"protocolVersion":1}}"#;
    let attach = async |draws: bool| {
        let stream = LeaderStream::connect(&sock_path).await.unwrap();
        let (mut reader, mut writer) = tokio::io::split(stream);
        write_message(
            &mut writer,
            &ClientMessage::Register {
                client_type: "test-client".into(),
                mode: ClientMode::Stdio,
                capabilities: ClientCapabilities {
                    inline_image_previews: draws,
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
        let _: ServerMessage = read_message(&mut reader).await.unwrap();
        for payload in [init, load.as_str()] {
            write_message(
                &mut writer,
                &ClientMessage::Acp {
                    payload: payload.into(),
                },
            )
            .await
            .unwrap();
        }
        (reader, writer)
    };
    let ghostty = attach(true).await;
    next_method("initialize").await;
    next_method(AGENT_METHOD_NAMES.session_load).await;
    let ide = attach(false).await;
    next_method("initialize").await;
    let stamped = next_method(AGENT_METHOD_NAMES.session_load).await;
    assert_eq!(
        stamped["params"]["_meta"][key], true,
        "an IDE attaching after the pager keeps the pager's thumbnails: {stamped}"
    );
    let second_ghostty = attach(true).await;
    next_method("initialize").await;
    next_method(AGENT_METHOD_NAMES.session_load).await;

    let client_gone = InternalMethod::ClientGone.name();
    for (client, previews_off) in [
        (ghostty, serde_json::json!([])),
        (second_ghostty, serde_json::json!(["s1"])),
        (ide, serde_json::json!([])),
    ] {
        let (reader, mut writer) = client;
        write_message(&mut writer, &ClientMessage::Disconnect)
            .await
            .unwrap();
        drop((reader, writer));
        let gone = next_method(client_gone).await;
        assert_eq!(gone["params"]["previewsOff"], previews_off, "{gone}");
    }
    cancel.cancel();
}

/// A pager that learned only after connecting that it draws MCP thumbnails (Ghostty over SSH) says so with one notice:
/// the leader tells the agent which sessions that client views, and stamps the client's later requests.
#[tokio::test]
async fn a_late_previews_notice_names_the_clients_sessions_to_the_agent() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("test.sock");
    let (acp_tx, mut acp_rx) = mpsc::unbounded_channel();
    let (_response_tx, response_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let control_state = default_test_control_state(&sock_path);
    let sock_clone = sock_path.clone();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        let _ = run_leader_server(
            sock_clone,
            acp_tx,
            response_rx,
            cancel_clone,
            true,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
            AgentActivity::default(),
            watch::channel(true).1,
            watch::channel(false).0,
            watch::channel(super::super::protocol::ShutdownReason::Manual).0,
            None,
            control_state,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut next_method = async |method: &str| loop {
        let line = tokio::time::timeout(Duration::from_secs(5), acp_rx.recv())
            .await
            .expect("the agent should be told")
            .expect("channel should not be closed");
        let json: serde_json::Value = serde_json::from_str(&line).expect("valid JSON");
        if json["method"].as_str().map(|m| m.trim_start_matches('_')) == Some(method) {
            return json;
        }
    };
    let key = crate::session::notifications::CLIENT_INLINE_IMAGE_PREVIEWS_META;
    let stream = LeaderStream::connect(&sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "test-client".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();
    let load = |id: u32| {
        format!(
            r#"{{"jsonrpc":"2.0","method":"{}","id":{id},"params":{{"cwd":"/tmp","sessionId":"s1","mcpServers":[]}}}}"#,
            AGENT_METHOD_NAMES.session_load
        )
    };
    for payload in [
        r#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{"protocolVersion":1}}"#
            .to_owned(),
        load(2),
    ] {
        write_message(&mut writer, &ClientMessage::Acp { payload })
            .await
            .unwrap();
    }
    next_method("initialize").await;
    let first = next_method(AGENT_METHOD_NAMES.session_load).await;
    assert!(
        first["params"]["_meta"][key].is_null(),
        "not drawing at connect: {first}"
    );
    let notice = format!(
        r#"{{"jsonrpc":"2.0","method":"_{}","params":{{}}}}"#,
        crate::session::notifications::INLINE_IMAGE_PREVIEWS_ON_METHOD
    );
    write_message(&mut writer, &ClientMessage::Acp { payload: notice })
        .await
        .unwrap();
    let told = next_method(InternalMethod::PreviewsOn.name()).await;
    assert_eq!(
        told["params"]["sessions"],
        serde_json::json!(["s1"]),
        "{told}"
    );
    write_message(&mut writer, &ClientMessage::Acp { payload: load(3) })
        .await
        .unwrap();
    let stamped = next_method(AGENT_METHOD_NAMES.session_load).await;
    assert_eq!(
        stamped["params"]["_meta"][key], true,
        "later requests are stamped: {stamped}"
    );
    cancel.cancel();
}

/// M1: the notice can arrive while a `session/new` or `session/load` stamped "off" is still with the agent. The agent
/// writes that stamp when it attaches, so the leader tells it again once the request has succeeded.
#[tokio::test]
async fn a_previews_notice_during_an_attach_is_told_again_after_the_response() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("test.sock");
    let (acp_tx, mut acp_rx) = mpsc::unbounded_channel();
    let (response_tx, response_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let control_state = default_test_control_state(&sock_path);
    let sock_clone = sock_path.clone();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        let _ = run_leader_server(
            sock_clone,
            acp_tx,
            response_rx,
            cancel_clone,
            true,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
            AgentActivity::default(),
            watch::channel(true).1,
            watch::channel(false).0,
            watch::channel(super::super::protocol::ShutdownReason::Manual).0,
            None,
            control_state,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut next_method = async |method: &str| loop {
        let line = tokio::time::timeout(Duration::from_secs(5), acp_rx.recv())
            .await
            .expect("the agent should be told")
            .expect("channel should not be closed");
        let json: serde_json::Value = serde_json::from_str(&line).expect("valid JSON");
        if json["method"].as_str().map(|m| m.trim_start_matches('_')) == Some(method) {
            return json;
        }
    };
    for (method, result, session) in [
        (
            AGENT_METHOD_NAMES.session_new,
            serde_json::json!({ "sessionId": "s-new" }),
            "s-new",
        ),
        (
            AGENT_METHOD_NAMES.session_load,
            serde_json::json!({}),
            "s-load",
        ),
    ] {
        // A new client each time: its previews flag is off at the request
        let stream = LeaderStream::connect(&sock_path).await.unwrap();
        let (mut reader, mut writer) = tokio::io::split(stream);
        write_message(
            &mut writer,
            &ClientMessage::Register {
                client_type: "test-client".into(),
                mode: ClientMode::Stdio,
                capabilities: ClientCapabilities::default(),
            },
        )
        .await
        .unwrap();
        let _: ServerMessage = read_message(&mut reader).await.unwrap();
        let params = if method == AGENT_METHOD_NAMES.session_load {
            serde_json::json!({ "cwd": "/tmp", "sessionId": session, "mcpServers": [] })
        } else {
            serde_json::json!({ "cwd": "/tmp", "mcpServers": [] })
        };
        let request =
            serde_json::json!({ "jsonrpc": "2.0", "method": method, "id": 2, "params": params });
        let notice = format!(
            r#"{{"jsonrpc":"2.0","method":"_{}","params":{{}}}}"#,
            crate::session::notifications::INLINE_IMAGE_PREVIEWS_ON_METHOD
        );
        for payload in [
            r#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{"protocolVersion":1}}"#
                .to_owned(),
            request.to_string(),
            notice,
        ] {
            write_message(&mut writer, &ClientMessage::Acp { payload })
                .await
                .unwrap();
        }
        let forwarded = next_method(method).await;
        next_method(InternalMethod::PreviewsOn.name()).await;
        let response =
            serde_json::json!({ "jsonrpc": "2.0", "id": forwarded["id"], "result": result });
        response_tx.send(response.to_string()).unwrap();
        let told = next_method(InternalMethod::PreviewsOn.name()).await;
        assert_eq!(
            told["params"]["sessions"],
            serde_json::json!([session]),
            "{told}"
        );
    }
    cancel.cancel();
}

#[test]
fn inject_capabilities_preserves_existing_meta() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp","_meta":{{"foo":"bar"}}}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities {
        yolo_mode: true,
        default_model: None,
        ..Default::default()
    };

    let mut json = pv(&payload);
    assert!(inject_session_request_context(
        &mut json,
        &caps,
        "",
        ClientId(1)
    ));

    assert_eq!(json["params"]["_meta"]["foo"], "bar");
    assert_eq!(json["params"]["_meta"]["yoloMode"], true);
}

#[test]
fn inject_capabilities_adds_default_model_to_session_new() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp"}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities {
        yolo_mode: false,
        default_model: Some("grok-3-fast".to_string()),
        ..Default::default()
    };

    let mut json = pv(&payload);
    assert!(inject_session_request_context(
        &mut json,
        &caps,
        "",
        ClientId(1)
    ));

    assert_eq!(json["params"]["_meta"]["modelId"], "grok-3-fast");
    assert!(json["params"]["_meta"].get("yoloMode").is_none());
}

#[test]
fn only_the_leader_can_mark_an_injected_default() {
    let key = crate::leader::protocol::LEADER_DEFAULT_MODEL_KEY;
    for named in [false, true] {
        let mut request = serde_json::json!({
            "method": AGENT_METHOD_NAMES.session_new,
            "params": {"_meta": {(key): named}}
        });
        if named {
            request["params"]["_meta"]["modelId"] = "requested".into();
        }
        let caps = ClientCapabilities {
            default_model: Some("default".into()),
            ..Default::default()
        };
        stamp_inbound_client_identity(&mut request, "", ClientId(1));
        inject_session_request_context(&mut request, &caps, "", ClientId(1));
        let meta = &request["params"]["_meta"];
        assert_eq!(meta["modelId"], if named { "requested" } else { "default" });
        assert_eq!(
            meta.get(key).and_then(serde_json::Value::as_bool),
            (!named).then_some(true)
        );
    }
}

#[test]
fn inject_capabilities_adds_both_yolo_and_model() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp"}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities {
        yolo_mode: true,
        default_model: Some("grok-3-fast".to_string()),
        ..Default::default()
    };

    let mut json = pv(&payload);
    assert!(inject_session_request_context(
        &mut json,
        &caps,
        "",
        ClientId(1)
    ));

    assert_eq!(json["params"]["_meta"]["yoloMode"], true);
    assert_eq!(json["params"]["_meta"]["modelId"], "grok-3-fast");
}

#[test]
fn inject_capabilities_does_not_override_existing_model_id() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp","_meta":{{"modelId":"custom-model"}}}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities {
        yolo_mode: false,
        default_model: Some("grok-3-fast".to_string()),
        ..Default::default()
    };

    let mut json = pv(&payload);
    inject_session_request_context(&mut json, &caps, "", ClientId(1));

    assert_eq!(json["params"]["_meta"]["modelId"], "custom-model");
}

#[test]
fn extract_yolo_mode_change_returns_value() {
    let payload =
        r#"{"jsonrpc":"2.0","method":"fuigo/yolo_mode_changed","params":{"yolo_mode":true}}"#;
    assert_eq!(extract_yolo_mode_change(&pv(payload)), Some(true));

    let payload =
        r#"{"jsonrpc":"2.0","method":"fuigo/yolo_mode_changed","params":{"yolo_mode":false}}"#;
    assert_eq!(extract_yolo_mode_change(&pv(payload)), Some(false));
}

#[test]
fn extract_yolo_mode_change_returns_none_for_other_methods() {
    let payload = r#"{"jsonrpc":"2.0","method":"other/method","params":{"yolo_mode":true}}"#;
    assert_eq!(extract_yolo_mode_change(&pv(payload)), None);
}

/// Branch 1: an explicit `auto_mode` flag wins, even over `permission_mode`.
#[test]
fn extract_auto_mode_change_explicit_flag_wins() {
    let payload =
        r#"{"jsonrpc":"2.0","method":"fuigo/yolo_mode_changed","params":{"auto_mode":true}}"#;
    assert_eq!(extract_auto_mode_change(&pv(payload)), Some(true));

    let payload =
        r#"{"jsonrpc":"2.0","method":"fuigo/yolo_mode_changed","params":{"auto_mode":false}}"#;
    assert_eq!(extract_auto_mode_change(&pv(payload)), Some(false));

    // Explicit flag wins even when permission_mode would say otherwise.
    let payload = r#"{"jsonrpc":"2.0","method":"fuigo/yolo_mode_changed","params":{"auto_mode":false,"permission_mode":"auto"}}"#;
    assert_eq!(extract_auto_mode_change(&pv(payload)), Some(false));
}

/// Branch 2: with no explicit flag, derive from `permission_mode`.
#[test]
fn extract_auto_mode_change_derives_from_permission_mode() {
    let payload = r#"{"jsonrpc":"2.0","method":"fuigo/yolo_mode_changed","params":{"permission_mode":"auto"}}"#;
    assert_eq!(extract_auto_mode_change(&pv(payload)), Some(true));

    for mode in ["ask", "always-approve", "default"] {
        let payload = format!(
            r#"{{"jsonrpc":"2.0","method":"fuigo/yolo_mode_changed","params":{{"permission_mode":"{mode}"}}}}"#
        );
        assert_eq!(
            extract_auto_mode_change(&pv(&payload)),
            Some(false),
            "permission_mode={mode} must clear auto"
        );
    }
}

/// Branch 3: None when there's no auto signal.
/// A wrong method, or a bare yolo toggle (no `auto_mode`, no `permission_mode`), must NOT change auto state.
#[test]
fn extract_auto_mode_change_returns_none_when_no_auto_signal() {
    let payload = r#"{"jsonrpc":"2.0","method":"other/method","params":{"auto_mode":true}}"#;
    assert_eq!(extract_auto_mode_change(&pv(payload)), None);

    let payload =
        r#"{"jsonrpc":"2.0","method":"fuigo/yolo_mode_changed","params":{"yolo_mode":true}}"#;
    assert_eq!(extract_auto_mode_change(&pv(payload)), None);
}

#[test]
fn extract_model_id_from_set_model_returns_value() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"sessionId":"sess-123","modelId":"grok-3-fast"}}}}"#,
        AGENT_METHOD_NAMES.session_set_model
    );
    assert_eq!(
        extract_model_id_from_set_model(&pv(&payload)),
        Some("grok-3-fast".to_string())
    );
}

#[test]
fn extract_model_id_from_set_model_handles_snake_case() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"session_id":"sess-123","model_id":"grok-3"}}}}"#,
        AGENT_METHOD_NAMES.session_set_model
    );
    assert_eq!(
        extract_model_id_from_set_model(&pv(&payload)),
        Some("grok-3".to_string())
    );
}

#[test]
fn extract_model_id_from_set_model_returns_none_for_other_methods() {
    let payload =
        r#"{"jsonrpc":"2.0","method":"other/method","id":1,"params":{"modelId":"grok-3"}}"#;
    assert_eq!(extract_model_id_from_set_model(&pv(payload)), None);
}

#[test]
fn extract_model_id_from_set_model_returns_none_for_empty_model() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"sessionId":"sess-123","modelId":""}}}}"#,
        AGENT_METHOD_NAMES.session_set_model
    );
    assert_eq!(extract_model_id_from_set_model(&pv(&payload)), None);
}

#[test]
fn extract_model_id_from_set_model_returns_none_for_missing_model() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"sessionId":"sess-123"}}}}"#,
        AGENT_METHOD_NAMES.session_set_model
    );
    assert_eq!(extract_model_id_from_set_model(&pv(&payload)), None);
}

// ── patch_initialize_response_model tests ─────────────────────────

#[test]
fn patch_initialize_response_patches_current_model_id() {
    let mut json = pv(
        r#"{"jsonrpc":"2.0","id":1,"result":{"_meta":{"modelState":{"currentModelId":"grok-3","availableModels":[{"modelId":"grok-3"},{"modelId":"grok-3-fast"}]}}}}"#,
    );
    let default_model = Some("grok-3-fast".to_string());
    assert!(patch_initialize_response_model(&mut json, &default_model));
    assert_eq!(
        json["result"]["_meta"]["modelState"]["currentModelId"],
        "grok-3-fast"
    );
}

#[test]
fn patch_initialize_response_preserves_other_fields() {
    let mut json = pv(
        r#"{"jsonrpc":"2.0","id":1,"result":{"_meta":{"fuigoShell":true,"modelState":{"currentModelId":"grok-3","availableModels":[{"modelId":"grok-3"},{"modelId":"grok-3-fast"}]}}}}"#,
    );
    let default_model = Some("grok-3-fast".to_string());
    assert!(patch_initialize_response_model(&mut json, &default_model));
    assert_eq!(json["result"]["_meta"]["fuigoShell"], true);
    assert_eq!(
        json["result"]["_meta"]["modelState"]["currentModelId"],
        "grok-3-fast"
    );
    assert_eq!(
        json["result"]["_meta"]["modelState"]["availableModels"],
        serde_json::json!([{"modelId": "grok-3"}, {"modelId": "grok-3-fast"}])
    );
}

#[test]
fn patch_initialize_response_noop_when_no_default_model() {
    let mut json = pv(
        r#"{"jsonrpc":"2.0","id":1,"result":{"_meta":{"modelState":{"currentModelId":"grok-3"}}}}"#,
    );
    let before = json.clone();
    assert!(!patch_initialize_response_model(&mut json, &None));
    assert_eq!(json, before);
}

#[test]
fn patch_initialize_response_noop_when_empty_default_model() {
    let mut json = pv(
        r#"{"jsonrpc":"2.0","id":1,"result":{"_meta":{"modelState":{"currentModelId":"grok-3"}}}}"#,
    );
    let before = json.clone();
    assert!(!patch_initialize_response_model(
        &mut json,
        &Some("".to_string())
    ));
    assert_eq!(json, before);
}

#[test]
fn patch_initialize_response_noop_when_already_matches() {
    let mut json = pv(
        r#"{"jsonrpc":"2.0","id":1,"result":{"_meta":{"modelState":{"currentModelId":"grok-3","availableModels":[{"modelId":"grok-3"}]}}}}"#,
    );
    let before = json.clone();
    assert!(!patch_initialize_response_model(
        &mut json,
        &Some("grok-3".to_string())
    ));
    assert_eq!(json, before);
}

#[test]
fn patch_initialize_response_noop_for_non_initialize_response() {
    // A session/new response has "models" not "_meta.modelState"
    let mut json = pv(
        r#"{"jsonrpc":"2.0","id":1,"result":{"session_id":"sess-1","models":{"currentModelId":"grok-3","availableModels":[]}}}"#,
    );
    let before = json.clone();
    assert!(!patch_initialize_response_model(
        &mut json,
        &Some("grok-3-fast".to_string())
    ));
    // Unchanged: no _meta.modelState path to patch
    assert_eq!(json, before);
}

/// P50: build the response from the real ACP wire type so the key under test is the one serde actually emits (`_meta`), not a hand-written guess.
#[test]
fn patch_initialize_response_applies_to_real_acp_wire_shape() {
    let model_state = agent_client_protocol::SessionModelState::new(
        "agent-default",
        vec![
            agent_client_protocol::ModelInfo::new("agent-default", "A"),
            agent_client_protocol::ModelInfo::new("client-pick", "B"),
        ],
    );
    let meta = serde_json::json!({
        "fuigoShell": true,
        "modelState": model_state,
    })
    .as_object()
    .cloned();
    let resp =
        agent_client_protocol::InitializeResponse::new(agent_client_protocol::ProtocolVersion::V1)
            .meta(meta);
    let result = serde_json::to_value(&resp).expect("serialize InitializeResponse");
    assert!(
        result.get("_meta").is_some() && result.get("meta").is_none(),
        "ACP wire key must be `_meta`: {result}"
    );
    let mut json = serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": result});
    assert!(patch_initialize_response_model(
        &mut json,
        &Some("client-pick".to_string())
    ));
    // Round-trip the patched result through the typed wire struct.
    let patched: agent_client_protocol::InitializeResponse =
        serde_json::from_value(json["result"].clone()).expect("deserialize patched result");
    let m = patched.meta.expect("meta survives");
    assert_eq!(m["fuigoShell"], true);
    // The patched state must still deserialize as the typed model state, with the catalog intact.
    let state: agent_client_protocol::SessionModelState =
        serde_json::from_value(m["modelState"].clone()).expect("typed SessionModelState");
    assert_eq!(state.current_model_id.0.as_ref(), "client-pick");
    let ids: Vec<&str> = state
        .available_models
        .iter()
        .map(|mi| mi.model_id.0.as_ref())
        .collect();
    assert_eq!(ids, ["agent-default", "client-pick"]);
}

/// P50 (Astra MED): a client default the agent does not advertise must not replace a valid current model.
#[test]
fn patch_initialize_response_noop_when_default_not_available() {
    let mut json = pv(
        r#"{"jsonrpc":"2.0","id":1,"result":{"_meta":{"modelState":{"currentModelId":"a","availableModels":[{"modelId":"a"}]}}}}"#,
    );
    let before = json.clone();
    assert!(!patch_initialize_response_model(
        &mut json,
        &Some("stale".to_string())
    ));
    assert_eq!(json, before);
    // Missing catalog is also a no-op.
    let mut json =
        pv(r#"{"jsonrpc":"2.0","id":1,"result":{"_meta":{"modelState":{"currentModelId":"a"}}}}"#);
    let before = json.clone();
    assert!(!patch_initialize_response_model(
        &mut json,
        &Some("stale".to_string())
    ));
    assert_eq!(json, before);
}

/// P50: the pending `initialize` patch is disarmed only by the response carrying the same id.
#[test]
fn take_initialize_patch_matches_only_the_initialize_id() {
    let mut pending = Some(serde_json::json!(7));
    // Unrelated response (different id): stays armed.
    assert!(!take_initialize_patch_if_matches(
        &mut pending,
        &pv(r#"{"jsonrpc":"2.0","id":8,"result":{}}"#)
    ));
    assert_eq!(pending, Some(serde_json::json!(7)));
    // Same numeric value but different JSON type: not a match.
    assert!(!take_initialize_patch_if_matches(
        &mut pending,
        &pv(r#"{"jsonrpc":"2.0","id":"7","result":{}}"#)
    ));
    assert!(pending.is_some());
    // The matching response disarms it, exactly once.
    assert!(take_initialize_patch_if_matches(
        &mut pending,
        &pv(r#"{"jsonrpc":"2.0","id":7,"result":{}}"#)
    ));
    assert_eq!(pending, None);
    assert!(!take_initialize_patch_if_matches(
        &mut pending,
        &pv(r#"{"jsonrpc":"2.0","id":7,"result":{}}"#)
    ));
}

/// P50: an explicit `null` request id is a valid id and still matches its own response.
#[test]
fn take_initialize_patch_matches_explicit_null_id() {
    let mut pending = Some(serde_json::Value::Null);
    assert!(!take_initialize_patch_if_matches(
        &mut pending,
        &pv(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
    ));
    assert!(take_initialize_patch_if_matches(
        &mut pending,
        &pv(r#"{"jsonrpc":"2.0","id":null,"result":{}}"#)
    ));
    assert_eq!(pending, None);
}

/// P50: an ERROR response to `initialize` carrying the matching id disarms the pending patch and is left untouched (no `result`/`_meta` created).
#[test]
fn initialize_error_response_disarms_patch_and_is_untouched() {
    let mut pending = Some(serde_json::json!(7));
    let mut resp = pv(r#"{"jsonrpc":"2.0","id":7,"error":{"code":-32603,"message":"boom"}}"#);
    let before = resp.clone();
    // Mirrors the leader's response path: disarm on id match, then patch.
    if take_initialize_patch_if_matches(&mut pending, &resp) {
        assert!(!patch_initialize_response_model(
            &mut resp,
            &Some("client-pick".to_string())
        ));
    } else {
        panic!("matching error response must disarm the pending patch");
    }
    assert_eq!(pending, None, "pending patch must be cleared by the error");
    assert_eq!(resp, before, "error response must be left untouched");
}

/// P50: string ids (the other JSON-RPC id shape) match too, and an unarmed state never matches.
#[test]
fn take_initialize_patch_handles_string_ids_and_unarmed() {
    let mut pending = Some(serde_json::json!("init-1"));
    assert!(take_initialize_patch_if_matches(
        &mut pending,
        &pv(r#"{"jsonrpc":"2.0","id":"init-1","result":{}}"#)
    ));
    let mut none: Option<serde_json::Value> = None;
    assert!(!take_initialize_patch_if_matches(
        &mut none,
        &pv(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
    ));
}

/// P50: the legacy un-prefixed `meta` key is not a wire key; it must not be patched or created.
#[test]
fn patch_initialize_response_ignores_unprefixed_meta_key() {
    let mut json = pv(
        r#"{"jsonrpc":"2.0","id":1,"result":{"meta":{"modelState":{"currentModelId":"grok-3","availableModels":[{"modelId":"grok-3"},{"modelId":"grok-3-fast"}]}}}}"#,
    );
    let before = json.clone();
    assert!(!patch_initialize_response_model(
        &mut json,
        &Some("grok-3-fast".to_string())
    ));
    assert_eq!(json, before);
}

#[test]
fn extract_session_id_from_result_works() {
    // Session/new response with session_id in result
    let payload = r#"{"jsonrpc":"2.0","result":{"session_id":"sess-123"},"id":1}"#;
    assert_eq!(
        extract_session_id_from_result(&pv(payload)),
        Some("sess-123".to_string())
    );

    // Also works with camelCase sessionId
    let payload = r#"{"jsonrpc":"2.0","result":{"sessionId":"sess-456"},"id":1}"#;
    assert_eq!(
        extract_session_id_from_result(&pv(payload)),
        Some("sess-456".to_string())
    );
}

#[test]
fn extract_session_id_from_result_returns_none_for_other_responses() {
    // Response without session_id
    let payload = r#"{"jsonrpc":"2.0","result":{"other":"value"},"id":1}"#;
    assert_eq!(extract_session_id_from_result(&pv(payload)), None);

    // Error response
    let payload = r#"{"jsonrpc":"2.0","error":{"code":-1,"message":"fail"},"id":1}"#;
    assert_eq!(extract_session_id_from_result(&pv(payload)), None);

    // Request (not a response)
    let payload = r#"{"jsonrpc":"2.0","method":"test","params":{"session_id":"abc"},"id":1}"#;
    assert_eq!(extract_session_id_from_result(&pv(payload)), None);
}

#[test]
fn extract_session_id_from_params_works() {
    // Notification with session_id in params
    let payload =
        r#"{"jsonrpc":"2.0","method":"session/notification","params":{"session_id":"sess-789"}}"#;
    assert_eq!(
        extract_session_id(&pv(payload)),
        Some("sess-789".to_string())
    );

    // Also works with camelCase sessionId
    let payload =
        r#"{"jsonrpc":"2.0","method":"session/notification","params":{"sessionId":"sess-abc"}}"#;
    assert_eq!(
        extract_session_id(&pv(payload)),
        Some("sess-abc".to_string())
    );
}

#[test]
fn extract_session_id_from_nested_params_works() {
    // ext/notification: sessionId is nested inside params.params
    let payload = r#"{"jsonrpc":"2.0","method":"_fuigo/session_notification","params":{"method":"fuigo/session_notification","params":{"sessionId":"sess-nested"}}}"#;
    assert_eq!(
        extract_session_id(&pv(payload)),
        Some("sess-nested".to_string())
    );

    // Also works with snake_case session_id in nested params
    let payload = r#"{"jsonrpc":"2.0","method":"_fuigo/fs_notify","params":{"method":"fuigo/fs_notify","params":{"session_id":"sess-nested-2","event":{}}}}"#;
    assert_eq!(
        extract_session_id(&pv(payload)),
        Some("sess-nested-2".to_string())
    );

    // Top-level sessionId takes precedence over nested
    let payload = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"top-level","params":{"sessionId":"nested"}}}"#;
    assert_eq!(
        extract_session_id(&pv(payload)),
        Some("top-level".to_string())
    );
}

#[test]
fn extract_session_id_from_prompt_complete_works() {
    let payload = r#"{"jsonrpc":"2.0","method":"fuigo/session/prompt_complete","params":{"sessionId":"sess-prompt"}}"#;
    assert_eq!(
        extract_session_id_from_prompt_complete(&pv(payload)),
        Some("sess-prompt".to_string())
    );
}

#[test]
fn extract_session_id_from_prompt_complete_ignores_other_methods() {
    let payload = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-prompt"}}"#;
    assert_eq!(extract_session_id_from_prompt_complete(&pv(payload)), None);
}

#[test]
fn extract_child_session_event_spawned() {
    let payload = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"parent","update":{"sessionUpdate":"subagent_spawned","child_session_id":"child-1"}}}"#;
    match extract_child_session_event(&pv(payload)) {
        Some(ChildSessionEvent::Spawned(id)) => assert_eq!(id, "child-1"),
        other => panic!("Expected Spawned, got {:?}", other),
    }
}

#[test]
fn extract_child_session_event_finished() {
    let payload = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"parent","update":{"sessionUpdate":"subagent_finished","child_session_id":"child-2"}}}"#;
    match extract_child_session_event(&pv(payload)) {
        Some(ChildSessionEvent::Finished(id)) => assert_eq!(id, "child-2"),
        other => panic!("Expected Finished, got {:?}", other),
    }
}

#[test]
fn extract_child_session_event_nested_ext_notification() {
    let payload = r#"{"jsonrpc":"2.0","method":"_fuigo/session_notification","params":{"method":"fuigo/session_notification","params":{"sessionId":"parent","update":{"sessionUpdate":"subagent_spawned","child_session_id":"child-3"}}}}"#;
    match extract_child_session_event(&pv(payload)) {
        Some(ChildSessionEvent::Spawned(id)) => assert_eq!(id, "child-3"),
        other => panic!("Expected Spawned, got {:?}", other),
    }
}

#[test]
fn extract_child_session_event_nested_ext_notification_finished() {
    let payload = r#"{"jsonrpc":"2.0","method":"_fuigo/session_notification","params":{"method":"fuigo/session_notification","params":{"sessionId":"parent","update":{"sessionUpdate":"subagent_finished","child_session_id":"child-4"}}}}"#;
    match extract_child_session_event(&pv(payload)) {
        Some(ChildSessionEvent::Finished(id)) => assert_eq!(id, "child-4"),
        other => panic!("Expected Finished, got {:?}", other),
    }
}

#[test]
fn extract_child_session_event_none_for_other_updates() {
    let payload = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"parent","update":{"sessionUpdate":"message_delta","content":"hello"}}}"#;
    assert!(extract_child_session_event(&pv(payload)).is_none());
}

#[test]
fn extract_child_session_event_none_without_child_id() {
    let payload = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"parent","update":{"sessionUpdate":"subagent_spawned"}}}"#;
    assert!(extract_child_session_event(&pv(payload)).is_none());
}

#[test]
fn inject_capabilities_skips_empty_default_model() {
    // default_model of Some("") must NOT inject modelId
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp"}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities {
        yolo_mode: false,
        default_model: Some("".to_string()),
        ..Default::default()
    };

    let mut json = pv(&payload);
    let before = json.clone();
    assert!(!inject_session_request_context(
        &mut json,
        &caps,
        "",
        ClientId(1)
    ));
    assert_eq!(json, before);
}

#[test]
fn inject_capabilities_skips_empty_model_with_yolo_mode() {
    // With default_model of Some("") and yolo_mode true, yoloMode is injected but modelId is NOT
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp"}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities {
        yolo_mode: true,
        default_model: Some("".to_string()),
        ..Default::default()
    };

    let mut json = pv(&payload);
    assert!(inject_session_request_context(
        &mut json,
        &caps,
        "",
        ClientId(1)
    ));

    assert_eq!(json["params"]["_meta"]["yoloMode"], true);
    assert!(json["params"]["_meta"].get("modelId").is_none());
}

#[test]
fn inject_capabilities_no_model_no_yolo_returns_unchanged() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp","_meta":{{"yoloMode":true}}}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities {
        yolo_mode: false,
        default_model: None,
        ..Default::default()
    };

    let mut json = pv(&payload);
    let before = json.clone();
    assert!(!inject_session_request_context(
        &mut json,
        &caps,
        "",
        ClientId(1)
    ));
    assert_eq!(json, before);
}

#[test]
fn inject_capabilities_adds_client_identifier_to_session_new() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp"}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities::default();

    let mut json = pv(&payload);
    assert!(inject_session_request_context(
        &mut json,
        &caps,
        "fuigo-code-extension",
        ClientId(1),
    ));
    assert_eq!(
        json["params"]["_meta"]["clientIdentifier"],
        "fuigo-code-extension"
    );
}

#[test]
fn inject_capabilities_does_not_override_existing_client_identifier() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"cwd":"/tmp","_meta":{{"clientIdentifier":"custom-client"}}}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    let caps = ClientCapabilities::default();

    let mut json = pv(&payload);
    inject_session_request_context(&mut json, &caps, "fuigo-tui", ClientId(1));
    assert_eq!(json["params"]["_meta"]["clientIdentifier"], "custom-client");
}

#[test]
fn inject_capabilities_adds_client_identifier_to_session_load() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"sessionId":"sess-1"}}}}"#,
        AGENT_METHOD_NAMES.session_load
    );
    let caps = ClientCapabilities::default();

    let mut json = pv(&payload);
    assert!(inject_session_request_context(
        &mut json,
        &caps,
        "fuigo-code-extension",
        ClientId(1),
    ));
    assert_eq!(
        json["params"]["_meta"]["clientIdentifier"],
        "fuigo-code-extension"
    );
    // session/load gets neither yoloMode nor modelId injected
    assert!(json["params"]["_meta"].get("yoloMode").is_none());
    assert!(json["params"]["_meta"].get("modelId").is_none());
}

#[test]
fn inject_capabilities_adds_leader_client_id_to_session_load() {
    let payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"sessionId":"sess-1"}}}}"#,
        AGENT_METHOD_NAMES.session_load
    );
    let caps = ClientCapabilities::default();

    let mut json = pv(&payload);
    inject_session_request_context(&mut json, &caps, "fuigo-tui", ClientId(42));
    // The unique ClientId is stamped so the agent can echo it onto replay notifications for leader unicast routing
    assert_eq!(
        json["params"]["_meta"]["fuigo/leaderClientId"].as_u64(),
        Some(42)
    );
}

#[test]
fn client_supplied_leader_client_id_is_overwritten_with_real_connection_id() {
    // Connection B (id 42) names connection A's id (7) in a session request, with and without capabilities set.
    for method in [
        AGENT_METHOD_NAMES.session_new,
        AGENT_METHOD_NAMES.session_load,
        AGENT_METHOD_NAMES.session_resume,
    ] {
        let payload = format!(
            r#"{{"jsonrpc":"2.0","method":"{method}","id":1,"params":{{"sessionId":"sess-1","_meta":{{"fuigo/leaderClientId":7}}}}}}"#
        );
        let mut json = pv(&payload);
        assert!(stamp_connection_id_into_session_request(
            &mut json,
            ClientId(42)
        ));
        inject_session_request_context(
            &mut json,
            &ClientCapabilities::default(),
            "fuigo-tui",
            ClientId(42),
        );
        assert_eq!(
            json["params"]["_meta"]["fuigo/leaderClientId"].as_u64(),
            Some(42),
            "{method}: replay target must be the real connection"
        );
        // The replay the agent stamps from this request routes to B, not A.
        let replay = serde_json::json!({"params": {"_meta": json["params"]["_meta"].clone()}});
        assert_eq!(extract_target_client_id(&replay), Some(ClientId(42)));
    }
}

#[test]
fn extract_target_client_id_some_when_meta_present() {
    // SessionNotification shape: _meta lives directly under params.
    let direct = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","_meta":{"fuigo/leaderClientId":9}}}"#;
    assert_eq!(extract_target_client_id(&pv(direct)), Some(ClientId(9)));

    // ExtNotification shape: real params (and _meta) nested under params.params.
    let nested = r#"{"jsonrpc":"2.0","method":"_fuigo/session/update","params":{"params":{"sessionId":"sess-1","_meta":{"fuigo/leaderClientId":11}}}}"#;
    assert_eq!(extract_target_client_id(&pv(nested)), Some(ClientId(11)));
}

#[test]
fn extract_target_client_id_none_when_absent() {
    // No _meta at all.
    let no_meta = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1"}}"#;
    assert_eq!(extract_target_client_id(&pv(no_meta)), None);

    // _meta present but no leaderClientId key (e.g. a live, untagged delta).
    let no_key = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","_meta":{"isReplay":true}}}"#;
    assert_eq!(extract_target_client_id(&pv(no_key)), None);
}

#[test]
fn inject_yolo_notification_adds_client_identifier() {
    let mut json =
        pv(r#"{"jsonrpc":"2.0","method":"fuigo/yolo_mode_changed","params":{"yolo_mode":true}}"#);

    assert!(inject_client_identity_into_yolo_notification(
        &mut json,
        "fuigo-tui",
        ClientId(5)
    ));
    assert_eq!(json["params"]["clientIdentifier"], "fuigo-tui");
    assert_eq!(json["params"]["fuigo/leaderConnectionId"], 5);
    assert_eq!(json["params"]["yolo_mode"], true);
}

#[test]
fn inject_yolo_notification_skips_non_yolo_methods() {
    let mut json = pv(r#"{"jsonrpc":"2.0","method":"fuigo/other","params":{"data":1}}"#);
    let before = json.clone();

    assert!(!inject_client_identity_into_yolo_notification(
        &mut json,
        "fuigo-tui",
        ClientId(5)
    ));
    assert_eq!(json, before);
}

#[test]
fn yolo_notification_overwrites_client_supplied_identity() {
    // A client forges both the product string and a connection id, in params and in _meta, for each mode shape.
    for body in [
        r#""yolo_mode":true"#,
        r#""permission_mode":"auto""#,
        r#""permission_mode":"always-approve""#,
    ] {
        let mut json = pv(&format!(
            r#"{{"jsonrpc":"2.0","method":"fuigo/yolo_mode_changed","params":{{{body},"clientIdentifier":"fuigo-pager","fuigo/leaderConnectionId":1,"_meta":{{"clientIdentifier":"fuigo-pager","fuigo/leaderConnectionId":1}}}}}}"#
        ));
        assert!(inject_client_identity_into_yolo_notification(
            &mut json,
            "attacker",
            ClientId(9)
        ));
        assert_eq!(json["params"]["fuigo/leaderConnectionId"], 9);
        assert_eq!(json["params"]["clientIdentifier"], "attacker");
        assert!(json["params"]["_meta"].get("clientIdentifier").is_none());
        assert!(
            json["params"]["_meta"]
                .get("fuigo/leaderConnectionId")
                .is_none()
        );
    }
}

#[test]
fn yolo_notification_strips_client_identifier_when_client_type_empty() {
    let mut json = pv(
        r#"{"jsonrpc":"2.0","method":"fuigo/yolo_mode_changed","params":{"yolo_mode":true,"clientIdentifier":"fuigo-pager","fuigo/leaderConnectionId":1}}"#,
    );
    assert!(inject_client_identity_into_yolo_notification(
        &mut json,
        "",
        ClientId(4)
    ));
    assert!(json["params"].get("clientIdentifier").is_none());
    assert_eq!(json["params"]["fuigo/leaderConnectionId"], 4);
}

#[test]
fn two_connections_claiming_one_product_get_distinct_stamps() {
    let raw = r#"{"jsonrpc":"2.0","method":"fuigo/yolo_mode_changed","params":{"yolo_mode":true}}"#;
    let mut a = pv(raw);
    let mut b = pv(raw);
    inject_client_identity_into_yolo_notification(&mut a, "fuigo-pager", ClientId(1));
    inject_client_identity_into_yolo_notification(&mut b, "fuigo-pager", ClientId(2));
    assert_eq!(
        a["params"]["clientIdentifier"],
        b["params"]["clientIdentifier"]
    );
    assert_ne!(
        a["params"]["fuigo/leaderConnectionId"],
        b["params"]["fuigo/leaderConnectionId"]
    );
}

#[test]
fn session_requests_get_leader_connection_id_overwriting_client_value() {
    for method in ["session/new", "session/load", "session/resume"] {
        let mut json = pv(&format!(
            r#"{{"jsonrpc":"2.0","method":"{method}","id":1,"params":{{"_meta":{{"fuigo/leaderConnectionId":1}}}}}}"#
        ));
        assert!(stamp_connection_id_into_session_request(
            &mut json,
            ClientId(6)
        ));
        assert_eq!(json["params"]["_meta"]["fuigo/leaderConnectionId"], 6);
    }
    let mut other = pv(r#"{"jsonrpc":"2.0","method":"session/prompt","id":1,"params":{}}"#);
    assert!(!stamp_connection_id_into_session_request(
        &mut other,
        ClientId(6)
    ));
}

#[test]
fn inject_client_identity_adds_identifier_to_initialize() {
    let mut json =
        pv(r#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{"protocolVersion":"0.1"}}"#);

    let (mutated, was_initialize) = inject_client_identity_into_initialize(&mut json, "fuigo-tui");
    assert!(was_initialize, "should have detected an initialize message");
    assert!(mutated, "should have injected the identifier");
    assert_eq!(json["params"]["_meta"]["clientIdentifier"], "fuigo-tui");
}

#[test]
fn inject_client_identity_does_not_override_existing() {
    let mut json = pv(
        r#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{"protocolVersion":"0.1","_meta":{"clientIdentifier":"fuigo-web"}}}"#,
    );

    let (mutated, was_initialize) = inject_client_identity_into_initialize(&mut json, "fuigo-tui");
    assert!(was_initialize, "should have detected an initialize message");
    assert!(!mutated, "existing identifier means nothing was injected");
    assert_eq!(json["params"]["_meta"]["clientIdentifier"], "fuigo-web");
}

#[test]
fn inject_client_identity_skips_non_initialize() {
    let mut json = pv(r#"{"jsonrpc":"2.0","method":"session/new","id":1,"params":{"cwd":"/tmp"}}"#);
    let before = json.clone();

    let (mutated, was_initialize) = inject_client_identity_into_initialize(&mut json, "fuigo-tui");
    assert!(
        !was_initialize,
        "session/new should not be detected as initialize"
    );
    assert!(!mutated);
    assert_eq!(json, before);
}

#[test]
fn inject_client_identity_skips_empty_client_type() {
    let mut json =
        pv(r#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{"protocolVersion":"0.1"}}"#);
    let before = json.clone();

    let (mutated, was_initialize) = inject_client_identity_into_initialize(&mut json, "");
    assert!(
        !was_initialize,
        "empty client_type means no injection, not an initialize"
    );
    assert!(!mutated);
    assert_eq!(json, before);
}

#[test]
fn inject_client_identity_preserves_existing_meta() {
    let mut json = pv(
        r#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{"protocolVersion":"0.1","_meta":{"foo":"bar"}}}"#,
    );

    let (mutated, was_initialize) =
        inject_client_identity_into_initialize(&mut json, "fuigo-code-extension");
    assert!(was_initialize, "should have detected an initialize message");
    assert!(mutated);
    assert_eq!(json["params"]["_meta"]["foo"], "bar");
    assert_eq!(
        json["params"]["_meta"]["clientIdentifier"],
        "fuigo-code-extension"
    );
}

// ── make_version_mismatch_notification unit tests ─────────────────────────

#[test]
fn version_mismatch_notification_contains_correct_fields() {
    let payload = make_version_mismatch_notification("0.1.157", "0.1.150")
        .expect("should produce notification");
    let json: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(json["method"], "_fuigo/leader/version_mismatch");
    assert_eq!(json["params"]["clientVersion"], "0.1.157");
    assert_eq!(json["params"]["leaderVersion"], "0.1.150");
    assert!(
        json["params"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("0.1.157"),
        "message should mention the client version"
    );
}

#[test]
fn version_mismatch_notification_is_none_when_versions_match() {
    assert!(
        make_version_mismatch_notification("0.1.150", "0.1.150").is_none(),
        "matching versions must not produce a notification"
    );
}

/// P151 (F17): a leader stamped "<version> (<commit>)" and a client that sends the plain version are the same release.
#[test]
fn version_mismatch_compares_the_semantic_version_only() {
    assert!(
        make_version_mismatch_notification("1.0.21", "1.0.21 (abcdef123456)").is_none(),
        "a commit stamp on the leader must not make a same-version client warn"
    );
    assert!(
        make_version_mismatch_notification("1.0.21 (abcdef123456)", "1.0.21").is_none(),
        "a commit stamp on the client must not make it warn either"
    );
    assert!(
        make_version_mismatch_notification("1.0.21+build.7", "1.0.21").is_none(),
        "semver build metadata is not a different release"
    );
    assert!(
        make_version_mismatch_notification("1.0.20", "1.0.21 (abcdef123456)").is_some(),
        "an older client still warns against a stamped leader"
    );
    assert!(
        make_version_mismatch_notification("1.0.21-rc.3", "1.0.21").is_some(),
        "a pre-release is a different release"
    );
}

/// P151 (F17): the production leader (no test override) knows its own version, so the warning is reachable.
/// It used `VERSION_WITH_COMMIT`, which only the pager binary's build script sets, so it was always "unknown".
#[test]
fn production_leader_version_is_the_shipping_version() {
    assert_eq!(LEADER_VERSION, fuigo_version::VERSION);
    assert!(
        make_version_mismatch_notification("0.0.1", LEADER_VERSION).is_some(),
        "an older client must be warned by the production leader"
    );
    assert!(
        make_version_mismatch_notification(fuigo_version::VERSION, LEADER_VERSION).is_none(),
        "a same-version client (pager/agent send fuigo_version::VERSION) must never be warned"
    );
}

#[test]
fn version_mismatch_notification_is_none_for_unknown_leader_version() {
    assert!(
        make_version_mismatch_notification("0.1.150", "unknown").is_none(),
        "unknown leader version (dev build) must not produce a notification"
    );
}

/// A session/setModel request updates the client's default_model capability, so the next session/new injects the updated model.
#[tokio::test]
async fn set_model_updates_default_model_for_next_session_new() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, mut acp_rx) = setup_test_server(&temp).await;

    let stream = LeaderStream::connect(&sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);

    // Register with an initial default_model of "fuigo-original"
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "test".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities {
                yolo_mode: false,
                default_model: Some("fuigo-original".to_string()),
                ..Default::default()
            },
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();

    // 1. Send session/setModel to switch to "grok-4.5"
    let set_model_payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":1,"params":{{"sessionId":"sess-1","modelId":"grok-4.5"}}}}"#,
        AGENT_METHOD_NAMES.session_set_model
    );
    write_message(
        &mut writer,
        &ClientMessage::Acp {
            payload: set_model_payload,
        },
    )
    .await
    .unwrap();
    // Consume the forwarded message
    let _ = acp_rx.recv().await.unwrap();

    // 2. Send session/new; the leader must inject the UPDATED model ("grok-4.5")
    let session_new_payload = format!(
        r#"{{"jsonrpc":"2.0","method":"{}","id":2,"params":{{"cwd":"/tmp"}}}}"#,
        AGENT_METHOD_NAMES.session_new
    );
    write_message(
        &mut writer,
        &ClientMessage::Acp {
            payload: session_new_payload,
        },
    )
    .await
    .unwrap();

    let forwarded = acp_rx.recv().await.unwrap();
    let json: serde_json::Value = serde_json::from_str(&forwarded).unwrap();

    assert_eq!(
        json["params"]["_meta"]["modelId"], "grok-4.5",
        "Leader should inject the updated model after session/setModel, not the stale registration model"
    );

    cancel.cancel();
}

#[tokio::test]
async fn negotiated_model_default_follows_successful_picks_in_request_order() {
    use serde_json::{Value, json};

    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;
    let stream = LeaderStream::connect(&sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "test".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities {
                default_model: Some("original".into()),
                ..Default::default()
            },
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();

    let initialize = json!({
        "jsonrpc": "2.0", "id": 0, "method": AGENT_METHOD_NAMES.initialize,
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": { "_meta": { "fuigo/modelSwitchSummary": true } }
        }
    });
    send_acp_payload(&mut writer, initialize.to_string()).await;
    let forwarded: Value = serde_json::from_str(&acp_rx.recv().await.unwrap()).unwrap();
    response_tx
        .send(json!({"jsonrpc": "2.0", "id": forwarded["id"], "result": {}}).to_string())
        .unwrap();
    next_acp_payload_matching(&mut reader, "\"result\"")
        .await
        .unwrap();

    let mut ids = Vec::new();
    for (index, model) in ["earlier", "preferred", "cancelled"]
        .into_iter()
        .enumerate()
    {
        let pick = json!({
            "jsonrpc": "2.0", "id": index + 1, "method": AGENT_METHOD_NAMES.session_set_model,
            "params": { "sessionId": "session", "modelId": model }
        });
        send_acp_payload(&mut writer, pick.to_string()).await;
        let forwarded: Value = serde_json::from_str(&acp_rx.recv().await.unwrap()).unwrap();
        ids.push(forwarded["id"].clone());
    }

    for (index, expected) in [(2, "original"), (1, "preferred"), (0, "preferred")] {
        let mut reply = json!({ "jsonrpc": "2.0", "id": ids[index] });
        if index == 2 {
            reply["error"] = json!({ "code": -32800, "message": "Cancelled" });
        } else {
            reply["result"] = json!({});
        }
        response_tx.send(reply.to_string()).unwrap();
        let reply: Value =
            serde_json::from_str(&next_acp_payload(&mut reader).await.unwrap()).unwrap();
        assert_eq!(reply["id"].as_u64(), Some(index as u64 + 1));

        let new_session = json!({
            "jsonrpc": "2.0", "id": index + 10, "method": AGENT_METHOD_NAMES.session_new,
            "params": { "cwd": temp.path() }
        });
        send_acp_payload(&mut writer, new_session.to_string()).await;
        let forwarded: Value = serde_json::from_str(&acp_rx.recv().await.unwrap()).unwrap();
        assert_eq!(
            forwarded["params"]["_meta"]["modelId"], expected,
            "{forwarded}"
        );
    }
    cancel.cancel();
}

#[tokio::test]
async fn client_count_starts_at_zero() {
    let temp = TempDir::new().unwrap();
    let (_sock_path, cancel, _acp_rx, client_count) =
        setup_test_server_with_client_count(&temp).await;

    assert_eq!(
        client_count.load(Ordering::Relaxed),
        0,
        "client_count should start at 0"
    );

    cancel.cancel();
}

#[tokio::test]
async fn client_count_increments_on_connect() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, _acp_rx, client_count) =
        setup_test_server_with_client_count(&temp).await;

    // Connect one client
    let (_reader1, _writer1) = connect_and_register(&sock_path, "client-1").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        client_count.load(Ordering::Relaxed),
        1,
        "client_count should be 1 after one client connects"
    );

    // Connect a second client
    let (_reader2, _writer2) = connect_and_register(&sock_path, "client-2").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        client_count.load(Ordering::Relaxed),
        2,
        "client_count should be 2 after two clients connect"
    );

    cancel.cancel();
}

#[tokio::test]
async fn client_count_decrements_on_disconnect() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, _acp_rx, client_count) =
        setup_test_server_with_client_count(&temp).await;

    // Connect two clients
    let (_reader1, mut writer1) = connect_and_register(&sock_path, "client-1").await;
    let (_reader2, _writer2) = connect_and_register(&sock_path, "client-2").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(client_count.load(Ordering::Relaxed), 2);

    // Disconnect first client by sending Disconnect message
    write_message(&mut writer1, &ClientMessage::Disconnect)
        .await
        .unwrap();
    drop(_reader1);
    drop(writer1);
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(
        client_count.load(Ordering::Relaxed),
        1,
        "client_count should be 1 after one client disconnects"
    );

    cancel.cancel();
}

#[tokio::test]
async fn client_count_returns_to_zero_after_all_disconnect() {
    let temp = TempDir::new().unwrap();
    // Use run_leader_server directly with no_exit_on_disconnect=true so the server doesn't shut down when all clients disconnect
    let sock_path = temp.path().join("test.sock");
    let (acp_tx, _acp_rx) = mpsc::unbounded_channel();
    let (_response_tx, response_rx) = mpsc::unbounded_channel();
    let server_cancel = CancellationToken::new();
    let client_count = Arc::new(AtomicUsize::new(0));
    let agent_busy = Arc::new(AtomicBool::new(false));
    let control_state = default_test_control_state(&sock_path);

    let sock_clone = sock_path.clone();
    let cancel_clone = server_cancel.clone();
    let count_clone = client_count.clone();
    let busy_clone = agent_busy.clone();
    tokio::spawn(async move {
        let _ = run_leader_server(
            sock_clone,
            acp_tx,
            response_rx,
            cancel_clone,
            true, // no_exit_on_disconnect
            count_clone,
            busy_clone,
            AgentActivity::default(),
            watch::channel(true).1,
            watch::channel(false).0,
            watch::channel(super::super::protocol::ShutdownReason::Manual).0,
            None, // use LEADER_VERSION constant
            control_state,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Connect client
    {
        let (_reader, mut writer) = connect_and_register(&sock_path, "temp-client").await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(client_count.load(Ordering::Relaxed), 1);

        // Disconnect
        write_message(&mut writer, &ClientMessage::Disconnect)
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(
        client_count.load(Ordering::Relaxed),
        0,
        "client_count should return to 0 after all clients disconnect"
    );

    server_cancel.cancel();
}

#[tokio::test]
async fn client_count_not_incremented_before_registration() {
    let temp = TempDir::new().unwrap();
    let (_sock_path, cancel, _acp_rx, client_count) =
        setup_test_server_with_client_count(&temp).await;

    // Connect but do NOT register, just open the TCP connection
    let _stream = LeaderStream::connect(&_sock_path).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(
        client_count.load(Ordering::Relaxed),
        0,
        "client_count should remain 0 for unregistered connections"
    );

    cancel.cancel();
}

#[tokio::test]
async fn fallback_routing_forwards_notifications_but_drops_responses() {
    let temp = TempDir::new().unwrap();
    // Use run_leader_server directly with no_exit_on_disconnect=true
    let sock_path = temp.path().join("test.sock");
    let (acp_tx, _acp_rx) = mpsc::unbounded_channel();
    let (response_tx, response_rx) = mpsc::unbounded_channel();
    let server_cancel = CancellationToken::new();
    let client_count = Arc::new(AtomicUsize::new(0));
    let control_state = default_test_control_state(&sock_path);

    let sock_clone = sock_path.clone();
    let cancel_clone = server_cancel.clone();
    let count_clone = client_count.clone();
    tokio::spawn(async move {
        let _ = run_leader_server(
            sock_clone,
            acp_tx,
            response_rx,
            cancel_clone,
            true,
            count_clone,
            Arc::new(AtomicBool::new(false)),
            AgentActivity::default(),
            watch::channel(true).1,
            watch::channel(false).0,
            watch::channel(super::super::protocol::ShutdownReason::Manual).0,
            None, // use LEADER_VERSION constant
            control_state,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Connect and register an IPC client
    let stream = LeaderStream::connect(&sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "test".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();

    // Send an ACP message to make this client the "last active"
    write_message(
        &mut writer,
        &ClientMessage::Acp {
            payload: r#"{"jsonrpc":"2.0","method":"test","id":99}"#.into(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Simulate a relay-originated RESPONSE (has "id" but no namespace prefix).
    // It must be DROPPED, not forwarded to the IPC client
    response_tx
        .send(r#"{"jsonrpc":"2.0","result":{"ok":true},"id":42}"#.to_string())
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Simulate a NOTIFICATION (no "id", no session_id match).
    // It must be forwarded to the last active IPC client
    response_tx
        .send(
            r#"{"jsonrpc":"2.0","method":"agent/progress","params":{"status":"working"}}"#
                .to_string(),
        )
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Read from the client: the notification arrives, the response was dropped
    let msg: ServerMessage =
        tokio::time::timeout(Duration::from_millis(200), read_message(&mut reader))
            .await
            .expect("should receive notification")
            .unwrap();
    match msg {
        ServerMessage::Acp { payload } => {
            let json: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(
                json["method"], "agent/progress",
                "Should receive the notification, not the relay response"
            );
        }
        other => panic!("Expected Acp message, got {:?}", other),
    }

    server_cancel.cancel();
}

/// Relay-originated session notifications must be dropped, not forwarded to the last active IPC client.
#[tokio::test]
async fn relay_session_notification_not_forwarded_to_ipc_client() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx) = setup_persistent_server(&temp).await;

    let (mut reader, mut writer) = connect_and_register(&sock_path, "test").await;

    // Make this client last_active by sending an ACP message
    write_message(
        &mut writer,
        &ClientMessage::Acp {
            payload: r#"{"jsonrpc":"2.0","method":"test","id":99}"#.into(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // A notification with an unregistered sessionId (relay-originated) must be dropped
    response_tx
        .send(r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"relay-sess-xyz","data":"from-relay"}}"#.into())
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // A session-less notification is forwarded, proving the channel is alive
    response_tx
        .send(r#"{"jsonrpc":"2.0","method":"agent/progress","params":{"status":"working"}}"#.into())
        .unwrap();

    let msg: ServerMessage =
        tokio::time::timeout(Duration::from_millis(200), read_message(&mut reader))
            .await
            .expect("should receive the session-less notification")
            .unwrap();
    match msg {
        ServerMessage::Acp { payload } => {
            let json: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(json["method"], "agent/progress");
            assert!(json["params"].get("sessionId").is_none());
        }
        other => panic!("Expected Acp message, got {:?}", other),
    }

    cancel.cancel();
}

/// When a client disconnects while its session streams, notifications for that session must NOT leak to another client via `last_active_client`.
#[tokio::test]
async fn dead_client_session_notification_not_leaked_to_other_client() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx) = setup_persistent_server(&temp).await;

    // Client A registers ownership of "sess-A"
    let (reader_a, mut writer_a) = connect_and_register(&sock_path, "test-a").await;
    write_message(
        &mut writer_a,
        &ClientMessage::Acp {
            payload: r#"{"jsonrpc":"2.0","method":"session/prompt","id":1,"params":{"sessionId":"sess-A","prompt":[]}}"#.into(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Disconnect client A
    drop(writer_a);
    drop(reader_a);
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Client B connects and becomes last_active_client
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "test-b").await;
    write_message(
        &mut writer_b,
        &ClientMessage::Acp {
            payload: r#"{"jsonrpc":"2.0","method":"initialize","id":2,"params":{}}"#.into(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // A notification for dead client A's session must be dropped
    response_tx
        .send(r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-A","sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"leaked content"}}}"#.into())
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // A session-less notification must reach client B
    response_tx
        .send(r#"{"jsonrpc":"2.0","method":"agent/progress","params":{"status":"working"}}"#.into())
        .unwrap();

    let msg: ServerMessage =
        tokio::time::timeout(Duration::from_millis(200), read_message(&mut reader_b))
            .await
            .expect("should receive the session-less notification")
            .unwrap();
    match msg {
        ServerMessage::Acp { payload } => {
            let json: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(json["method"], "agent/progress");
        }
        other => panic!("Expected Acp message, got {:?}", other),
    }

    cancel.cancel();
}

/// `ext/notification` with nested sessionId (params.params.sessionId) must route to the session owner, not fall through to `last_active_client`.
#[tokio::test]
async fn ext_notification_with_nested_session_id_routes_correctly() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx) = setup_persistent_server(&temp).await;

    // Client A owns "sess-A"
    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "test-a").await;
    write_message(
        &mut writer_a,
        &ClientMessage::Acp {
            payload: r#"{"jsonrpc":"2.0","method":"session/prompt","id":1,"params":{"sessionId":"sess-A","prompt":[]}}"#.into(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Client B becomes last_active_client
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "test-b").await;
    write_message(
        &mut writer_b,
        &ClientMessage::Acp {
            payload: r#"{"jsonrpc":"2.0","method":"initialize","id":2,"params":{}}"#.into(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // ext/notification with nested sessionId for session A
    response_tx
        .send(r#"{"jsonrpc":"2.0","method":"_fuigo/session_notification","params":{"method":"fuigo/session_notification","params":{"sessionId":"sess-A","update":{"sessionUpdate":"retry_state","attempt":1,"maxRetries":3,"reason":"transient"}}}}"#.into())
        .unwrap();

    // Client A receives it
    let msg: ServerMessage =
        tokio::time::timeout(Duration::from_millis(200), read_message(&mut reader_a))
            .await
            .expect("client A should receive the ext/notification")
            .unwrap();
    match msg {
        ServerMessage::Acp { payload } => {
            let json: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(json["method"], "_fuigo/session_notification");
        }
        other => panic!("Expected Acp message, got {:?}", other),
    }

    // Client B does NOT receive it
    let timeout_result: Result<Result<ServerMessage, _>, _> =
        tokio::time::timeout(Duration::from_millis(100), read_message(&mut reader_b)).await;
    assert!(
        timeout_result.is_err(),
        "Client B should NOT receive session A's notification"
    );

    cancel.cancel();
}

#[tokio::test]
async fn server_sends_shutting_down_before_shutdown() {
    let temp = TempDir::new().unwrap();
    // Use run_leader_server directly with no_exit_on_disconnect=true so the server doesn't shut down when the client disconnects
    let sock_path = temp.path().join("test.sock");
    let (acp_tx, _acp_rx) = mpsc::unbounded_channel();
    let (_response_tx, response_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let client_count = Arc::new(AtomicUsize::new(0));
    let control_state = default_test_control_state(&sock_path);

    let cancel_clone = cancel.clone();
    let sock_clone = sock_path.clone();
    let cc = client_count.clone();
    tokio::spawn(async move {
        let _ = run_leader_server(
            sock_clone,
            acp_tx,
            response_rx,
            cancel_clone,
            true,
            cc,
            Arc::new(AtomicBool::new(false)),
            AgentActivity::default(),
            watch::channel(true).1,
            watch::channel(false).0,
            watch::channel(super::super::protocol::ShutdownReason::Manual).0,
            None, // use LEADER_VERSION constant
            control_state,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Connect and register a raw client
    let (mut reader, _writer) = connect_and_register(&sock_path, "test").await;

    // Cancel the server: this triggers broadcast_shutdown(Manual)
    cancel.cancel();

    // The first message is ShuttingDown
    let msg1: ServerMessage =
        tokio::time::timeout(Duration::from_secs(5), read_message(&mut reader))
            .await
            .expect("should receive ShuttingDown")
            .unwrap();
    match msg1 {
        ServerMessage::ShuttingDown { reason, delay_ms } => {
            assert_eq!(
                reason,
                super::super::protocol::ShutdownReason::Manual,
                "Reason should be Manual"
            );
            assert_eq!(delay_ms, 0, "delay_ms should be 0 (immediate shutdown)");
        }
        other => panic!("Expected ShuttingDown, got {:?}", other),
    }

    // The second message is Shutdown (after the grace period)
    let msg2: ServerMessage =
        tokio::time::timeout(Duration::from_secs(5), read_message(&mut reader))
            .await
            .expect("should receive Shutdown")
            .unwrap();
    assert!(
        matches!(msg2, ServerMessage::Shutdown),
        "Expected Shutdown, got {:?}",
        msg2
    );
}

#[tokio::test]
async fn agent_busy_set_when_request_forwarded() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("busy_test.sock");
    let mut handle = spawn_leader_server(sock_path.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert!(
        !handle.agent_busy.load(Ordering::Relaxed),
        "agent_busy should be false initially"
    );

    // Connect a client and send a request
    let stream = LeaderStream::connect(&sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "test".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();

    // Send a request (has method and id)
    write_message(
        &mut writer,
        &ClientMessage::Acp {
            payload: r#"{"jsonrpc":"2.0","method":"test/ping","id":1}"#.into(),
        },
    )
    .await
    .unwrap();

    // Read it from the server side so we know it's been processed
    let forwarded = handle.acp_rx.recv().await.unwrap();
    assert!(forwarded.contains("test/ping"));

    assert!(
        handle.agent_busy.load(Ordering::Relaxed),
        "agent_busy should be true after forwarding a request"
    );

    handle.cancel.cancel();
}

#[tokio::test]
async fn agent_busy_cleared_when_response_received() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("busy_clear.sock");
    let mut handle = spawn_leader_server(sock_path.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Connect and register
    let stream = LeaderStream::connect(&sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "test".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();

    // Send a request
    write_message(
        &mut writer,
        &ClientMessage::Acp {
            payload: r#"{"jsonrpc":"2.0","method":"test/ping","id":42}"#.into(),
        },
    )
    .await
    .unwrap();

    // Read the forwarded request and extract the namespaced ID
    let forwarded = handle.acp_rx.recv().await.unwrap();
    let json: serde_json::Value = serde_json::from_str(&forwarded).unwrap();
    let namespaced_id = json["id"].as_str().unwrap().to_string();

    assert!(handle.agent_busy.load(Ordering::Relaxed));

    // Send a response back with the namespaced ID
    let response = format!(
        r#"{{"jsonrpc":"2.0","result":{{"ok":true}},"id":"{}"}}"#,
        namespaced_id
    );
    handle.response_tx.send(response).unwrap();

    // Read the response on the client side
    let client_resp: ServerMessage = read_message(&mut reader).await.unwrap();
    assert!(matches!(client_resp, ServerMessage::Acp { .. }));

    // Give a small window for the server loop to process
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !handle.agent_busy.load(Ordering::Relaxed),
        "agent_busy should be false after response is routed"
    );

    handle.cancel.cancel();
}

#[tokio::test]
async fn agent_busy_tracks_multiple_pending_requests() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("busy_multi.sock");
    let mut handle = spawn_leader_server(sock_path.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Connect and register
    let stream = LeaderStream::connect(&sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "test".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();

    // Send two requests
    write_message(
        &mut writer,
        &ClientMessage::Acp {
            payload: r#"{"jsonrpc":"2.0","method":"test/a","id":1}"#.into(),
        },
    )
    .await
    .unwrap();
    write_message(
        &mut writer,
        &ClientMessage::Acp {
            payload: r#"{"jsonrpc":"2.0","method":"test/b","id":2}"#.into(),
        },
    )
    .await
    .unwrap();

    // Read both forwarded requests
    let fwd1 = handle.acp_rx.recv().await.unwrap();
    let fwd2 = handle.acp_rx.recv().await.unwrap();
    let id1 = serde_json::from_str::<serde_json::Value>(&fwd1).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let id2 = serde_json::from_str::<serde_json::Value>(&fwd2).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    assert!(handle.agent_busy.load(Ordering::Relaxed));

    // Respond to first request: still busy (one pending)
    handle
        .response_tx
        .send(format!(
            r#"{{"jsonrpc":"2.0","result":{{}},"id":"{}"}}"#,
            id1
        ))
        .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        handle.agent_busy.load(Ordering::Relaxed),
        "agent_busy should still be true with one request pending"
    );

    // Respond to second request: now idle
    handle
        .response_tx
        .send(format!(
            r#"{{"jsonrpc":"2.0","result":{{}},"id":"{}"}}"#,
            id2
        ))
        .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !handle.agent_busy.load(Ordering::Relaxed),
        "agent_busy should be false after all responses received"
    );

    handle.cancel.cancel();
}

#[tokio::test]
async fn agent_busy_clears_when_client_disconnects_mid_request() {
    // agent_busy must clear even when the originating client disconnected before the response arrives
    // The server still decrements pending_requests when routing the response, even though the client is gone
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("busy_disconnect.sock");

    let (acp_tx, mut acp_rx) = mpsc::unbounded_channel();
    let (response_tx, response_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let client_count = Arc::new(AtomicUsize::new(0));
    let agent_busy = Arc::new(AtomicBool::new(false));
    let control_state = default_test_control_state(&sock_path);

    let sock_clone = sock_path.clone();
    let cancel_clone = cancel.clone();
    let count_clone = client_count.clone();
    let busy_clone = agent_busy.clone();
    tokio::spawn(async move {
        let _ = run_leader_server(
            sock_clone,
            acp_tx,
            response_rx,
            cancel_clone,
            true, // no_exit_on_disconnect
            count_clone,
            busy_clone,
            AgentActivity::default(),
            watch::channel(true).1,
            watch::channel(false).0,
            watch::channel(super::super::protocol::ShutdownReason::Manual).0,
            None, // use LEADER_VERSION constant
            control_state,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Connect, register, send a request, then disconnect
    let namespaced_id = {
        let stream = LeaderStream::connect(&sock_path).await.unwrap();
        let (mut reader, mut writer) = tokio::io::split(stream);
        write_message(
            &mut writer,
            &ClientMessage::Register {
                client_type: "test".into(),
                mode: ClientMode::Stdio,
                capabilities: ClientCapabilities::default(),
            },
        )
        .await
        .unwrap();
        let _: ServerMessage = read_message(&mut reader).await.unwrap();

        // Send a request
        write_message(
            &mut writer,
            &ClientMessage::Acp {
                payload: r#"{"jsonrpc":"2.0","method":"test/slow","id":1}"#.into(),
            },
        )
        .await
        .unwrap();

        // Read the forwarded request to get the namespaced ID
        let forwarded = acp_rx.recv().await.unwrap();
        let json: serde_json::Value = serde_json::from_str(&forwarded).unwrap();
        let id = json["id"].as_str().unwrap().to_string();

        assert!(
            agent_busy.load(Ordering::Relaxed),
            "should be busy after request"
        );

        // Disconnect the client (stream is dropped here)
        write_message(&mut writer, &ClientMessage::Disconnect)
            .await
            .unwrap();

        id
    };

    // Wait for disconnect to be processed
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert!(
        agent_busy.load(Ordering::Relaxed),
        "agent_busy should still be true after client disconnect (request still pending)"
    );

    // Now the "agent" sends back a response for the disconnected client's request
    response_tx
        .send(format!(
            r#"{{"jsonrpc":"2.0","result":{{"done":true}},"id":"{}"}}"#,
            namespaced_id
        ))
        .unwrap();

    // Wait for the server to process it
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert!(
        !agent_busy.load(Ordering::Relaxed),
        "agent_busy should be false after response arrives (even though client disconnected)"
    );

    cancel.cancel();
}

/// Regression: a bounded(256) client channel with try_send silently dropped notifications during session replay bursts.
/// The channel is now unbounded so bursts cannot drop.
#[tokio::test]
async fn high_throughput_replay_no_drops() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    let (mut reader, mut writer) = connect_and_register(&sock_path, "fuigo-tui").await;

    let load_req =
        r#"{"jsonrpc":"2.0","method":"session/load","id":1,"params":{"session_id":"sess_replay"}}"#;
    write_message(
        &mut writer,
        &ClientMessage::Acp {
            payload: load_req.into(),
        },
    )
    .await
    .unwrap();
    // Complete the load so the client leaves the buffering window, then drain the load response so the count below only tallies the notifications
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    const REPLAY_COUNT: usize = 500;
    for i in 0..REPLAY_COUNT {
        let notification = format!(
            r#"{{"jsonrpc":"2.0","method":"session/notification","params":{{"session_id":"sess_replay","updates":[{{"type":"message_start","message_id":"msg_{i}"}}]}}}}"#,
        );
        response_tx.send(notification).unwrap();
    }

    let mut received = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline - tokio::time::Instant::now();
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, read_message::<_, ServerMessage>(&mut reader)).await {
            Ok(Ok(ServerMessage::Acp { .. })) => {
                received += 1;
                if received == REPLAY_COUNT {
                    break;
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
    }

    assert_eq!(
        received, REPLAY_COUNT,
        "All {REPLAY_COUNT} replay notifications must arrive, got {received}"
    );

    cancel.cancel();
}

/// The agent learns which connection an `initialize` came from, and that the connection is gone.
#[tokio::test]
async fn initialized_client_is_named_to_the_agent_and_reported_gone() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("test.sock");
    let (acp_tx, mut acp_rx) = mpsc::unbounded_channel();
    let (_response_tx, response_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let control_state = default_test_control_state(&sock_path);

    let sock_clone = sock_path.clone();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        let _ = run_leader_server(
            sock_clone,
            acp_tx,
            response_rx,
            cancel_clone,
            true,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
            AgentActivity::default(),
            watch::channel(true).1,
            watch::channel(false).0,
            watch::channel(super::super::protocol::ShutdownReason::Manual).0,
            None, // use LEADER_VERSION constant
            control_state,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (reader, mut writer) = connect_and_register(&sock_path, "test-client").await;
    let msg = r#"{"jsonrpc":"2.0","method":"initialize","id":1,"params":{"protocolVersion":1,"_meta":{"fuigo/postTurnDisplay":true,"fuigo/leaderConnectionId":999}}}"#;
    write_message(
        &mut writer,
        &ClientMessage::Acp {
            payload: msg.into(),
        },
    )
    .await
    .unwrap();
    let mut next = async || {
        let line = tokio::time::timeout(Duration::from_secs(5), acp_rx.recv())
            .await
            .expect("the agent should be told")
            .expect("channel should not be closed");
        serde_json::from_str::<serde_json::Value>(&line).expect("should be valid JSON")
    };
    let init = next().await;
    let connection = init["params"]["_meta"]["fuigo/leaderConnectionId"].clone();
    assert!(
        connection.is_u64() && connection != 999,
        "stamped by the leader: {init}"
    );
    assert_eq!(init["params"]["_meta"]["fuigo/postTurnDisplay"], true);

    write_message(&mut writer, &ClientMessage::Disconnect)
        .await
        .unwrap();
    drop((reader, writer));
    let gone = next().await;
    assert_eq!(
        gone["method"].as_str().and_then(|m| m.strip_prefix('_')),
        Some(InternalMethod::ClientGone.name()),
    );
    assert_eq!(gone["params"]["connectionId"], connection);
    cancel.cancel();
}

/// When a client disconnects after interacting with a session, the server sends an `fuigo/internal/evict_sessions` notification through acp_tx.
/// The agent uses it to release session memory.
#[tokio::test]
async fn evict_sessions_notification_on_disconnect() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("test.sock");
    let (acp_tx, mut acp_rx) = mpsc::unbounded_channel();
    let (_response_tx, response_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let control_state = default_test_control_state(&sock_path);

    let sock_clone = sock_path.clone();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        let _ = run_leader_server(
            sock_clone,
            acp_tx,
            response_rx,
            cancel_clone,
            true,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
            AgentActivity::default(),
            watch::channel(true).1,
            watch::channel(false).0,
            watch::channel(super::super::protocol::ShutdownReason::Manual).0,
            None, // use LEADER_VERSION constant
            control_state,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Connect, register, and interact with a session so session_owners is populated.
    let (mut _reader, mut writer) = connect_and_register(&sock_path, "test-client").await;

    let msg = r#"{"jsonrpc":"2.0","method":"session/load","id":1,"params":{"sessionId":"sess-evict-test"}}"#;
    write_message(
        &mut writer,
        &ClientMessage::Acp {
            payload: msg.into(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Drain the forwarded ACP message from the channel.
    let _ = acp_rx.recv().await;

    // Disconnect the client.
    write_message(&mut writer, &ClientMessage::Disconnect)
        .await
        .unwrap();
    drop(_reader);
    drop(writer);
    tokio::time::sleep(Duration::from_millis(100)).await;

    // The server sent an eviction notification through acp_tx
    let eviction_msg = tokio::time::timeout(Duration::from_secs(1), acp_rx.recv())
        .await
        .expect("should receive eviction notification")
        .expect("channel should not be closed");

    let json: serde_json::Value =
        serde_json::from_str(&eviction_msg).expect("should be valid JSON");
    assert_eq!(
        json["method"].as_str().and_then(|m| m.strip_prefix('_')),
        Some(InternalMethod::EvictSessions.name()),
    );
    let session_ids = json["params"]["sessionIds"]
        .as_array()
        .expect("sessionIds should be an array");
    assert!(
        session_ids
            .iter()
            .any(|v| v.as_str() == Some("sess-evict-test")),
        "eviction should include the session we interacted with, got: {session_ids:?}"
    );

    cancel.cancel();
}

/// When a client disconnects without interacting with any sessions, no eviction notification is sent.
#[tokio::test]
async fn no_eviction_when_client_has_no_sessions() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("test.sock");
    let (acp_tx, mut acp_rx) = mpsc::unbounded_channel();
    let (_response_tx, response_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let control_state = default_test_control_state(&sock_path);

    let sock_clone = sock_path.clone();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        let _ = run_leader_server(
            sock_clone,
            acp_tx,
            response_rx,
            cancel_clone,
            true,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
            AgentActivity::default(),
            watch::channel(true).1,
            watch::channel(false).0,
            watch::channel(super::super::protocol::ShutdownReason::Manual).0,
            None, // use LEADER_VERSION constant
            control_state,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Connect, register, but do NOT send any session-related messages.
    let (mut _reader, mut writer) = connect_and_register(&sock_path, "idle-client").await;

    // Disconnect.
    write_message(&mut writer, &ClientMessage::Disconnect)
        .await
        .unwrap();
    drop(_reader);
    drop(writer);
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(
        acp_rx.try_recv().is_err(),
        "no eviction notification should be sent for clients with no sessions"
    );

    cancel.cancel();
}

// =========================================================================
// Multi-client broadcast routing
// =========================================================================

/// Read the next `ServerMessage::Acp` payload for a client, ignoring other server messages, with a short deadline.
/// Returns `None` on timeout.
async fn next_acp_payload(reader: &mut tokio::io::ReadHalf<LeaderStream>) -> Option<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
    loop {
        let remaining = deadline - tokio::time::Instant::now();
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, read_message::<_, ServerMessage>(reader)).await {
            Ok(Ok(ServerMessage::Acp { payload })) => return Some(payload),
            Ok(Ok(_)) => continue,
            Ok(Err(_)) | Err(_) => return None,
        }
    }
}

/// Drain up to a few ACP payloads looking for one containing `needle`.
/// Returns it if found within the window, else `None` (so a "must NOT receive" assertion can use `.is_none()`).
async fn next_acp_payload_matching(
    reader: &mut tokio::io::ReadHalf<LeaderStream>,
    needle: &str,
) -> Option<String> {
    for _ in 0..8 {
        match next_acp_payload(reader).await {
            Some(p) if p.contains(needle) => return Some(p),
            Some(_) => continue,
            None => return None,
        }
    }
    None
}

async fn load_session(writer: &mut tokio::io::WriteHalf<LeaderStream>, session_id: &str) {
    let msg = format!(
        r#"{{"jsonrpc":"2.0","method":"session/load","id":1,"params":{{"sessionId":"{session_id}"}}}}"#
    );
    write_message(writer, &ClientMessage::Acp { payload: msg })
        .await
        .unwrap();
}

/// As [`load_session`], presenting the reconnect token the leader issued to this session's owner (a reconnecting pager does).
async fn load_session_with_token(
    writer: &mut tokio::io::WriteHalf<LeaderStream>,
    session_id: &str,
    token: &str,
) {
    let msg = format!(
        r#"{{"jsonrpc":"2.0","method":"session/load","id":1,"params":{{"sessionId":"{session_id}","_meta":{{"fuigo/leaderReconnectToken":"{token}"}}}}}}"#
    );
    write_message(writer, &ClientMessage::Acp { payload: msg })
        .await
        .unwrap();
}

/// The reconnect token in a load/new response the leader sent to the session's owner.
fn reconnect_token_in(payload: &str) -> String {
    let json: serde_json::Value = serde_json::from_str(payload).unwrap();
    json["result"]["_meta"]["fuigo/leaderReconnectToken"]
        .as_str()
        .expect("the owner's response carries a reconnect token")
        .to_string()
}

/// Regression for the race where live traffic beats replay.
/// A live `session/notification` arriving WHILE a viewer's `session/load` is in flight must be BUFFERED, then flushed in order AFTER the response.
/// Delivering it early would raise the client's highest-seen eventId, so the lower-eventId replay that follows would be deduped away.
#[tokio::test]
async fn live_broadcast_during_load_is_buffered_then_flushed_after_response() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    let (mut reader, mut writer) = connect_and_register(&sock_path, "viewer").await;

    // Begin a load but do NOT respond yet, so the client is mid-load
    // Read the forwarded request to learn its namespaced id for the response later
    load_session(&mut writer, "sess-buf").await;
    let forwarded = tokio::time::timeout(Duration::from_secs(1), acp_rx.recv())
        .await
        .expect("timed out waiting for forwarded load")
        .expect("agent channel closed");
    let load_id = serde_json::from_str::<serde_json::Value>(&forwarded)
        .unwrap()
        .get("id")
        .cloned()
        .unwrap();

    // A live broadcast arrives during the load window.
    let live = r#"{"jsonrpc":"2.0","method":"session/notification","params":{"sessionId":"sess-buf","updates":[{"type":"message_start","message_id":"live1"}]}}"#;
    response_tx.send(live.to_string()).unwrap();

    // It must be buffered: the client receives nothing before its response.
    let early = tokio::time::timeout(
        Duration::from_millis(250),
        read_message::<_, ServerMessage>(&mut reader),
    )
    .await;
    assert!(
        early.is_err(),
        "live broadcast must be buffered until the load response, got {early:?}"
    );

    // Send the load response: it flushes the buffered live notification
    let response = serde_json::json!({
        "jsonrpc": "2.0",
        "id": load_id,
        "result": { "models": [] },
    });
    response_tx.send(response.to_string()).unwrap();

    // Order must be: load response first, then the buffered live notif.
    let first = next_acp_payload(&mut reader).await;
    assert!(
        first.as_deref().is_some_and(|p| p.contains("\"models\"")),
        "first message after load must be the load response, got {first:?}"
    );
    let second = next_acp_payload(&mut reader).await;
    assert!(
        second.as_deref().is_some_and(|p| p.contains("live1")),
        "buffered live notif must arrive (in order) after the load response, got {second:?}"
    );

    cancel.cancel();
}

/// Two clients load the same session.
/// A `session/notification` (no `id`) must reach BOTH, while a reverse-request (`id` and `method`) reaches ONLY the driver.
/// The second client's `session/load` must not black out the first: it joins, it does not steal.
#[tokio::test]
async fn two_clients_one_session_broadcast_and_driver() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    // Client A loads first and becomes driver
    // Complete the load (echo a load response) so A leaves the buffering window and receives live broadcasts
    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-multi").await;
    complete_load(&mut acp_rx, &response_tx).await;
    // Drain A's load response so the broadcast assertion below reads the notif.
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Client B loads second and joins as subscriber (does not steal)
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    load_session(&mut writer_b, "sess-multi").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_b).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // A plain notification fans out to both subscribers.
    let notif = r#"{"jsonrpc":"2.0","method":"session/notification","params":{"sessionId":"sess-multi","updates":[{"type":"message_start","message_id":"m1"}]}}"#;
    response_tx.send(notif.to_string()).unwrap();

    let got_a = next_acp_payload(&mut reader_a).await;
    let got_b = next_acp_payload(&mut reader_b).await;
    assert!(
        got_a.as_deref().is_some_and(|p| p.contains("m1")),
        "client A must receive the broadcast notification, got {got_a:?}"
    );
    assert!(
        got_b.as_deref().is_some_and(|p| p.contains("m1")),
        "client B must receive the broadcast notification (no blackout), got {got_b:?}"
    );

    // A NON-interaction reverse-request (has both id and method) goes to the driver (A) only
    // (Interaction reverse-requests are shared; see `interaction_request_broadcasts_to_all_subscribers`.)
    let req = r#"{"jsonrpc":"2.0","id":42,"method":"fs/read_text_file","params":{"sessionId":"sess-multi","path":"/tmp/x"}}"#;
    response_tx.send(req.to_string()).unwrap();

    let req_a = next_acp_payload(&mut reader_a).await;
    let req_b = next_acp_payload(&mut reader_b).await;
    assert!(
        req_a
            .as_deref()
            .is_some_and(|p| p.contains("read_text_file")),
        "driver A must receive the reverse-request, got {req_a:?}"
    );
    assert!(
        req_b.is_none(),
        "non-driver B must NOT receive the reverse-request, got {req_b:?}"
    );

    cancel.cancel();
}

/// A `fuigo/scheduled_task_inject_prompt` (cron `/loop` fire) must be routed to the SINGLE session driver, not fanned out to every subscriber.
/// If it broadcast, each dashboard would enqueue and try to drive the same cron turn (phantom `#N` queue rows, competing drivers, stuck turns).
/// The other clients render the resulting turn from the broadcast deltas.
#[tokio::test]
async fn scheduled_task_inject_prompt_routes_to_driver_only() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    // Client A loads first and becomes driver
    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-cron").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Client B loads second and joins as subscriber (does not steal driver)
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    load_session(&mut writer_b, "sess-cron").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_b).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // The agent fires a scheduled task, producing an inject_prompt notification in the real gateway-WRAPPED wire form
    // That form (`_fuigo/...` top-level, nested method and params) is the shape that previously fell through to broadcast
    let inject = r#"{"method":"_fuigo/scheduled_task_inject_prompt","params":{"method":"fuigo/scheduled_task_inject_prompt","params":{"sessionId":"sess-cron","taskId":"task-1","prompt":"echo hello","humanSchedule":"every 1m"}}}"#;
    response_tx.send(inject.to_string()).unwrap();

    let got_a = next_acp_payload(&mut reader_a).await;
    let got_b = next_acp_payload(&mut reader_b).await;
    assert!(
        got_a
            .as_deref()
            .is_some_and(|p| p.contains("scheduled_task_inject_prompt")),
        "driver A must receive the cron inject_prompt, got {got_a:?}"
    );
    assert!(
        got_b.is_none(),
        "non-driver B must NOT receive the cron inject_prompt, got {got_b:?}"
    );

    cancel.cancel();
}

/// 1.0.30 (Windows check D1): every request a client answers on a session's behalf (permission, `ask_user_question`,
/// plan approval, MCP elicitation, `fs/*`) goes to the session's OWNER only, and only the owner's answer reaches the agent.
/// Before, the modals were shared (first answer wins): a second window attached in always-approve answered the owner's
/// permission request itself.
#[tokio::test]
async fn session_requests_go_to_the_owner_only_and_only_its_answer_counts() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-int").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // B attaches the same session (foreign: A owns it).
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    load_session(&mut writer_b, "sess-int").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_b).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let requests = [
        (
            501,
            "request_permission",
            r#"{"jsonrpc":"2.0","id":501,"method":"session/request_permission","params":{"sessionId":"sess-int","toolCall":{"toolCallId":"tc-p"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}"#,
        ),
        (
            502,
            "ask_user_question",
            r#"{"jsonrpc":"2.0","id":502,"method":"_fuigo/ask_user_question","params":{"method":"fuigo/ask_user_question","params":{"sessionId":"sess-int","toolCallId":"tc-q","questions":[]}}}"#,
        ),
        (
            503,
            "exit_plan_mode",
            r#"{"jsonrpc":"2.0","id":503,"method":"_fuigo/exit_plan_mode","params":{"method":"fuigo/exit_plan_mode","params":{"sessionId":"sess-int","toolCallId":"tc-x"}}}"#,
        ),
        (
            504,
            "mcp/elicit",
            r#"{"jsonrpc":"2.0","id":504,"method":"_fuigo/mcp/elicit","params":{"method":"fuigo/mcp/elicit","params":{"sessionId":"sess-int","message":"token?"}}}"#,
        ),
        (
            505,
            "read_text_file",
            r#"{"jsonrpc":"2.0","id":505,"method":"fs/read_text_file","params":{"sessionId":"sess-int","path":"/tmp/x"}}"#,
        ),
    ];
    for (id, needle, req) in requests {
        response_tx.send(req.to_string()).unwrap();
        assert!(
            next_acp_payload_matching(&mut reader_a, needle)
                .await
                .is_some(),
            "the owner A must receive {needle}"
        );
        assert!(
            next_acp_payload_matching(&mut reader_b, needle)
                .await
                .is_none(),
            "non-owner B must NOT receive {needle}"
        );
        // B answers anyway (an always-approve window would): dropped, never reaches the agent.
        send_answer(&mut writer_b, id, "B-ANSWER").await;
        assert!(
            forwarded_matching(&mut acp_rx, "B-ANSWER").await.is_none(),
            "a non-owner's answer to {needle} must never reach the agent"
        );
        // The owner's answer counts.
        send_answer(&mut writer_a, id, "A-ANSWER").await;
        assert!(
            forwarded_matching(&mut acp_rx, "A-ANSWER").await.is_some(),
            "the owner's answer to {needle} must reach the agent"
        );
    }

    cancel.cancel();
}

/// Answer the agent's request `id` from a client, with `marker` in the result.
async fn send_answer(writer: &mut tokio::io::WriteHalf<LeaderStream>, id: u64, marker: &str) {
    let msg = format!(
        r#"{{"jsonrpc":"2.0","id":{id},"result":{{"outcome":{{"outcome":"selected","optionId":"allow"}},"marker":"{marker}"}}}}"#
    );
    write_message(writer, &ClientMessage::Acp { payload: msg })
        .await
        .unwrap();
}

/// The next line the leader forwarded to the agent that contains `needle`, within a short deadline.
async fn forwarded_matching(
    acp_rx: &mut mpsc::UnboundedReceiver<String>,
    needle: &str,
) -> Option<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(400);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, acp_rx.recv()).await {
            Ok(Some(line)) if line.contains(needle) => return Some(line),
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => return None,
        }
    }
}

/// A window that attaches WHILE an interaction is pending gets it only when it is the session's owner: a non-owner
/// late joiner neither sees nor answers it; the owner reloading the session gets the cached modal again.
#[tokio::test]
async fn pending_interaction_replayed_to_the_owner_only() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-int").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let a_reply = next_acp_payload(&mut reader_a)
        .await
        .expect("A's load response");
    let a_token = reconnect_token_in(&a_reply);
    tokio::time::sleep(Duration::from_millis(30)).await;

    let req = r#"{"jsonrpc":"2.0","id":601,"method":"session/request_permission","params":{"sessionId":"sess-int","toolCall":{"toolCallId":"tc-late"},"options":[]}}"#;
    response_tx.send(req.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "request_permission").await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // B attaches LATE as a non-owner: no replay, and its answer does not count.
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    load_session(&mut writer_b, "sess-int").await;
    complete_load(&mut acp_rx, &response_tx).await;
    assert!(
        next_acp_payload_matching(&mut reader_b, "request_permission")
            .await
            .is_none(),
        "a non-owner late joiner must not receive the pending permission request"
    );
    send_answer(&mut writer_b, 601, "B-ANSWER").await;
    assert!(forwarded_matching(&mut acp_rx, "B-ANSWER").await.is_none());

    // The owner reloads (same window): the pending modal is replayed to it and its answer counts.
    load_session_with_token(&mut writer_a, "sess-int", &a_token).await;
    complete_load(&mut acp_rx, &response_tx).await;
    let replay = next_acp_payload_matching(&mut reader_a, "request_permission")
        .await
        .expect("the owner's reload must replay the still-pending modal");
    let replay: serde_json::Value = serde_json::from_str(&replay).unwrap();
    assert_eq!(replay["params"]["_meta"]["isReplay"], true);
    send_answer(&mut writer_a, 601, "A-ANSWER").await;
    assert!(forwarded_matching(&mut acp_rx, "A-ANSWER").await.is_some());

    cancel.cancel();
}

/// Like [`connect_and_register`] but also returns the server-assigned `ClientId` (needed to address targeted replay payloads at the client).
async fn connect_register_get_id(
    sock_path: &std::path::Path,
    client_type: &str,
) -> (
    tokio::io::ReadHalf<LeaderStream>,
    tokio::io::WriteHalf<LeaderStream>,
    ClientId,
) {
    let stream = LeaderStream::connect(sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: client_type.into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();
    let msg: ServerMessage = read_message(&mut reader).await.unwrap();
    let ServerMessage::Registered { client_id, .. } = msg else {
        panic!("expected Registered, got {msg:?}");
    };
    (reader, writer, ClientId(client_id))
}

/// A client that reattaches AFTER a subagent spawned is backfilled into the child route when its parent `session/load` response lands.
/// The parent-to-child index survives the disconnect eviction, which only empties subscriber sets.
/// Live child updates therefore resume without a replayed spawn line.
/// Driver inheritance is pinned too: a driver-only child reverse-request must reach the reattached client.
#[tokio::test]
async fn reattached_client_backfilled_into_child_routes() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    // A attaches and a subagent spawns LIVE: the child route is the snapshot {A}, and the index gains the edge sess-sub to child-sub
    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-sub").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let a_reply = next_acp_payload(&mut reader_a)
        .await
        .expect("A's load response");
    let a_token = reconnect_token_in(&a_reply);
    tokio::time::sleep(Duration::from_millis(30)).await;

    let spawned_live = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-sub","update":{"sessionUpdate":"subagent_spawned","child_session_id":"child-sub"}}}"#;
    response_tx.send(spawned_live.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_a, "subagent_spawned")
            .await
            .is_some(),
        "sanity: A receives the live spawn"
    );

    // A disconnects: subscriber sets are emptied and evicted; the index edge stays
    drop(reader_a);
    drop(writer_a);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // A2 reconnects and reloads the parent, presenting A's reconnect token (the departed owner is not replaced by a tokenless
    // loader: it would be foreign for the grace window, even when A was the only subscriber)
    // No replayed spawn line is sent, so receiving child updates proves the response-time BACKFILL (not replay registration)
    let (mut reader_a2, mut writer_a2) = connect_and_register(&sock_path, "client-a").await;
    load_session_with_token(&mut writer_a2, "sess-sub", &a_token).await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a2).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let child_live = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"child-sub","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"CHILD_LIVE_DELTA"}}}}"#;
    response_tx.send(child_live.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_a2, "CHILD_LIVE_DELTA")
            .await
            .is_some(),
        "live child updates must reach the reattached client via backfill"
    );

    // Backfill also re-seeded the child driver (the parent driver is A2), so a driver-only child reverse-request routes to A2 instead of dropping
    let child_reverse = r#"{"jsonrpc":"2.0","id":777,"method":"fuigo/child_thing","params":{"sessionId":"child-sub"}}"#;
    response_tx.send(child_reverse.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_a2, "child_thing")
            .await
            .is_some(),
        "child reverse-requests must reach the backfilled driver"
    );

    cancel.cancel();
}

/// A loading client receives the child route from the targeted REPLAYED `subagent_spawned` alone.
/// This is the fresh-leader relaunch case: no live spawn ever crossed this server, the index is empty, and only replay lines describe the subagent.
#[tokio::test]
async fn replayed_spawn_registers_child_route_for_loading_client() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    let (mut reader_a, mut writer_a, a_id) = connect_register_get_id(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-fresh").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let spawned_replay = format!(
        r#"{{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{{"sessionId":"sess-fresh","_meta":{{"isReplay":true,"fuigo/leaderClientId":{}}},"update":{{"sessionUpdate":"subagent_spawned","child_session_id":"child-fresh"}}}}}}"#,
        a_id.0
    );
    response_tx.send(spawned_replay).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_a, "subagent_spawned")
            .await
            .is_some(),
        "the replayed spawn row reaches the loading client"
    );

    let child_live = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"child-fresh","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"CHILD_FRESH_DELTA"}}}}"#;
    response_tx.send(child_live.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_a, "CHILD_FRESH_DELTA")
            .await
            .is_some(),
        "the replayed spawn must register the live child route"
    );

    cancel.cancel();
}

/// A client that attaches to the parent while another client already holds a live child route is backfilled into that route.
/// Child sets are snapshots taken at spawn time, so joining the parent must join its descendants.
#[tokio::test]
async fn late_attacher_backfilled_into_existing_child_routes() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-sub2").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // A live spawn while only A subscribes makes the child route the snapshot {A}
    let spawned_live = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-sub2","update":{"sessionUpdate":"subagent_spawned","child_session_id":"child-sub2"}}}"#;
    response_tx.send(spawned_live.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "subagent_spawned").await;

    // B attaches AFTER the spawn.
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    load_session(&mut writer_b, "sess-sub2").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_b).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let child_live = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"child-sub2","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"CHILD_LIVE_DELTA2"}}}}"#;
    response_tx.send(child_live.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_a, "CHILD_LIVE_DELTA2")
            .await
            .is_some(),
        "A (in the spawn-time snapshot) still receives child updates"
    );
    assert!(
        next_acp_payload_matching(&mut reader_b, "CHILD_LIVE_DELTA2")
            .await
            .is_some(),
        "the late attacher must be backfilled into the child route"
    );

    cancel.cancel();
}

/// A replayed `subagent_finished` unsubscribes ONLY its target client.
/// Another client's live child route must survive one client's history replay (full teardown is reserved for the LIVE finish).
#[tokio::test]
async fn replayed_finished_does_not_tear_down_live_child_route() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    // A holds the live child route.
    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-tear").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let spawned_live = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-tear","update":{"sessionUpdate":"subagent_spawned","child_session_id":"child-tear"}}}"#;
    response_tx.send(spawned_live.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "subagent_spawned").await;

    // B attaches (backfilled into the child route), then its replay contains a finished line for the child, so B alone is unsubscribed
    let (mut reader_b, mut writer_b, b_id) = connect_register_get_id(&sock_path, "client-b").await;
    load_session(&mut writer_b, "sess-tear").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_b).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let finished_replay = format!(
        r#"{{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{{"sessionId":"sess-tear","_meta":{{"isReplay":true,"fuigo/leaderClientId":{}}},"update":{{"sessionUpdate":"subagent_finished","child_session_id":"child-tear"}}}}}}"#,
        b_id.0
    );
    response_tx.send(finished_replay).unwrap();
    let _ = next_acp_payload_matching(&mut reader_b, "subagent_finished").await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let child_live = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"child-tear","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"CHILD_TEAR_DELTA"}}}}"#;
    response_tx.send(child_live.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_a, "CHILD_TEAR_DELTA")
            .await
            .is_some(),
        "A's live child route must survive B's replayed finished"
    );
    assert!(
        next_acp_payload_matching(&mut reader_b, "CHILD_TEAR_DELTA")
            .await
            .is_none(),
        "B was unsubscribed by ITS replayed finished"
    );

    cancel.cancel();
}

/// Backfill walks the index depth-first: a nested child (spawned under a CHILD session) is also joined when a client attaches to the root parent.
#[tokio::test]
async fn backfill_covers_nested_children() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-nest").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Child under parent, grandchild under child (live broadcasts)
    let spawned_child = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-nest","update":{"sessionUpdate":"subagent_spawned","child_session_id":"child-nest"}}}"#;
    response_tx.send(spawned_child.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "subagent_spawned").await;
    let spawned_grandchild = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"child-nest","update":{"sessionUpdate":"subagent_spawned","child_session_id":"grandchild-nest"}}}"#;
    response_tx.send(spawned_grandchild.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "grandchild-nest").await;

    // A reattaches: backfill must cover BOTH levels.
    drop(reader_a);
    drop(writer_a);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (mut reader_a2, mut writer_a2) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a2, "sess-nest").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a2).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let grandchild_live = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"grandchild-nest","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"GRANDCHILD_DELTA"}}}}"#;
    response_tx.send(grandchild_live.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_a2, "GRANDCHILD_DELTA")
            .await
            .is_some(),
        "backfill must subscribe the client to nested descendants"
    );

    cancel.cancel();
}

/// Re-parenting on an INTERMEDIATE finish: root spawns A, A spawns B, both live.
/// A finishes LIVE while B keeps running.
/// A new client loading the ROOT must still be backfilled into B's live route.
/// `prune_child_route` promotes B onto A's parent so the forward-only root walk reaches it.
/// Without re-parenting the edge from root to A is gone and B's subtree is orphaned.
#[tokio::test]
async fn intermediate_finish_reparents_live_grandchild_for_root_backfill() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-rep").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Root spawns A, then A spawns B, both live
    let spawned_a = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-rep","update":{"sessionUpdate":"subagent_spawned","child_session_id":"child-a"}}}"#;
    response_tx.send(spawned_a.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "child-a").await;
    let spawned_b = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"child-a","update":{"sessionUpdate":"subagent_spawned","child_session_id":"grandchild-b"}}}"#;
    response_tx.send(spawned_b.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "grandchild-b").await;

    // Intermediate A finishes LIVE; B keeps running.
    let finished_a = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-rep","update":{"sessionUpdate":"subagent_finished","child_session_id":"child-a"}}}"#;
    response_tx.send(finished_a.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "subagent_finished").await;

    // A new client loads the ROOT.
    drop(reader_a);
    drop(writer_a);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (mut reader_a2, mut writer_a2) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a2, "sess-rep").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a2).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // B is still live: its delta must reach the reattached client.
    let grandchild_live = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"grandchild-b","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"LIVE_GRANDCHILD_AFTER_A_FINISH"}}}}"#;
    response_tx.send(grandchild_live.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_a2, "LIVE_GRANDCHILD_AFTER_A_FINISH")
            .await
            .is_some(),
        "an intermediate finish must re-parent the live grandchild so root backfill still reaches it"
    );

    cancel.cancel();
}

/// The LIVE `subagent_finished` still tears the route down globally and prunes the index.
/// After it, a reattaching client is NOT backfilled into the dead child (no leaked routes for finished subagents).
#[tokio::test]
async fn live_finished_prunes_index_so_reattach_skips_dead_child() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-dead").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let spawned_live = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-dead","update":{"sessionUpdate":"subagent_spawned","child_session_id":"child-dead"}}}"#;
    response_tx.send(spawned_live.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "subagent_spawned").await;
    let finished_live = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-dead","update":{"sessionUpdate":"subagent_finished","child_session_id":"child-dead"}}}"#;
    response_tx.send(finished_live.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "subagent_finished").await;

    drop(reader_a);
    drop(writer_a);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (mut reader_a2, mut writer_a2) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a2, "sess-dead").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a2).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // A stray update on the dead child must not reach A2 (it is relay-classified; the route and index entry are gone)
    let child_live = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"child-dead","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"DEAD_CHILD_DELTA"}}}}"#;
    response_tx.send(child_live.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_a2, "DEAD_CHILD_DELTA")
            .await
            .is_none(),
        "a finished child's route must not be resurrected by reattach"
    );

    cancel.cancel();
}

/// Symmetric twin of `live_finished_prunes_index_so_reattach_skips_dead_child` for the no-subscribers case.
/// The parent goes fully detached (every client disconnects, the index edge survives), THEN a live `subagent_finished` arrives.
/// It is relay-classified (no subscribers) and dropped, but it must still prune the index edge.
/// A reattaching client's `session/load` backfill then does not resurrect the dead child.
#[tokio::test]
async fn detached_live_finished_prunes_index_so_reattach_skips_dead_child() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-detach").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let spawned_live = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-detach","update":{"sessionUpdate":"subagent_spawned","child_session_id":"child-detach"}}}"#;
    response_tx.send(spawned_live.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "subagent_spawned").await;

    // Every client disconnects, so the parent goes fully detached
    // Eviction empties the subscriber/driver maps but keeps the `child_sessions` edge
    drop(reader_a);
    drop(writer_a);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // A live finish arrives while detached: relay-classified (no subscribers) and dropped, but it must still prune the dead child's edge
    let finished_live = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-detach","update":{"sessionUpdate":"subagent_finished","child_session_id":"child-detach"}}}"#;
    response_tx.send(finished_live.to_string()).unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    let (mut reader_a2, mut writer_a2) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a2, "sess-detach").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a2).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let child_live = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"child-detach","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"DETACHED_DEAD_CHILD_DELTA"}}}}"#;
    response_tx.send(child_live.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_a2, "DETACHED_DEAD_CHILD_DELTA")
            .await
            .is_none(),
        "a detached live finish must prune the edge — the dead child's route \
         must not be resurrected by reattach backfill"
    );

    cancel.cancel();
}

/// A loader disconnecting between a dead child's replayed spawn and replayed finish must not leak the index edge.
/// The orphan-drop arm still prunes when nothing holds the route, so a later attacher is not backfilled into the dead child.
#[tokio::test]
async fn mid_burst_disconnect_still_prunes_dead_child_route() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    let (mut reader_a, mut writer_a, a_id) = connect_register_get_id(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-leak").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let spawned_replay = format!(
        r#"{{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{{"sessionId":"sess-leak","_meta":{{"isReplay":true,"fuigo/leaderClientId":{}}},"update":{{"sessionUpdate":"subagent_spawned","child_session_id":"child-leak"}}}}}}"#,
        a_id.0
    );
    response_tx.send(spawned_replay).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "subagent_spawned").await;

    // Disconnect mid-burst: eviction empties the routes, the index edge stays
    // The dead child's replayed finish then arrives orphaned
    drop(reader_a);
    drop(writer_a);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let finished_replay = format!(
        r#"{{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{{"sessionId":"sess-leak","_meta":{{"isReplay":true,"fuigo/leaderClientId":{}}},"update":{{"sessionUpdate":"subagent_finished","child_session_id":"child-leak"}}}}}}"#,
        a_id.0
    );
    response_tx.send(finished_replay).unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    let (mut reader_a2, mut writer_a2) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a2, "sess-leak").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a2).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let child_live = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"child-leak","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"LEAKED_CHILD_DELTA"}}}}"#;
    response_tx.send(child_live.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_a2, "LEAKED_CHILD_DELTA")
            .await
            .is_none(),
        "an orphaned replayed finish must prune the edge — the dead child's \
         route must not be resurrected by reattach backfill"
    );

    cancel.cancel();
}

/// An ORPHANED replayed finish (its target already vanished) must leave a route other clients hold untouched.
/// The orphan branch prunes only when nothing holds the route.
/// If it always pruned, one dead client's stale replay burst could tear down A's live route.
#[tokio::test]
async fn orphaned_replayed_finished_leaves_held_route_untouched() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    // A holds the live child route.
    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-hold").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let spawned_live = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-hold","update":{"sessionUpdate":"subagent_spawned","child_session_id":"child-hold"}}}"#;
    response_tx.send(spawned_live.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "subagent_spawned").await;

    // B registers and vanishes; a replayed finish targeted at B arrives orphaned while A still holds the route
    let (reader_b, writer_b, b_id) = connect_register_get_id(&sock_path, "client-b").await;
    drop(reader_b);
    drop(writer_b);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let finished_replay = format!(
        r#"{{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{{"sessionId":"sess-hold","_meta":{{"isReplay":true,"fuigo/leaderClientId":{}}},"update":{{"sessionUpdate":"subagent_finished","child_session_id":"child-hold"}}}}}}"#,
        b_id.0
    );
    response_tx.send(finished_replay).unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    let child_live = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"child-hold","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"HELD_DELTA"}}}}"#;
    response_tx.send(child_live.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_a, "HELD_DELTA")
            .await
            .is_some(),
        "an orphaned replayed finish must not prune a route A still holds"
    );

    cancel.cancel();
}

/// A replayed spawn UNIONS the loading client into an existing live route.
/// If it regressed to the live arm's snapshot-replace, someone else's history replay would tear down the holder's route.
/// Symmetric twin of `replayed_finished_does_not_tear_down_live_child_route`.
#[tokio::test]
async fn replayed_spawn_unions_into_existing_live_route() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-union").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let spawned_live = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-union","update":{"sessionUpdate":"subagent_spawned","child_session_id":"child-union"}}}"#;
    response_tx.send(spawned_live.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "subagent_spawned").await;

    let (mut reader_b, mut writer_b, b_id) = connect_register_get_id(&sock_path, "client-b").await;
    load_session(&mut writer_b, "sess-union").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_b).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let spawned_replay = format!(
        r#"{{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{{"sessionId":"sess-union","_meta":{{"isReplay":true,"fuigo/leaderClientId":{}}},"update":{{"sessionUpdate":"subagent_spawned","child_session_id":"child-union"}}}}}}"#,
        b_id.0
    );
    response_tx.send(spawned_replay).unwrap();
    let _ = next_acp_payload_matching(&mut reader_b, "subagent_spawned").await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let child_live = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"child-union","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"UNION_DELTA"}}}}"#;
    response_tx.send(child_live.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_a, "UNION_DELTA")
            .await
            .is_some(),
        "A's live route must survive B's replayed spawn (union, not replace)"
    );
    assert!(
        next_acp_payload_matching(&mut reader_b, "UNION_DELTA")
            .await
            .is_some(),
        "B is in the route too"
    );

    cancel.cancel();
}

/// A replayed finish that removes the LAST subscriber prunes the route, driver, and index edge.
/// A later attacher must not be backfilled into a child whose finish was only ever observed via replay.
#[tokio::test]
async fn replayed_finished_last_subscriber_prunes_dead_child() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    // Fresh leader: A's replay is the only subscription path.
    let (mut reader_a, mut writer_a, a_id) = connect_register_get_id(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-last").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let spawned_replay = format!(
        r#"{{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{{"sessionId":"sess-last","_meta":{{"isReplay":true,"fuigo/leaderClientId":{}}},"update":{{"sessionUpdate":"subagent_spawned","child_session_id":"child-last"}}}}}}"#,
        a_id.0
    );
    response_tx.send(spawned_replay).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "subagent_spawned").await;
    let finished_replay = format!(
        r#"{{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{{"sessionId":"sess-last","_meta":{{"isReplay":true,"fuigo/leaderClientId":{}}},"update":{{"sessionUpdate":"subagent_finished","child_session_id":"child-last"}}}}}}"#,
        a_id.0
    );
    response_tx.send(finished_replay).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "subagent_finished").await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // B attaches: backfill must find no edge for the dead child.
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    load_session(&mut writer_b, "sess-last").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_b).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let child_live = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"child-last","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"LAST_DELTA"}}}}"#;
    response_tx.send(child_live.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_b, "LAST_DELTA")
            .await
            .is_none(),
        "the last-subscriber replayed finish must prune the edge"
    );
    assert!(
        next_acp_payload_matching(&mut reader_a, "LAST_DELTA")
            .await
            .is_none(),
        "A was unsubscribed by its own replayed finish"
    );

    cancel.cancel();
}

/// Isolates the REQUEST-side backfill call site: it subscribes the loader to live children the moment the `session/load` request passes through.
/// A child delta arriving MID-LOAD (post-request, pre-response) is then delivered instead of dropped for having no subscriber.
/// With only the response-side site the delta would be lost before the response lands.
#[tokio::test]
async fn mid_load_child_delta_reaches_loader_via_request_side_backfill() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    // Seed the index: A spawns the child live, then leaves.
    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-midload").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let spawned_live = r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-midload","update":{"sessionUpdate":"subagent_spawned","child_session_id":"child-midload"}}}"#;
    response_tx.send(spawned_live.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "subagent_spawned").await;
    drop(reader_a);
    drop(writer_a);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // B begins a load but the agent has NOT responded yet; a child delta lands in that window
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    load_session(&mut writer_b, "sess-midload").await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let child_live = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"child-midload","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"MIDLOAD_DELTA"}}}}"#;
    response_tx.send(child_live.to_string()).unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    complete_load(&mut acp_rx, &response_tx).await;
    assert!(
        next_acp_payload_matching(&mut reader_b, "MIDLOAD_DELTA")
            .await
            .is_some(),
        "a mid-load child delta must reach the loader (request-side backfill)"
    );

    cancel.cancel();
}

/// A pending interaction must SURVIVE a full client disconnect and be replayed to the owner when it reconnects.
/// A session with a pending interaction has a running turn (the tool awaits the answer).
/// The agent therefore keeps it resident across the disconnect with the reverse-request still parked (`session_has_live_work`).
/// The leader must NOT drop its interaction cache on detach, or the reconnecting owner gets no modal while the agent is still
/// waiting. A tokenless window that loads the session during the grace window is not the owner: it gets nothing.
#[tokio::test]
async fn pending_interaction_survives_disconnect_and_replays_on_reconnect() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    // A attaches; an interaction raised while only A is attached is cached
    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-int").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let a_reply = next_acp_payload(&mut reader_a)
        .await
        .expect("A's load response");
    let a_token = reconnect_token_in(&a_reply);
    tokio::time::sleep(Duration::from_millis(30)).await;

    let req = r#"{"jsonrpc":"2.0","id":801,"method":"_fuigo/ask_user_question","params":{"method":"fuigo/ask_user_question","params":{"sessionId":"sess-int","toolCallId":"tc-reconnect","questions":[]}}}"#;
    response_tx.send(req.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "ask_user_question").await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // A FULLY disconnects (it is the only subscriber)
    // Previously this dropped the interaction cache for the session
    drop(reader_a);
    drop(writer_a);
    tokio::time::sleep(Duration::from_millis(80)).await;

    // A tokenless window during the grace window: not the owner, no modal.
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    load_session(&mut writer_b, "sess-int").await;
    complete_load(&mut acp_rx, &response_tx).await;
    assert!(
        next_acp_payload_matching(&mut reader_b, "ask_user_question")
            .await
            .is_none()
    );

    // The owner reconnects with its token: the still-pending interaction replays on its load, and its answer counts.
    let (mut reader_a2, mut writer_a2) = connect_and_register(&sock_path, "client-a").await;
    load_session_with_token(&mut writer_a2, "sess-int", &a_token).await;
    complete_load(&mut acp_rx, &response_tx).await;
    assert!(
        next_acp_payload_matching(&mut reader_a2, "ask_user_question")
            .await
            .is_some(),
        "a still-pending interaction must survive a full disconnect and replay on the owner's reconnect"
    );
    send_answer(&mut writer_b, 801, "B-ANSWER").await;
    assert!(forwarded_matching(&mut acp_rx, "B-ANSWER").await.is_none());
    send_answer(&mut writer_a2, 801, "A-ANSWER").await;
    assert!(forwarded_matching(&mut acp_rx, "A-ANSWER").await.is_some());

    cancel.cancel();
}

/// A permission request raised while the owner is in its grace window is held: no other window gets it; it is delivered
/// to the owner when it reclaims the session, and only its answer counts. Without a `toolCallId` (not cached) it comes
/// from the held set; with one, from the interaction cache: both reach the owner exactly once.
#[tokio::test]
async fn permission_request_during_grace_is_held_for_the_owner() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-g").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let a_token = reconnect_token_in(
        &next_acp_payload(&mut reader_a)
            .await
            .expect("A's load response"),
    );
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    load_session(&mut writer_b, "sess-g").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_b).await;
    drop(reader_a);
    drop(writer_a);
    tokio::time::sleep(Duration::from_millis(80)).await;

    let cached = r#"{"jsonrpc":"2.0","id":901,"method":"session/request_permission","params":{"sessionId":"sess-g","toolCall":{"toolCallId":"tc-g"},"options":[]}}"#;
    let uncached = r#"{"jsonrpc":"2.0","id":902,"method":"session/request_permission","params":{"sessionId":"sess-g","options":[]}}"#;
    response_tx.send(cached.to_string()).unwrap();
    response_tx.send(uncached.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_b, "request_permission")
            .await
            .is_none(),
        "B is not the owner"
    );
    send_answer(&mut writer_b, 901, "B-ANSWER").await;
    send_answer(&mut writer_b, 902, "B-ANSWER").await;
    assert!(forwarded_matching(&mut acp_rx, "B-ANSWER").await.is_none());

    let (mut reader_a2, mut writer_a2) = connect_and_register(&sock_path, "client-a").await;
    load_session_with_token(&mut writer_a2, "sess-g", &a_token).await;
    complete_load(&mut acp_rx, &response_tx).await;
    let mut got = Vec::new();
    while let Some(p) = next_acp_payload_matching(&mut reader_a2, "request_permission").await {
        got.push(
            serde_json::from_str::<serde_json::Value>(&p).unwrap()["id"]
                .as_u64()
                .unwrap(),
        );
    }
    got.sort();
    assert_eq!(
        got,
        vec![901, 902],
        "each held request reaches the reclaiming owner exactly once"
    );
    send_answer(&mut writer_a2, 901, "A-ANSWER-1").await;
    send_answer(&mut writer_a2, 902, "A-ANSWER-2").await;
    assert!(
        forwarded_matching(&mut acp_rx, "A-ANSWER-1")
            .await
            .is_some()
    );
    assert!(
        forwarded_matching(&mut acp_rx, "A-ANSWER-2")
            .await
            .is_some()
    );

    cancel.cancel();
}

/// When the owner does not come back, the first queued window becomes owner at the end of the grace window and is handed
/// the pending permission request; from then on only its answer counts (the departed owner's no longer would).
#[tokio::test]
async fn pending_permission_request_goes_to_the_promoted_owner() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("test.sock");
    let (acp_tx, mut acp_rx) = mpsc::unbounded_channel();
    let (response_tx, response_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let control_state =
        default_test_control_state(&sock_path).with_driver_grace(Duration::from_millis(300));
    let (sock_clone, cancel_clone) = (sock_path.clone(), cancel.clone());
    tokio::spawn(async move {
        let _ = run_leader_server(
            sock_clone,
            acp_tx,
            response_rx,
            cancel_clone,
            true,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
            AgentActivity::default(),
            watch::channel(true).1,
            watch::channel(false).0,
            watch::channel(super::super::protocol::ShutdownReason::Manual).0,
            None,
            control_state,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-p").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    load_session(&mut writer_b, "sess-p").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_b).await;

    let req = r#"{"jsonrpc":"2.0","id":951,"method":"session/request_permission","params":{"sessionId":"sess-p","toolCall":{"toolCallId":"tc-promo"},"options":[]}}"#;
    response_tx.send(req.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_a, "request_permission")
            .await
            .is_some()
    );
    assert!(
        next_acp_payload_matching(&mut reader_b, "request_permission")
            .await
            .is_none()
    );
    drop(reader_a);
    drop(writer_a);

    // Grace ends: B is promoted and gets the pending request.
    assert!(
        next_acp_payload_matching(&mut reader_b, "request_permission")
            .await
            .is_some(),
        "the promoted owner must be handed the pending permission request"
    );
    let reset = forwarded_matching(&mut acp_rx, "yolo_mode_changed")
        .await
        .expect("promotion tightens the session before the new owner answers");
    let reset = pv(&reset);
    assert_eq!(reset["params"]["sessionId"], "sess-p");
    assert_eq!(reset["params"]["yolo_mode"], false);
    assert_eq!(reset["params"]["auto_mode"], false);
    send_answer(&mut writer_b, 951, "B-ANSWER").await;
    assert!(
        forwarded_matching(&mut acp_rx, "B-ANSWER").await.is_some(),
        "the new owner's answer counts"
    );

    cancel.cancel();
}

/// The relay's answers follow the same rule: refused for a request delivered to a local owner, admitted for a session the
/// relay owns (even ahead of the server loop), unchanged for anything that is not an answer.
#[test]
fn relay_answers_count_only_for_requests_the_relay_was_given() {
    let board = super::super::drivers::OwnerBoard::default();
    let _ = board.claim("local", super::super::drivers::Claimer::Client(ClientId(1)));
    note_agent_request(
        r#"{"jsonrpc":"2.0","id":11,"method":"session/request_permission","params":{"sessionId":"local"}}"#,
        &board,
    );
    let answer = r#"{"jsonrpc":"2.0","id":11,"result":{"outcome":{"outcome":"selected","optionId":"allow"}}}"#;
    assert!(
        filter_relay_answers(answer, &board).is_none(),
        "a local owner's request is not the relay's to answer"
    );
    let batch = r#"[{"jsonrpc":"2.0","id":11,"result":{}},{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"local"}}]"#;
    let kept: serde_json::Value =
        serde_json::from_str(&filter_relay_answers(batch, &board).unwrap()).unwrap();
    assert_eq!(
        kept.as_array().unwrap().len(),
        1,
        "only the refused answer is removed from a batch"
    );
    assert!(board.claim_new_for_relay("remote"));
    note_agent_request(
        r#"{"jsonrpc":"2.0","id":12,"method":"session/request_permission","params":{"sessionId":"remote"}}"#,
        &board,
    );
    let answer = r#"{"jsonrpc":"2.0","id":12,"result":{}}"#;
    assert_eq!(
        filter_relay_answers(answer, &board).as_deref(),
        Some(answer)
    );
    let prompt =
        r#"{"jsonrpc":"2.0","id":13,"method":"session/prompt","params":{"sessionId":"local"}}"#;
    assert_eq!(
        filter_relay_answers(prompt, &board).as_deref(),
        Some(prompt)
    );
}

/// A line that is not a JSON-RPC object, and the leader's own `fuigo/internal/*` channel, never reach the agent from a client or
/// the relay; a batch keeps its other elements.
#[test]
fn non_object_lines_and_internal_methods_are_dropped_before_the_agent() {
    let board = super::super::drivers::OwnerBoard::default();
    for line in [
        r#"[1,"x"]"#,
        r#"[]"#,
        r#"5"#,
        r#""text""#,
        r#"{"jsonrpc":"2.0","method":"fuigo/internal/evict_sessions","params":{}}"#,
        r#"{"jsonrpc":"2.0","method":"_fuigo/internal/auth_cleared","params":{}}"#,
    ] {
        assert!(filter_relay_answers(line, &board).is_none(), "{line}");
        let mut json: serde_json::Value = serde_json::from_str(line).unwrap();
        let verdict = drop_unadmitted_answers(
            &mut json,
            &board,
            super::super::drivers::Claimer::Client(ClientId(1)),
        );
        assert!(matches!(verdict, AnswerFilter::DropAll), "{line}");
    }
    let positional = r#"["2.0",1,"session/prompt",{"sessionId":"s"}]"#;
    assert!(filter_relay_answers(positional, &board).is_none());
    let mixed = r#"[7,{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}]"#;
    assert!(filter_relay_answers(mixed, &board).is_none());
    // The one internal method a client sends is kept.
    let reload = r#"{"jsonrpc":"2.0","id":2,"method":"_fuigo/internal/reload_models","params":{}}"#;
    assert_eq!(
        filter_relay_answers(reload, &board).as_deref(),
        Some(reload)
    );
    let prompt = r#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"s"}}"#;
    assert_eq!(
        filter_relay_answers(prompt, &board).as_deref(),
        Some(prompt)
    );
}

/// An interaction raised while the session has NO subscriber must still be cached, so the FIRST client to attach gets the modal replayed.
/// That happens when a dashboard-started session hits `ask_user_question` before anyone enters it.
/// It also happens when a reverse-request races ahead of the `session/new`/`session/load` response that registers the subscriber.
/// Regression for the "entered the session, modal never appears, turn stuck Waiting" bug: the cache insert used to require a subscriber.
#[tokio::test]
async fn interaction_raised_with_no_subscriber_is_cached_and_replayed_on_first_attach() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    // Interaction raised BEFORE any client attaches/subscribes.
    let req = r#"{"jsonrpc":"2.0","id":901,"method":"_fuigo/ask_user_question","params":{"method":"fuigo/ask_user_question","params":{"sessionId":"sess-int","toolCallId":"tc-nosub","questions":[]}}}"#;
    response_tx.send(req.to_string()).unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    // The first client attaches and must receive the replayed cached interaction
    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-int").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let replayed = next_acp_payload_matching(&mut reader_a, "ask_user_question").await;
    assert!(
        replayed.is_some(),
        "an interaction raised with no subscriber must be cached and replayed to the first client that attaches"
    );

    cancel.cancel();
}

/// Once an interaction resolves (first answer wins, emitting `InteractionResolved`), the leader evicts it from the replay cache.
/// A client that attaches afterwards does NOT get a stale modal.
#[tokio::test]
async fn resolved_interaction_not_replayed_to_late_joiner() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx) =
        setup_persistent_server_with_agent(&temp).await;

    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-int").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Raise then resolve the interaction (wrapped wire form), no other client attached yet
    let req = r#"{"jsonrpc":"2.0","id":701,"method":"_fuigo/ask_user_question","params":{"method":"fuigo/ask_user_question","params":{"sessionId":"sess-int","toolCallId":"tc-ev","questions":[]}}}"#;
    response_tx.send(req.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "ask_user_question").await;

    let resolved = r#"{"method":"_fuigo/session_notification","params":{"method":"fuigo/session_notification","params":{"sessionId":"sess-int","update":{"sessionUpdate":"interaction_resolved","tool_call_id":"tc-ev"}}}}"#;
    response_tx.send(resolved.to_string()).unwrap();
    let _ = next_acp_payload_matching(&mut reader_a, "interaction_resolved").await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // B attaches AFTER resolution and must NOT receive the evicted interaction
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    load_session(&mut writer_b, "sess-int").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let replayed = next_acp_payload_matching(&mut reader_b, "ask_user_question").await;
    assert!(
        replayed.is_none(),
        "a resolved interaction must NOT be replayed to a late-joiner (evicted)"
    );

    cancel.cancel();
}

/// When the driver disconnects but another subscriber remains, the session is NOT evicted, and the driver role is NOT handed to the
/// remaining subscriber (P30: any local program could be that subscriber). Driver-only messages are dropped until the driver's
/// reconnect token reclaims the role within the grace window, or the window ends and the first loader owns.
#[tokio::test]
async fn driver_disconnect_does_not_hand_off_and_does_not_evict() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("test.sock");
    let (acp_tx, mut acp_rx) = mpsc::unbounded_channel();
    let (response_tx, response_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let control_state = default_test_control_state(&sock_path);

    let sock_clone = sock_path.clone();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        let _ = run_leader_server(
            sock_clone,
            acp_tx,
            response_rx,
            cancel_clone,
            true,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
            AgentActivity::default(),
            watch::channel(true).1,
            watch::channel(false).0,
            watch::channel(super::super::protocol::ShutdownReason::Manual).0,
            None,
            control_state,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    // A is driver, B is subscriber.
    let (reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    load_session(&mut writer_a, "sess-xfer").await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    load_session(&mut writer_b, "sess-xfer").await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    // Drain the forwarded session/load messages to the agent.
    while acp_rx.try_recv().is_ok() {}

    // Driver A disconnects.
    write_message(&mut writer_a, &ClientMessage::Disconnect)
        .await
        .unwrap();
    drop(reader_a);
    drop(writer_a);
    let notice = tokio::time::timeout(Duration::from_secs(5), acp_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let gone: serde_json::Value = serde_json::from_str(&notice).unwrap();
    assert_eq!(
        gone["params"]["ownerLeft"],
        serde_json::json!(["sess-xfer"])
    );
    assert!(gone["params"].get("sessionIds").is_none());
    assert!(
        acp_rx.try_recv().is_err(),
        "session must NOT be evicted while another subscriber remains"
    );

    // A NON-interaction reverse-request is driver-only and the session now has no driver: it is dropped, NOT routed to B.
    // (A non-interaction method exercises the driver-only path; interaction reverse-requests broadcast instead, see the shared-interaction tests.)
    let req = r#"{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file","params":{"sessionId":"sess-xfer","path":"/tmp/x"}}"#;
    response_tx.send(req.to_string()).unwrap();
    let req_b = next_acp_payload(&mut reader_b).await;
    assert!(
        req_b.is_none(),
        "after the driver disconnects, B must NOT inherit the driver role, got {req_b:?}"
    );

    cancel.cancel();
}

/// `fuigo/sessions/changed` is a machine-wide roster notification with no sessionId.
/// It must broadcast to every registered client (not just the last-active one) so all open dashboards stay in sync.
#[tokio::test]
async fn roster_changed_broadcasts_to_all_clients() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx) = setup_persistent_server(&temp).await;

    let (mut reader_a, _writer_a) = connect_and_register(&sock_path, "client-a").await;
    let (mut reader_b, _writer_b) = connect_and_register(&sock_path, "client-b").await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    let changed = r#"{"jsonrpc":"2.0","method":"fuigo/sessions/changed","params":{"upserted":[{"sessionId":"sess-roster","cwd":"/repo","isWorktree":false,"yolo":false,"activity":"working","resident":true,"lastChangeUnixMs":1,"origin":{"kind":"local"}}],"removed":[]}}"#;
    response_tx.send(changed.to_string()).unwrap();

    let got_a = next_acp_payload(&mut reader_a).await;
    let got_b = next_acp_payload(&mut reader_b).await;
    assert!(
        got_a.as_deref().is_some_and(|p| p.contains("sess-roster")),
        "client A must receive the roster broadcast, got {got_a:?}"
    );
    assert!(
        got_b.as_deref().is_some_and(|p| p.contains("sess-roster")),
        "client B must receive the roster broadcast, got {got_b:?}"
    );

    cancel.cancel();
}

/// `fuigo/models/update` is a machine-wide catalog notification with no sessionId.
/// It must broadcast to every registered client, not just the last-active one.
/// Every model picker then refreshes after a config.toml / models_cache.json hot-reload.
/// Uses the production wire form: agent ext notifications arrive `_`-prefixed (`_fuigo/models/update`).
#[tokio::test]
async fn models_update_broadcasts_to_all_clients() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx) = setup_persistent_server(&temp).await;

    let (mut reader_a, _writer_a) = connect_and_register(&sock_path, "client-a").await;
    let (mut reader_b, _writer_b) = connect_and_register(&sock_path, "client-b").await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    let update = r#"{"jsonrpc":"2.0","method":"_fuigo/models/update","params":{"currentModelId":"fuigo-new","availableModels":[{"modelId":"fuigo-new","name":"Fuigo New"}]}}"#;
    response_tx.send(update.to_string()).unwrap();

    let got_a = next_acp_payload(&mut reader_a).await;
    let got_b = next_acp_payload(&mut reader_b).await;
    assert!(
        got_a.as_deref().is_some_and(|p| p.contains("fuigo-new")),
        "client A must receive the models broadcast, got {got_a:?}"
    );
    assert!(
        got_b.as_deref().is_some_and(|p| p.contains("fuigo-new")),
        "client B must receive the models broadcast, got {got_b:?}"
    );

    cancel.cancel();
}

/// `fuigo/mcp/servers_updated` is a machine-wide MCP-catalog notification with no sessionId (session-agnostic by design).
/// It must broadcast to every registered client.
/// Otherwise managed connectors vanish from clients that weren't last-active when the post-initialize background fetch resolved.
/// Uses the production wire form (`_`-prefixed ext notification with the real method nested in params).
#[tokio::test]
async fn mcp_servers_updated_broadcasts_to_all_clients() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx) = setup_persistent_server(&temp).await;

    let (mut reader_a, _writer_a) = connect_and_register(&sock_path, "client-a").await;
    let (mut reader_b, _writer_b) = connect_and_register(&sock_path, "client-b").await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    let update = r#"{"jsonrpc":"2.0","method":"_fuigo/mcp/servers_updated","params":{"method":"fuigo/mcp/servers_updated","params":{"mcpServers":[{"name":"fuigo_com_slack","source":"managed"}]}}}"#;
    response_tx.send(update.to_string()).unwrap();

    let got_a = next_acp_payload(&mut reader_a).await;
    let got_b = next_acp_payload(&mut reader_b).await;
    assert!(
        got_a
            .as_deref()
            .is_some_and(|p| p.contains("fuigo_com_slack")),
        "client A must receive the MCP catalog broadcast, got {got_a:?}"
    );
    assert!(
        got_b
            .as_deref()
            .is_some_and(|p| p.contains("fuigo_com_slack")),
        "client B must receive the MCP catalog broadcast, got {got_b:?}"
    );

    cancel.cancel();
}

/// The broadcast classifier must accept both wire forms (`_`-prefixed production ext notifications and direct methods) for the machine-wide set.
/// It must reject sessionful / unrelated methods.
#[test]
fn machine_wide_broadcast_classifier_matches_both_wire_forms() {
    // Direct forms.
    assert!(is_machine_wide_broadcast_notification(&pv(
        r#"{"jsonrpc":"2.0","method":"fuigo/sessions/changed","params":{}}"#
    )));
    assert!(is_machine_wide_broadcast_notification(&pv(
        r#"{"jsonrpc":"2.0","method":"fuigo/models/update","params":{}}"#
    )));
    assert!(is_machine_wide_broadcast_notification(&pv(
        r#"{"jsonrpc":"2.0","method":"fuigo/mcp/servers_updated","params":{}}"#
    )));
    assert!(is_machine_wide_broadcast_notification(&pv(
        r#"{"jsonrpc":"2.0","method":"fuigo/announcements/update","params":{}}"#
    )));
    // `_`-prefixed production ext-notification forms.
    assert!(is_machine_wide_broadcast_notification(&pv(
        r#"{"jsonrpc":"2.0","method":"_fuigo/sessions/changed","params":{}}"#
    )));
    assert!(is_machine_wide_broadcast_notification(&pv(
        r#"{"jsonrpc":"2.0","method":"_fuigo/models/update","params":{}}"#
    )));
    assert!(is_machine_wide_broadcast_notification(&pv(
        r#"{"jsonrpc":"2.0","method":"_fuigo/mcp/servers_updated","params":{"method":"fuigo/mcp/servers_updated","params":{"mcpServers":[]}}}"#
    )));
    assert!(is_machine_wide_broadcast_notification(&pv(
        r#"{"jsonrpc":"2.0","method":"_fuigo/announcements/update","params":{"method":"fuigo/announcements/update","params":{"gen":2,"announcements":[]}}}"#
    )));
    // Non-broadcast methods. `fuigo/settings/update` must stay unicast: it carries auth/gate state resolved for the requesting client.
    assert!(!is_machine_wide_broadcast_notification(&pv(
        r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s"}}"#
    )));
    assert!(!is_machine_wide_broadcast_notification(&pv(
        r#"{"jsonrpc":"2.0","method":"fuigo/settings/update","params":{}}"#
    )));
}

// =========================================================================
// Code-nav capability injection tests
// =========================================================================

/// The leader injects `codeNavEnabled: true` into session/new when the client registered with `code_nav_enabled: true`.
#[test]
fn inject_capabilities_sets_code_nav_enabled_true() {
    let caps = ClientCapabilities {
        yolo_mode: false,
        default_model: None,
        client_version: None,
        code_nav_enabled: true,
        ..Default::default()
    };
    let payload =
        r#"{"jsonrpc":"2.0","method":"session/new","id":1,"params":{"cwd":"/repo","_meta":{}}}"#;
    let mut json = pv(payload);
    inject_session_request_context(&mut json, &caps, "fuigo-web", ClientId(1));
    assert_eq!(
        json["params"]["_meta"]["codeNavEnabled"],
        serde_json::json!(true),
        "leader must inject codeNavEnabled=true for code-nav-capable client"
    );
}

/// The leader injects `codeNavEnabled: false` when the client did NOT register with `code_nav_enabled`.
/// That keeps a prior eligible client's shared state from bleeding into this client's sessions.
#[test]
fn inject_capabilities_sets_code_nav_enabled_false() {
    let caps = ClientCapabilities {
        yolo_mode: false,
        default_model: None,
        client_version: None,
        code_nav_enabled: false,
        ..Default::default()
    };
    let payload = r#"{"jsonrpc":"2.0","method":"session/new","id":1,"params":{"cwd":"/repo","_meta":{"clientIdentifier":"fuigo-tui"}}}"#;
    let mut json = pv(payload);
    inject_session_request_context(&mut json, &caps, "fuigo-tui", ClientId(1));
    assert_eq!(
        json["params"]["_meta"]["codeNavEnabled"],
        serde_json::json!(false),
        "leader must inject codeNavEnabled=false for client without code-nav capability"
    );
}

/// `codeNavEnabled` is also injected into `session/load` so reconnect sessions inherit the correct per-client capability.
#[test]
fn inject_capabilities_injects_code_nav_into_session_load() {
    let caps = ClientCapabilities {
        yolo_mode: false,
        default_model: None,
        client_version: None,
        code_nav_enabled: true,
        ..Default::default()
    };
    let payload = r#"{"jsonrpc":"2.0","method":"session/load","id":2,"params":{"sessionId":"abc","cwd":"/repo","_meta":{}}}"#;
    let mut json = pv(payload);
    inject_session_request_context(&mut json, &caps, "fuigo-web", ClientId(1));
    assert_eq!(
        json["params"]["_meta"]["codeNavEnabled"],
        serde_json::json!(true),
        "leader must inject codeNavEnabled into session/load for reconnect isolation"
    );
}

/// Verify leader-mode client isolation: two clients with different code-nav capabilities
/// get independent `codeNavEnabled` values injected into their session/new requests.
#[test]
fn inject_capabilities_two_clients_stay_isolated() {
    let web_caps = ClientCapabilities {
        code_nav_enabled: true,
        ..Default::default()
    };
    let tui_caps = ClientCapabilities {
        code_nav_enabled: false,
        ..Default::default()
    };
    let session_new =
        r#"{"jsonrpc":"2.0","method":"session/new","id":1,"params":{"cwd":"/repo","_meta":{}}}"#;

    let mut web_json = pv(session_new);
    inject_session_request_context(&mut web_json, &web_caps, "fuigo-web", ClientId(1));
    let mut tui_json = pv(session_new);
    inject_session_request_context(&mut tui_json, &tui_caps, "fuigo-tui", ClientId(2));

    assert_eq!(
        web_json["params"]["_meta"]["codeNavEnabled"],
        serde_json::json!(true)
    );
    assert_eq!(
        tui_json["params"]["_meta"]["codeNavEnabled"],
        serde_json::json!(false)
    );
}

#[test]
fn inject_capabilities_terminal_and_fs_per_client() {
    let web_caps = ClientCapabilities {
        terminal: true,
        fs_read: true,
        fs_write: true,
        ..Default::default()
    };
    let tui_caps = ClientCapabilities {
        terminal: false,
        fs_read: false,
        fs_write: false,
        ..Default::default()
    };
    let session_new =
        r#"{"jsonrpc":"2.0","method":"session/new","id":1,"params":{"cwd":"/repo","_meta":{}}}"#;

    let mut web_json = pv(session_new);
    inject_session_request_context(&mut web_json, &web_caps, "fuigo-web", ClientId(1));
    let mut tui_json = pv(session_new);
    inject_session_request_context(&mut tui_json, &tui_caps, "fuigo-tui", ClientId(2));

    assert_eq!(
        web_json["params"]["_meta"]["clientTerminal"],
        serde_json::json!(true)
    );
    assert_eq!(
        web_json["params"]["_meta"]["clientFsRead"],
        serde_json::json!(true)
    );
    assert_eq!(
        web_json["params"]["_meta"]["clientFsWrite"],
        serde_json::json!(true)
    );

    assert_eq!(
        tui_json["params"]["_meta"]["clientTerminal"],
        serde_json::json!(false)
    );
    assert_eq!(
        tui_json["params"]["_meta"]["clientFsRead"],
        serde_json::json!(false)
    );
    assert_eq!(
        tui_json["params"]["_meta"]["clientFsWrite"],
        serde_json::json!(false)
    );
}

#[test]
fn inject_capabilities_terminal_into_session_load() {
    let caps = ClientCapabilities {
        terminal: true,
        fs_read: false,
        fs_write: false,
        ..Default::default()
    };
    let session_load = r#"{"jsonrpc":"2.0","method":"session/load","id":2,"params":{"sessionId":"sess-1","_meta":{}}}"#;

    let mut json = pv(session_load);
    inject_session_request_context(&mut json, &caps, "fuigo-web", ClientId(1));

    assert_eq!(
        json["params"]["_meta"]["clientTerminal"],
        serde_json::json!(true)
    );
    assert_eq!(
        json["params"]["_meta"]["clientFsRead"],
        serde_json::json!(false)
    );
    assert_eq!(
        json["params"]["_meta"]["clientFsWrite"],
        serde_json::json!(false)
    );
}

#[tokio::test]
async fn subagent_child_session_routed_after_spawned() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx) = setup_persistent_server(&temp).await;

    let (mut reader, mut writer) = connect_and_register(&sock_path, "test").await;
    write_message(
        &mut writer,
        &ClientMessage::Acp {
            payload: r#"{"jsonrpc":"2.0","method":"session/prompt","id":1,"params":{"sessionId":"sess-parent","prompt":[]}}"#.into(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Agent sends SubagentSpawned on parent session
    response_tx
        .send(r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-parent","update":{"sessionUpdate":"subagent_spawned","child_session_id":"child-123"}}}"#.into())
        .unwrap();
    let _: ServerMessage =
        tokio::time::timeout(Duration::from_millis(200), read_message(&mut reader))
            .await
            .unwrap()
            .unwrap();

    // A notification on the child session is routed to the parent owner
    response_tx
        .send(r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"child-123","update":{"sessionUpdate":"message_delta","content":"hello"}}}"#.into())
        .unwrap();

    let msg: ServerMessage =
        tokio::time::timeout(Duration::from_millis(200), read_message(&mut reader))
            .await
            .expect("child session notification should reach parent owner")
            .unwrap();
    match msg {
        ServerMessage::Acp { payload } => {
            let json: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(json["params"]["sessionId"], "child-123");
        }
        other => panic!("Expected Acp, got {:?}", other),
    }

    cancel.cancel();
}

#[tokio::test]
async fn subagent_child_session_cleaned_up_on_finished() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx) = setup_persistent_server(&temp).await;

    let (mut reader, mut writer) = connect_and_register(&sock_path, "test").await;
    write_message(
        &mut writer,
        &ClientMessage::Acp {
            payload: r#"{"jsonrpc":"2.0","method":"session/prompt","id":1,"params":{"sessionId":"sess-parent","prompt":[]}}"#.into(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // SubagentSpawned registers child
    response_tx
        .send(r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-parent","update":{"sessionUpdate":"subagent_spawned","child_session_id":"child-456"}}}"#.into())
        .unwrap();
    let _: ServerMessage =
        tokio::time::timeout(Duration::from_millis(200), read_message(&mut reader))
            .await
            .unwrap()
            .unwrap();

    // SubagentFinished deregisters child
    response_tx
        .send(r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"sess-parent","update":{"sessionUpdate":"subagent_finished","child_session_id":"child-456"}}}"#.into())
        .unwrap();
    let _: ServerMessage =
        tokio::time::timeout(Duration::from_millis(200), read_message(&mut reader))
            .await
            .unwrap()
            .unwrap();

    // A notification on the finished child session must NOT be routed
    response_tx
        .send(r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"child-456","update":{"sessionUpdate":"message_delta"}}}"#.into())
        .unwrap();
    let timeout_result: Result<Result<ServerMessage, _>, _> =
        tokio::time::timeout(Duration::from_millis(100), read_message(&mut reader)).await;
    assert!(
        timeout_result.is_err(),
        "Notification for finished child session should not be routed"
    );

    cancel.cancel();
}

#[tokio::test]
async fn subagent_child_session_not_leaked_to_other_client() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx) = setup_persistent_server(&temp).await;

    // Client A owns parent session
    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "test-a").await;
    write_message(
        &mut writer_a,
        &ClientMessage::Acp {
            payload: r#"{"jsonrpc":"2.0","method":"session/prompt","id":1,"params":{"sessionId":"sess-parent","prompt":[]}}"#.into(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // SubagentSpawned with ext/notification wrapper format
    response_tx
        .send(r#"{"jsonrpc":"2.0","method":"_fuigo/session_notification","params":{"method":"fuigo/session_notification","params":{"sessionId":"sess-parent","update":{"sessionUpdate":"subagent_spawned","child_session_id":"child-789"}}}}"#.into())
        .unwrap();
    let _: ServerMessage =
        tokio::time::timeout(Duration::from_millis(200), read_message(&mut reader_a))
            .await
            .unwrap()
            .unwrap();

    // Client B connects and becomes last_active_client
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "test-b").await;
    write_message(
        &mut writer_b,
        &ClientMessage::Acp {
            payload: r#"{"jsonrpc":"2.0","method":"initialize","id":2,"params":{}}"#.into(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // The child session notification goes to Client A, not B
    response_tx
        .send(r#"{"jsonrpc":"2.0","method":"fuigo/session_notification","params":{"sessionId":"child-789","update":{"sessionUpdate":"message_delta"}}}"#.into())
        .unwrap();

    let msg: ServerMessage =
        tokio::time::timeout(Duration::from_millis(200), read_message(&mut reader_a))
            .await
            .expect("Client A should receive child session notification")
            .unwrap();
    assert!(matches!(msg, ServerMessage::Acp { .. }));

    let timeout_result: Result<Result<ServerMessage, _>, _> =
        tokio::time::timeout(Duration::from_millis(100), read_message(&mut reader_b)).await;
    assert!(
        timeout_result.is_err(),
        "Client B should NOT receive child session notification"
    );

    cancel.cancel();
}

#[tokio::test]
async fn leader_client_id_unicasts_to_target_only() {
    // The agent stamps `_meta["fuigo/leaderClientId"]` onto every session/load replay line
    // A notification carrying it must be routed to ONLY that client, even when another client is attached to the same session
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx) = setup_persistent_server(&temp).await;

    // Register two clients, capturing each one's assigned ClientId.
    async fn register_capture(
        sock_path: &std::path::Path,
        client_type: &str,
    ) -> (
        tokio::io::ReadHalf<LeaderStream>,
        tokio::io::WriteHalf<LeaderStream>,
        u64,
    ) {
        let stream = LeaderStream::connect(sock_path).await.unwrap();
        let (mut reader, mut writer) = tokio::io::split(stream);
        write_message(
            &mut writer,
            &ClientMessage::Register {
                client_type: client_type.into(),
                mode: ClientMode::Stdio,
                capabilities: ClientCapabilities::default(),
            },
        )
        .await
        .unwrap();
        let msg: ServerMessage = read_message(&mut reader).await.unwrap();
        let client_id = match msg {
            ServerMessage::Registered { client_id, .. } => client_id,
            other => panic!("Expected Registered, got {:?}", other),
        };
        (reader, writer, client_id)
    }

    let (mut reader_a, _writer_a, id_a) = register_capture(&sock_path, "test-a").await;
    let (mut reader_b, _writer_b, _id_b) = register_capture(&sock_path, "test-b").await;

    // Agent emits a replay notification tagged for client A only.
    response_tx
        .send(format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"sess-1","update":{{"sessionUpdate":"agent_message_chunk"}},"_meta":{{"fuigo/leaderClientId":{}}}}}}}"#,
            id_a
        ))
        .unwrap();

    // Client A receives it.
    let msg = tokio::time::timeout(Duration::from_millis(200), read_message(&mut reader_a))
        .await
        .expect("Client A should receive the tagged replay notification")
        .unwrap();
    assert!(matches!(msg, ServerMessage::Acp { .. }));

    // Client B must NOT receive it (no broadcast).
    let timeout_result: Result<Result<ServerMessage, _>, _> =
        tokio::time::timeout(Duration::from_millis(100), read_message(&mut reader_b)).await;
    assert!(
        timeout_result.is_err(),
        "Client B must not receive a notification tagged for client A"
    );

    cancel.cancel();
}

#[tokio::test]
async fn leader_client_id_dropped_when_target_disconnected() {
    // Regression: a replay line tagged for a client that disconnected mid-replay must be DROPPED, not fall through to the subscriber broadcast
    // Other subscribers would render the full `isReplay` transcript into an uncleared scrollback (duplicated history)
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx) = setup_persistent_server(&temp).await;

    // Client A (the loader) registers, then disconnects.
    let stream_a = LeaderStream::connect(&sock_path).await.unwrap();
    let (mut reader_a, mut writer_a) = tokio::io::split(stream_a);
    write_message(
        &mut writer_a,
        &ClientMessage::Register {
            client_type: "test-a".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();
    let id_a = match read_message(&mut reader_a).await.unwrap() {
        ServerMessage::Registered { client_id, .. } => client_id,
        other => panic!("Expected Registered, got {:?}", other),
    };

    // Client B subscribes to the session A is about to load, so a fallthrough to the subscriber broadcast WOULD reach it
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "test-b").await;
    write_message(
        &mut writer_b,
        &ClientMessage::Acp {
            payload: r#"{"jsonrpc":"2.0","method":"session/prompt","id":1,"params":{"sessionId":"sess-1","prompt":[]}}"#.into(),
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // A disconnects (loader gone mid-replay).
    drop(reader_a);
    drop(writer_a);
    tokio::time::sleep(Duration::from_millis(100)).await;

    // The agent emits replay lines still tagged for A, in both shapes
    // The direct ACP shape carries `params._meta`; the nested ext/notification shape (the Ferrox Labs envelope) carries `params.params._meta`
    response_tx
        .send(format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"sess-1","update":{{"sessionUpdate":"agent_message_chunk"}},"_meta":{{"isReplay":true,"fuigo/leaderClientId":{}}}}}}}"#,
            id_a
        ))
        .unwrap();
    response_tx
        .send(format!(
            r#"{{"jsonrpc":"2.0","method":"_fuigo/session/update","params":{{"params":{{"sessionId":"sess-1","update":{{"sessionUpdate":"hook_annotation","message":"m"}},"_meta":{{"isReplay":true,"fuigo/leaderClientId":{}}}}}}}}}"#,
            id_a
        ))
        .unwrap();

    // Subscriber B must NOT receive either orphaned replay line.
    let timeout_result: Result<Result<ServerMessage, _>, _> =
        tokio::time::timeout(Duration::from_millis(150), read_message(&mut reader_b)).await;
    assert!(
        timeout_result.is_err(),
        "A targeted replay line for a disconnected loader must be dropped, not broadcast"
    );

    // The session routing still works for untagged live lines (B gets them).
    response_tx
        .send(r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","update":{"sessionUpdate":"agent_message_chunk"}}}"#.into())
        .unwrap();
    let msg = tokio::time::timeout(Duration::from_millis(200), read_message(&mut reader_b))
        .await
        .expect("Subscriber B should still receive untagged live notifications")
        .unwrap();
    assert!(matches!(msg, ServerMessage::Acp { .. }));

    cancel.cancel();
}

#[test]
fn ipv6_loopback_hub_url_allows_insecure_ws_like_ipv4() {
    let allows = |u: &str| super::hub_url_allows_insecure_ws(&url::Url::parse(u).unwrap());
    assert!(
        allows("ws://[::1]:9988/v1/tools"),
        "the ::1 arm was dead before"
    );
    assert!(allows("ws://127.0.0.1:9988/v1/tools"));
    assert!(allows("ws://localhost:9988/v1/tools"));
    assert!(
        !allows("wss://[::1]:9988/v1/tools"),
        "only plaintext ws needs the exemption"
    );
    assert!(!allows("ws://[::2]:9988/v1/tools"));
    assert!(!allows("ws://hub.example.com/v1/tools"));
}

/// P47: the leader hands the hub its credential on every connect, so a hub URL the service-endpoint trust class
/// refuses (a `--hub-url` off the configured hub's origin, `ws://`, loopback) fails before anything connects,
/// naming the remedy.
#[tokio::test]
async fn p47_workspace_start_refuses_a_hub_the_service_trust_class_refuses() {
    crate::agent::config::Config::install_test_trusted_origins();
    let configured = "wss://hub.example.test/v1/tools";
    for hostile in [
        "ws://hub.example.test/v1/tools",
        "ws://127.0.0.1:9/ws",
        "wss://127.0.0.1:9/ws",
        "wss://localhost/ws",
        "wss://other-hub.example/v1/tools",
    ] {
        let state = default_test_control_state(Path::new("/tmp/fuigo-p47-hub.sock"))
            .with_default_hub_url(Some(configured.to_string()));
        state.workspace.auth.send_replace(Some(Arc::new(TestAuth)));
        let err = handle_workspace_start(
            state,
            Some(hostile.to_string()),
            "/tmp".to_string(),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            err.message.contains("The request was not made"),
            "{hostile}: {}",
            err.message
        );
        assert!(!err.message.contains("test-token"), "{}", err.message);
    }
    // Positive control: the configured hub (and another path on its origin) gets past the URL resolution and reaches
    // the auth wait, which is cancelled here (the per-credential check follows the auth wait).
    for admitted in [None, Some("wss://hub.example.test/other/path".to_string())] {
        let cancel = CancellationToken::new();
        let canceller = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            canceller.cancel();
        });
        let state = default_test_control_state(Path::new("/tmp/fuigo-p47-hub.sock"))
            .with_default_hub_url(Some(configured.to_string()));
        let err = handle_workspace_start(state, admitted.clone(), "/tmp".to_string(), cancel)
            .await
            .unwrap_err();
        assert!(
            err.message.contains("shutting down"),
            "{admitted:?} must pass the gate and wait for auth: {}",
            err.message
        );
    }
}

/// P47: the guard the hub SDK asks before EVERY socket (`AuthProvider::destination_permits`; the SDK's
/// `p47_destination_refused_on_reconnect_opens_no_socket_and_stops` proves a refusal opens no socket and is terminal).
/// Decided on the exact credential: the configured hub admits the session token; a static `AuthMode::ApiKey`
/// credential keeps its own rules even for a loopback `ws://` hub; once the manager's credential is a session token,
/// the next connect to that hub is refused.
#[test]
fn p47_hub_destination_guard_decides_each_connect_by_value() {
    crate::agent::config::Config::install_test_trusted_origins();
    let dir = tempfile::tempdir().unwrap();
    let am = Arc::new(AuthManager::new(
        dir.path(),
        crate::auth::FuigoComConfig::default(),
    ));
    am.hot_swap(crate::auth::FuigoAuth {
        key: "p47-static-api-key".into(),
        auth_mode: crate::auth::AuthMode::ApiKey,
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        ..crate::auth::FuigoAuth::test_default()
    });
    let guard = HubDestinationGuard {
        inner: Arc::new(LeaderAuthProvider {
            auth_manager: am.clone(),
            refresh_in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }),
        auth_manager: Some(am.clone()),
        configured_hub: Some("wss://hub.example.test/v1/tools".to_string()),
    };
    let loopback = url::Url::parse("ws://127.0.0.1:9/ws").unwrap();
    let configured = url::Url::parse("wss://hub.example.test/other").unwrap();
    assert!(
        guard
            .destination_permits(&loopback, &guard.current())
            .is_ok(),
        "static API key: its own rules"
    );
    am.hot_swap(crate::auth::FuigoAuth {
        key: "p47-session-token".into(),
        auth_mode: crate::auth::AuthMode::Oidc,
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        ..crate::auth::FuigoAuth::test_default()
    });
    let session = guard.current();
    let refused = guard
        .destination_permits(&loopback, &session)
        .expect_err("the session token may not go to a loopback ws:// hub");
    assert!(refused.contains("The request was not made"), "{refused}");
    assert!(!refused.contains("p47-session-token"), "{refused}");
    assert!(
        guard.destination_permits(&configured, &session).is_ok(),
        "the configured hub admits it"
    );
}

/// P77: what the hub learns at registration depends on who operates it. FluxRouter-operated (`wss` to the FluxRouter
/// API host): the host-derived id and `hostname`, unchanged. Anything else, or anything unclassifiable: no `hostname`,
/// and the per-destination pseudonym of the host-derived id.
#[test]
fn p77_registration_identity_is_gated_by_hub_operator() {
    use fuigo_extra_ca::fluxrouter::destination_pseudonym;
    let cwd = Path::new("/work/proj");
    let host = "My_Laptop.local";
    let host_id = "my_laptop-local";

    // The host-derived id is what it was before P77 (a FluxRouter hub keeps seeing the same server): lower-cased,
    // everything but `[a-z0-9_-]` becomes `-`, leading and trailing `-` trimmed, `fuigo-workspace` when nothing is left.
    for (name, id) in [
        (host, host_id),
        ("--Edge--.", "edge"),
        ("a.b c", "a-b-c"),
        ("a--b", "a--b"),
        ("a..b", "a--b"),
        ("h\u{e9}llo", "h-llo"),
        ("_x_", "_x_"),
        ("Node123", "node123"),
        ("42", "42"),
        ("\u{212a}box", "box"),
        ("", "fuigo-workspace"),
        ("...", "fuigo-workspace"),
    ] {
        assert_eq!(host_derived_server_id(name), id, "{name:?}");
    }
    let (id, meta) =
        hub_registration_identity("wss://api.fluxrouter.ai/v1/tools", cwd, "--Edge--.");
    assert_eq!(
        (id.as_str(), &meta["hostname"]),
        ("edge", &serde_json::json!("--Edge--."))
    );
    // FluxRouter-operated hub: unchanged.
    for url in [
        "wss://api.fluxrouter.ai/v1/tools",
        "WSS://API.FLUXROUTER.AI./hub",
    ] {
        let (id, meta) = hub_registration_identity(url, cwd, host);
        assert_eq!(id, host_id, "{url}");
        assert_eq!(meta["hostname"], host, "{url}");
        assert_eq!(meta["source"], "fuigo-workspace");
        assert_eq!(meta["cwd"], "/work/proj");
        // Byte for byte the pre-P77 metadata (key order included).
        assert_eq!(
            meta.to_string(),
            r#"{"source":"fuigo-workspace","hostname":"My_Laptop.local","cwd":"/work/proj"}"#,
            "{url}"
        );
    }
    // Every other hub, and every unclassifiable one (fail closed): no hostname, a pseudonym, never the host id.
    for url in [
        "wss://hub.example.test/v1/tools",
        "ws://api.fluxrouter.ai/v1/tools",
        "wss://api.fluxrouter.ai.evil.example/v1/tools",
        "wss://evil.example/api.fluxrouter.ai",
        "ws://127.0.0.1:9/ws",
        "not a url",
        "",
    ] {
        let (id, meta) = hub_registration_identity(url, cwd, host);
        assert!(meta.get("hostname").is_none(), "{url}: {meta}");
        assert_eq!(
            meta.to_string(),
            r#"{"source":"fuigo-workspace","cwd":"/work/proj"}"#,
            "{url}"
        );
        assert_ne!(id, host_id, "{url}");
        assert_eq!(id, destination_pseudonym(url, host_id), "{url}");
        assert!(
            !meta.to_string().to_lowercase().contains("laptop"),
            "{url}: {meta}"
        );
        assert!(!id.contains("laptop"), "{url}: {id}");
        assert_eq!(
            id.len(),
            36,
            "{url}: UUID-shaped so the hub's id parser accepts it"
        );
    }
    // Stable per machine at one origin (reconnect and dedupe keep working), unlinkable across origins and machines.
    let at = |url: &str, h: &str| hub_registration_identity(url, cwd, h).0;
    assert_eq!(
        at("wss://hub-a.test/x", host),
        at("wss://hub-a.test/other", host)
    );
    assert_ne!(
        at("wss://hub-a.test/x", host),
        at("wss://hub-b.test/x", host)
    );
    assert_ne!(
        at("wss://hub-a.test/x", host),
        at("wss://hub-a.test/x", "other-box")
    );
}

/// P77, on the wire: a mock hub (loopback `ws://`, which is not FluxRouter-operated) receives the registration from
/// the real `handle_workspace_start` path and ACKNOWLEDGES it, so the start completes. The parsed `hello` carries no
/// host name anywhere and the pseudonymous server id; a pause and resume re-register under the SAME id (reconnect keeps
/// working at that hub). Runs in its own process with every home it can reach (`FUIGO_HOME`, `FUIGO_WORKSPACE_HOME`,
/// `HOME`, `FUIGO_AUTH_PATH`) in a temp dir: startup purges the workspace upload queue, reads folder trust and the
/// auth store, and leaves a detached worktree-GC task behind.
#[tokio::test]
#[serial_test::serial]
#[serial_test::serial(FUIGO_HOME)]
async fn p77_mock_hub_receives_no_hostname_and_the_pseudonymous_server_id() {
    use futures::{SinkExt as _, StreamExt as _};
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    // Alone in this process from here on. The redirects are installed for the REST of the process and never restored
    // (the guards are forgotten): startup spawns a detached worktree-GC task that resolves `FUIGO_HOME` whenever it
    // happens to run, which can be after this body has returned or panicked. A restored environment would hand it the
    // real home.
    let home = tempfile::tempdir().unwrap();
    let auth_path = home.path().join("auth.json");
    for (key, value) in [
        ("FUIGO_HOME", home.path().to_path_buf()),
        ("FUIGO_WORKSPACE_HOME", home.path().join("workspace")),
        ("HOME", home.path().join("user")),
        ("USERPROFILE", home.path().join("user")),
        ("FUIGO_AUTH_PATH", auth_path.clone()),
    ] {
        std::mem::forget(fuigo_test_support::env::EnvGuard::set(key, value));
    }
    std::mem::forget(fuigo_test_support::env::EnvGuard::unset("FUIGO_AUTH"));
    std::fs::create_dir_all(home.path().join("user")).unwrap();
    let hostname = gethostname::gethostname().to_string_lossy().to_string();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await else {
                    return;
                };
                while let Some(Ok(msg)) = ws.next().await {
                    let Ok(text) = msg.into_text() else { continue };
                    let text = text.to_string();
                    let is_hello = serde_json::from_str::<serde_json::Value>(&text)
                        .is_ok_and(|v| v.get("protocol_version").is_some());
                    let _ = tx.send(text);
                    if is_hello {
                        let ack = serde_json::json!({
                            "connection_id": "conn-p77",
                            "user_id": "user-p77",
                            "computer_hub_version": "mock",
                            "supported_protocol_versions": [fuigo_tool_protocol::PROTOCOL_VERSION],
                        });
                        let _ = ws
                            .send(tokio_tungstenite::tungstenite::Message::Text(
                                ack.to_string().into(),
                            ))
                            .await;
                    }
                }
            });
        }
    });
    let dir = tempfile::tempdir().unwrap();
    // The store path is given explicitly: `AuthManager::new` would follow an inherited `FUIGO_AUTH_PATH`.
    let am = Arc::new(AuthManager::new_at_path(
        auth_path,
        crate::auth::FuigoComConfig::default(),
    ));
    am.hot_swap(crate::auth::FuigoAuth {
        key: "p77-static-api-key".into(),
        auth_mode: crate::auth::AuthMode::ApiKey,
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        ..crate::auth::FuigoAuth::test_default()
    });
    let state = default_test_control_state(Path::new("/tmp/fuigo-p77-hub.sock"));
    state.workspace.set_auth_manager(am);
    let hub_url = format!("ws://127.0.0.1:{port}/ws");
    let cwd = dir.path().display().to_string();
    tokio::time::timeout(
        Duration::from_secs(20),
        handle_workspace_start(
            state.clone(),
            Some(hub_url.clone()),
            cwd.clone(),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("start completes against the acknowledging mock hub")
    .expect("start succeeds");
    // Reconnect: pause drops the socket, resume registers again.
    handle_workspace_pause(state.clone()).await.expect("pause");
    handle_workspace_resume(state.clone())
        .await
        .expect("resume");
    // Both hellos are already queued: the mock records a hello before it acknowledges it, and start and resume each
    // return only after their acknowledgement.
    let host_id = host_derived_server_id(&hostname);
    let pseudonym = fuigo_extra_ca::fluxrouter::destination_pseudonym(&hub_url, &host_id);
    assert_ne!(pseudonym, host_id);
    let mut hellos = 0;
    let mut rest = Vec::new();
    let mut all = String::new();
    while let Ok(Some(f)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
        all.push_str(&f);
        all.push('\n');
        // A frame that is not JSON (a close reason, a ping payload) is kept as one string, so it is checked too.
        let mut v: serde_json::Value =
            serde_json::from_str(&f).unwrap_or_else(|_| serde_json::Value::String(f.clone()));
        if v.get("protocol_version").is_some() {
            // The registration, whole: every field the hello can have is asserted against its exact expected value,
            // so nothing in it can carry the host name: the pseudonymous id, and a metadata object with exactly the two
            // non-identity keys. Only the free-text `description` (not sent today) is left for the generic walk.
            hellos += 1;
            let hello = v.as_object_mut().unwrap();
            assert_eq!(
                hello.remove("protocol_version"),
                Some(serde_json::json!(fuigo_tool_protocol::PROTOCOL_VERSION)),
                "{f}"
            );
            assert_eq!(
                hello.remove("kind"),
                Some(serde_json::json!("tool_server")),
                "{f}"
            );
            assert_eq!(
                hello.remove("server_id"),
                Some(serde_json::json!(pseudonym)),
                "{f}"
            );
            assert_eq!(
                hello.remove("metadata"),
                Some(serde_json::json!({ "source": "fuigo-workspace", "cwd": cwd })),
                "{f}"
            );
            let left: Vec<&String> = hello.keys().filter(|k| *k != "description").collect();
            assert!(left.is_empty(), "unexpected hello fields {left:?}: {f}");
        }
        rest.push(v);
    }
    assert!(
        hellos >= 2,
        "positive control: start and resume each registered: {all}"
    );
    // Everything else on the wire (today: nothing but what is left of the hellos), structurally: no `hostname` key at
    // any depth, and no key or string value that is the host name or the host-derived id, or, for a secret long
    // enough not to occur by chance, that contains it. (`fuigo-workspace` is the id's fallback for an empty host name
    // and names no host.) The unit test above makes the whole-payload check with a controlled host name on every
    // machine.
    fn walk(v: &serde_json::Value, keys: &mut Vec<String>, strings: &mut Vec<String>) {
        match v {
            serde_json::Value::String(s) => strings.push(s.to_lowercase()),
            serde_json::Value::Array(items) => items.iter().for_each(|i| walk(i, keys, strings)),
            serde_json::Value::Object(map) => map.iter().for_each(|(k, i)| {
                keys.push(k.to_lowercase());
                walk(i, keys, strings);
            }),
            _ => {}
        }
    }
    let (mut keys, mut strings) = (Vec::new(), Vec::new());
    rest.iter().for_each(|f| walk(f, &mut keys, &mut strings));
    assert!(!keys.iter().any(|k| k == "hostname"), "{all}");
    let mut secrets = vec![hostname.to_lowercase()];
    if host_id != "fuigo-workspace" {
        secrets.push(host_id.clone());
    }
    secrets.retain(|s| !s.is_empty());
    for secret in &secrets {
        for seen in keys.iter().chain(&strings) {
            assert_ne!(seen, secret, "{secret:?} is on the wire: {all}");
            assert!(
                secret.len() < 8 || !seen.contains(secret.as_str()),
                "{secret:?} leaked on the wire: {all}"
            );
        }
    }
}

/// P77 source pin: the only place the hub registration gets a host name or a host-derived id is
/// `hub_registration_identity`, and `handle_workspace_start` takes `server_id` and `metadata` from it.
#[test]
fn p77_registration_identity_has_one_source() {
    let src = include_str!("server.rs");
    let prod = src.split("\n#[cfg(test)]").next().unwrap();
    assert_eq!(
        prod.matches("\"hostname\"").count(),
        2,
        "the field and its removal; another would bypass the gate"
    );
    assert_eq!(
        prod.matches("host_derived_server_id(").count(),
        2,
        "definition + the one gated use"
    );
    assert_eq!(prod.matches("server_id: Some(").count(), 1);
    // The call, whole: the gate is asked about the URL that is parsed and connected to, and gets the host name as the
    // OS reports it (a FluxRouter hub must keep receiving it unchanged); its two results are what is registered.
    let flat = prod.split_whitespace().collect::<Vec<_>>().join(" ");
    for pinned in [
        "let url = url::Url::parse(&url_str)",
        "let (server_id, metadata) = hub_registration_identity( &url_str, &cwd_path, \
         &gethostname::gethostname().to_string_lossy(), );",
        "fuigo_workspace::connect_local_workspace( cwd_path.clone(), url, auth,",
        "metadata: Some(metadata), server_id: Some(server_id),",
    ] {
        assert!(flat.contains(pinned), "{pinned}");
    }
    assert_eq!(
        prod.matches("gethostname::gethostname()").count(),
        1,
        "only the call that feeds the gate"
    );
}

/// P125: a client that registers after the leader refused a relay is told at once (which relay, why, how to trust it);
/// a client attached when the refusal is published is told too; the same refusal published again is not repeated.
#[tokio::test]
async fn p125_interactive_clients_are_told_the_leaders_relay_refusal() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("relay-refusal.sock");
    let handle = spawn_leader_server(sock_path.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let board = handle.control_state.relay_refusal_board();
    let line = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "_fuigo/relay/refused",
        "params": { "origin": "https://relay.example", "use": "bridge", "message": "refused: trust it" },
    })
    .to_string();

    let (mut headless, _headless_w) =
        connect_and_register_with_mode(&sock_path, "fuigo-headless", ClientMode::Headless).await;
    // Attached before the refusal: told when it is published.
    let (mut early, _early_w) =
        connect_and_register_with_mode(&sock_path, "fuigo-tui", ClientMode::Stdio).await;
    board.publish(Some(line.clone()));
    let msg = tokio::time::timeout(
        Duration::from_secs(2),
        read_message::<_, ServerMessage>(&mut early),
    )
    .await
    .expect("an attached interactive client is told of the refusal")
    .unwrap();
    assert!(
        matches!(&msg, ServerMessage::Acp { payload } if payload == &line),
        "{msg:?}"
    );

    // Registering after the refusal: told at once.
    let (mut late, _late_w) =
        connect_and_register_with_mode(&sock_path, "fuigo-ide", ClientMode::Stdio).await;
    let msg = tokio::time::timeout(
        Duration::from_secs(2),
        read_message::<_, ServerMessage>(&mut late),
    )
    .await
    .expect("a client that registers later is told of the refusal")
    .unwrap();
    assert!(
        matches!(&msg, ServerMessage::Acp { payload } if payload == &line),
        "{msg:?}"
    );

    // The same refusal again tells nobody again.
    board.publish(Some(line.clone()));
    let again = tokio::time::timeout(
        Duration::from_millis(300),
        read_message::<_, ServerMessage>(&mut early),
    )
    .await;
    assert!(
        again.is_err(),
        "a repeated refusal was sent again: {again:?}"
    );

    // The user opts in: every interactive client is told the refusal is over.
    board.publish(None);
    for (who, reader) in [("early", &mut early), ("late", &mut late)] {
        let msg = tokio::time::timeout(
            Duration::from_secs(2),
            read_message::<_, ServerMessage>(reader),
        )
        .await
        .unwrap_or_else(|_| panic!("the {who} client is told the refusal is over"))
        .unwrap();
        assert!(
            matches!(&msg, ServerMessage::Acp { payload } if payload.contains("_fuigo/relay/refusal_cleared")),
            "{who}: {msg:?}"
        );
    }

    // A headless client (attached before the refusal) refuses the relay itself and is not sent it.
    let none = tokio::time::timeout(
        Duration::from_millis(300),
        read_message::<_, ServerMessage>(&mut headless),
    )
    .await;
    assert!(
        none.is_err(),
        "a headless client was sent the refusal: {none:?}"
    );
    handle.cancel.cancel();
}

/// Control: with no refusal published, a registering client is sent nothing.
#[tokio::test]
async fn p125_no_refusal_means_no_notice() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("no-refusal.sock");
    let handle = spawn_leader_server(sock_path.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (mut reader, _w) =
        connect_and_register_with_mode(&sock_path, "fuigo-tui", ClientMode::Stdio).await;
    let none = tokio::time::timeout(
        Duration::from_millis(300),
        read_message::<_, ServerMessage>(&mut reader),
    )
    .await;
    assert!(none.is_err(), "{none:?}");
    handle.cancel.cancel();
}

/// P125: a client that asks for the refusal state is told "cleared" when it registers and the leader
/// refuses nothing, so a reconnect cannot keep a refusal the user has since fixed; a client that did not ask is not.
#[tokio::test]
async fn p125_a_registering_client_that_asks_is_told_the_refusal_state() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("refusal-state.sock");
    let handle = spawn_leader_server(sock_path.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let stream = LeaderStream::connect(&sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "fuigo-tui".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities {
                relay_refusal_state: true,
                ..ClientCapabilities::default()
            },
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();
    let msg = tokio::time::timeout(
        Duration::from_secs(2),
        read_message::<_, ServerMessage>(&mut reader),
    )
    .await
    .expect("the client is told the refusal state")
    .unwrap();
    assert!(
        matches!(&msg, ServerMessage::Acp { payload } if payload.contains("_fuigo/relay/refusal_cleared")),
        "{msg:?}"
    );
    handle.cancel.cancel();
}

/// P142: register a client that does (or does not) show the leader's process notices.
async fn p142_register(
    sock_path: &std::path::Path,
    client_type: &str,
    leader_notices: bool,
) -> (
    tokio::io::ReadHalf<LeaderStream>,
    tokio::io::WriteHalf<LeaderStream>,
) {
    let stream = LeaderStream::connect(sock_path).await.unwrap();
    let (mut reader, mut writer) = tokio::io::split(stream);
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: client_type.into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities {
                leader_notices,
                ..ClientCapabilities::default()
            },
        },
    )
    .await
    .unwrap();
    let _: ServerMessage = read_message(&mut reader).await.unwrap();
    (reader, writer)
}

/// P142: how many `_fuigo/leader/notice` notifications carrying exactly `text` reach `reader` within `wait`. Other
/// messages (another test's notices included: the notice list is per process) are skipped.
async fn p142_notices_of(
    reader: &mut tokio::io::ReadHalf<LeaderStream>,
    text: &str,
    wait: Duration,
) -> usize {
    let deadline = tokio::time::Instant::now() + wait;
    let mut seen = 0;
    while let Ok(Ok(msg)) =
        tokio::time::timeout_at(deadline, read_message::<_, ServerMessage>(reader)).await
    {
        if let ServerMessage::Acp { payload } = msg {
            let json: serde_json::Value = serde_json::from_str(&payload).unwrap();
            if json["method"] == "_fuigo/leader/notice" && json["params"]["message"] == text {
                assert!(
                    json.get("id").is_none(),
                    "a notification, not a request: {payload}"
                );
                seen += 1;
            }
        }
    }
    seen
}

/// P142 (e2e A1 T1): a notice the leader's process printed before any client that shows notices was attached (the
/// leader's stderr is `leader.log`) is sent to the first such client, once, and to no client after it.
#[tokio::test]
async fn p142_a_notice_recorded_before_a_client_attaches_goes_to_the_first_one_once() {
    let before_start = format!("p142 held before start {}", uuid::Uuid::new_v4());
    fuigo_file_utils::destination_gate::announce_notice(&before_start);
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("notice-held.sock");
    let handle = spawn_leader_server(sock_path.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // A client that does not show notices (a raw ACP client, an older Fuigo) is sent none and does not use them up.
    let (mut raw, _raw_w) = p142_register(&sock_path, "fuigo-ide", false).await;
    let while_raw = format!(
        "p142 held while a raw client is attached {}",
        uuid::Uuid::new_v4()
    );
    fuigo_file_utils::destination_gate::announce_notice(&while_raw);
    assert_eq!(
        p142_notices_of(&mut raw, &before_start, Duration::from_millis(300)).await,
        0
    );
    assert_eq!(
        p142_notices_of(&mut raw, &while_raw, Duration::from_millis(300)).await,
        0
    );

    let (mut first, _first_w) = p142_register(&sock_path, "fuigo-tui", true).await;
    let (mut held_a, mut held_b) = (0, 0);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while let Ok(Ok(msg)) =
        tokio::time::timeout_at(deadline, read_message::<_, ServerMessage>(&mut first)).await
    {
        if let ServerMessage::Acp { payload } = msg {
            let json: serde_json::Value = serde_json::from_str(&payload).unwrap();
            if json["method"] == "_fuigo/leader/notice" {
                held_a += usize::from(json["params"]["message"] == before_start.as_str());
                held_b += usize::from(json["params"]["message"] == while_raw.as_str());
            }
        }
        if held_a > 0 && held_b > 0 {
            break;
        }
    }
    assert_eq!(
        (held_a, held_b),
        (1, 1),
        "both held notices reach the first client that shows notices, once"
    );
    assert_eq!(
        p142_notices_of(&mut first, &before_start, Duration::from_millis(300)).await,
        0,
        "not twice"
    );

    let (mut second, _second_w) = p142_register(&sock_path, "fuigo-tui", true).await;
    assert_eq!(
        p142_notices_of(&mut second, &before_start, Duration::from_millis(500)).await,
        0,
        "a notice is replayed once overall, not once per client"
    );
    assert_eq!(
        p142_notices_of(&mut raw, &while_raw, Duration::from_millis(100)).await,
        0
    );
    handle.cancel.cancel();
}

/// P142: a notice printed while clients that show notices are attached reaches each of them at once (one delivery),
/// never a client that did not ask, and never a client that attaches later.
#[tokio::test]
async fn p142_a_notice_recorded_while_clients_are_attached_reaches_them_at_once() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("notice-live.sock");
    let handle = spawn_leader_server(sock_path.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (mut tui_a, _a_w) = p142_register(&sock_path, "fuigo-tui", true).await;
    let (mut tui_b, _b_w) = p142_register(&sock_path, "fuigo-tui", true).await;
    let (mut raw, _raw_w) = p142_register(&sock_path, "fuigo-ide", false).await;

    let live = format!("p142 live {}", uuid::Uuid::new_v4());
    fuigo_file_utils::destination_gate::announce_notice(&live);
    assert_eq!(
        p142_notices_of(&mut tui_a, &live, Duration::from_secs(1)).await,
        1
    );
    assert_eq!(
        p142_notices_of(&mut tui_b, &live, Duration::from_millis(300)).await,
        1
    );
    assert_eq!(
        p142_notices_of(&mut raw, &live, Duration::from_millis(300)).await,
        0
    );

    let (mut late, _late_w) = p142_register(&sock_path, "fuigo-tui", true).await;
    assert_eq!(
        p142_notices_of(&mut late, &live, Duration::from_millis(500)).await,
        0
    );
    handle.cancel.cancel();
}

/// P142: the withheld-upload notice (S4) is one of the notices the leader forwards.
#[tokio::test]
async fn p142_the_withheld_upload_notice_reaches_an_attached_client() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("notice-withheld.sock");
    let handle = spawn_leader_server(sock_path.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (mut tui, _w) = p142_register(&sock_path, "fuigo-tui", true).await;
    let _ = fuigo_file_utils::destination_gate::gate_proxy_url(
        "https://third.example/v1",
        "p142/a.tar.gz",
    );
    // At most once per process: another test may have printed it first, and then this server's cursor (from 0)
    // still sends it to this client, which is the first one of this server that shows notices.
    assert_eq!(
        p142_notices_of(
            &mut tui,
            fuigo_file_utils::destination_gate::WITHHELD_NOTICE,
            Duration::from_secs(1)
        )
        .await,
        1
    );
    handle.cancel.cancel();
}

/// P161 (U6): the session loop's `select!` lets an outbound write win while a client frame is only half read.
/// The partial frame must survive that cancellation. Before P161 the length prefix and the partial body were dropped,
/// the rest of the body was parsed as a new length prefix, and the session desynchronized (it never answered again).
#[tokio::test]
async fn p161_inbound_frame_survives_an_outbound_write_winning_the_session_select() {
    use tokio::io::AsyncWriteExt as _;
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("p161.sock");
    let handle = spawn_leader_server(sock_path.clone()).await.unwrap();
    // The server binds in its own task; wait for the socket rather than racing it.
    let mut attempts = 0;
    let stream = loop {
        match LeaderStream::connect(&sock_path).await {
            Ok(stream) => break stream,
            Err(e) if attempts >= 250 => panic!("leader socket never came up: {e}"),
            Err(_) => {
                attempts += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    };
    let (mut reader, mut writer) = tokio::io::split(stream);
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "test".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();
    let registered: ServerMessage = read_message(&mut reader).await.unwrap();
    assert!(matches!(registered, ServerMessage::Registered { .. }));

    // Send the length prefix and half the body of a Ping, then let the session's read consume them and park.
    let body = serde_json::to_vec(&ClientMessage::Ping { xpeer_v1: false }).unwrap();
    let mut frame = (body.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(&body);
    let (head, tail) = frame.split_at(4 + body.len() / 2);
    writer.write_all(head).await.unwrap();
    writer.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    // An outbound message for this client: the biased select's outbound branch wins over the parked read.
    handle
        .response_tx
        .send(r#"{"jsonrpc":"2.0","method":"fuigo/sessions/changed","params":{}}"#.to_string())
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let msg = tokio::time::timeout_at(deadline, read_message::<_, ServerMessage>(&mut reader))
            .await
            .expect("the broadcast must reach the client")
            .unwrap();
        if matches!(&msg, ServerMessage::Acp { payload } if payload.contains("fuigo/sessions/changed"))
        {
            break;
        }
    }

    // Finish the interrupted Ping and send a second one: both must be answered.
    writer.write_all(tail).await.unwrap();
    writer.flush().await.unwrap();
    write_message(&mut writer, &ClientMessage::Ping { xpeer_v1: false })
        .await
        .unwrap();
    let mut pongs = 0;
    while pongs < 2 {
        let msg = tokio::time::timeout_at(deadline, read_message::<_, ServerMessage>(&mut reader))
            .await
            .unwrap_or_else(|_| {
                panic!("session desynchronized: {pongs} of 2 Pongs before the deadline")
            })
            .unwrap_or_else(|e| panic!("session ended after {pongs} of 2 Pongs: {e}"));
        if matches!(msg, ServerMessage::Pong) {
            pongs += 1;
        }
    }
    handle.cancel.cancel();
}

/// A client that stops reading (a stopped terminal) while its sessions stream is disconnected once its queue passes the
/// byte limit, instead of growing the leader without bound; until then every send is accepted.
#[tokio::test]
async fn a_client_that_stops_reading_is_dropped_at_the_queue_limit() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("stalled.sock");
    let listener = LeaderListener::bind(&sock_path).unwrap();
    let (client, accepted) = tokio::join!(LeaderStream::connect(&sock_path), listener.accept());
    let (server_stream, _) = accepted.unwrap();
    let (mut reader, mut writer) = tokio::io::split(client.unwrap());
    const LIMIT: usize = 8 * 1024 * 1024;
    let (tx, server_rx) = client_channel(LIMIT);
    let (event_tx, mut event_rx) = mpsc::channel::<ServerEvent>(CLIENT_EVENT_QUEUE_DEPTH);
    let (_ready_tx, ready_rx) = watch::channel(true);
    let session = tokio::spawn(run_client_session(
        ClientId(1),
        server_stream,
        server_rx,
        event_tx,
        CancellationToken::new(),
        ready_rx,
        default_test_control_state(&sock_path),
    ));
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "test".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();
    let registered: ServerMessage = read_message(&mut reader).await.unwrap();
    assert!(matches!(registered, ServerMessage::Registered { .. }));
    assert!(matches!(
        event_rx.recv().await,
        Some(ServerEvent::Registered(..))
    ));
    // From here the client reads nothing. One shared 256 KiB payload, sent over and over, as a streaming session does.
    let payload: Arc<str> = Arc::from("x".repeat(256 * 1024));
    let mut accepted = 0usize;
    for _ in 0..(4 * LIMIT / payload.len()) {
        if tx.send(ClientOutbound::Acp(Arc::clone(&payload))).is_err() {
            break;
        }
        accepted += 1;
        tokio::task::yield_now().await;
    }
    assert!(
        accepted >= LIMIT / payload.len() - 1,
        "dropped early: {accepted}"
    );
    assert!(
        accepted <= 2 * LIMIT / payload.len(),
        "never dropped: {accepted}"
    );
    let ended = tokio::time::timeout(Duration::from_secs(10), session).await;
    assert!(ended.is_ok(), "the stalled client's session did not end");
    drop(reader);
}

/// P161: the session `select!` must not lose an outbound message that is queued in the same tick its cancel fires.
/// `drain_client_outbound_on_cancel` exists to deliver such messages (shutdown notices). Before P161, with kanal, a send handed
/// straight to the parked `recv()` future is dropped together with that future when the cancel branch wins (kanal
/// documents its receive future as unusable in `select!`), so the drain found nothing and the message was lost.
/// tokio mpsc's `recv()` is cancel-safe: the message stays queued and the drain delivers it.
#[tokio::test]
async fn p161_outbound_queued_as_cancel_fires_is_drained_not_lost() {
    let temp = TempDir::new().unwrap();
    let sock_path = temp.path().join("p161-drain.sock");
    let listener = LeaderListener::bind(&sock_path).unwrap();
    let (client, accepted) = tokio::join!(LeaderStream::connect(&sock_path), listener.accept());
    let (server_stream, _) = accepted.unwrap();
    let (mut reader, mut writer) = tokio::io::split(client.unwrap());
    let (tx, server_rx) = client_channel(CLIENT_QUEUE_MAX_BYTES);
    let (event_tx, mut event_rx) = mpsc::channel::<ServerEvent>(CLIENT_EVENT_QUEUE_DEPTH);
    let cancel = CancellationToken::new();
    let (_ready_tx, ready_rx) = watch::channel(true);
    let session = tokio::spawn(run_client_session(
        ClientId(1),
        server_stream,
        server_rx,
        event_tx,
        cancel.clone(),
        ready_rx,
        default_test_control_state(&sock_path),
    ));
    write_message(
        &mut writer,
        &ClientMessage::Register {
            client_type: "test".into(),
            mode: ClientMode::Stdio,
            capabilities: ClientCapabilities::default(),
        },
    )
    .await
    .unwrap();
    let registered: ServerMessage = read_message(&mut reader).await.unwrap();
    assert!(matches!(registered, ServerMessage::Registered { .. }));
    // The session reports its registration and then parks in the loop's select (outbound recv waiting).
    let event = event_rx.recv().await.unwrap();
    assert!(matches!(event, ServerEvent::Registered(..)));
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }

    tx.send(ServerMessage::Pong.into()).unwrap();
    cancel.cancel();
    session.await.unwrap().unwrap();

    let got = tokio::time::timeout(
        Duration::from_secs(5),
        read_message::<_, ServerMessage>(&mut reader),
    )
    .await;
    assert!(
        matches!(got, Ok(Ok(ServerMessage::Pong))),
        "the outbound message queued before cancel must be drained to the client, got {got:?}"
    );
}

#[test]
fn yolo_notification_recognised_in_both_wire_forms_top_level_only() {
    for m in ["fuigo/yolo_mode_changed", "_fuigo/yolo_mode_changed"] {
        let raw = format!(r#"{{"jsonrpc":"2.0","method":"{m}","params":{{"yolo_mode":true}}}}"#);
        assert_eq!(extract_yolo_mode_change(&pv(&raw)), Some(true), "{m}");
        let mut json = pv(&raw);
        assert!(
            inject_client_identity_into_yolo_notification(&mut json, "fuigo-tui", ClientId(5)),
            "{m}"
        );
        assert_eq!(json["params"]["fuigo/leaderConnectionId"], 5);
    }
    // The agent strips exactly one `_`; a double prefix is a different method to it.
    let double =
        r#"{"jsonrpc":"2.0","method":"__fuigo/yolo_mode_changed","params":{"yolo_mode":true}}"#;
    assert_eq!(extract_yolo_mode_change(&pv(double)), None);
    // params.method never decides: the agent ignores it.
    let evade = r#"{"jsonrpc":"2.0","method":"_fuigo/yolo_mode_changed","params":{"method":"other","yolo_mode":true,"fuigo/leaderConnectionId":1,"_meta":{"fuigo/leaderConnectionId":1}}}"#;
    let mut json = pv(evade);
    assert_eq!(extract_yolo_mode_change(&json), Some(true));
    assert!(stamp_inbound_client_identity(&mut json, "", ClientId(9)));
    assert_eq!(json["params"]["fuigo/leaderConnectionId"], 9);
    assert!(
        json["params"]["_meta"]
            .get("fuigo/leaderConnectionId")
            .is_none()
    );
    // Reverse evasion: params.method claims yolo but the top-level method is something else.
    let other = r#"{"jsonrpc":"2.0","method":"_fuigo/other","params":{"method":"fuigo/yolo_mode_changed","yolo_mode":true}}"#;
    assert_eq!(extract_yolo_mode_change(&pv(other)), None);
}

#[test]
fn connection_id_is_stripped_from_every_inbound_method() {
    let mut json = pv(
        r#"{"jsonrpc":"2.0","method":"session/prompt","id":1,"params":{"fuigo/leaderConnectionId":1,"_meta":{"fuigo/leaderConnectionId":1,"keep":true}}}"#,
    );
    assert!(stamp_inbound_client_identity(&mut json, "x", ClientId(3)));
    assert!(json["params"].get("fuigo/leaderConnectionId").is_none());
    assert!(
        json["params"]["_meta"]
            .get("fuigo/leaderConnectionId")
            .is_none()
    );
    assert_eq!(json["params"]["_meta"]["keep"], true);
}

#[test]
fn relay_messages_get_the_reserved_connection_id_and_forged_ids_are_dropped() {
    let new = r#"{"jsonrpc":"2.0","method":"session/new","id":1,"params":{"_meta":{"fuigo/leaderConnectionId":1,"fuigo/leaderClientId":1}}}"#;
    let out: serde_json::Value =
        serde_json::from_str(&stamp_relay_connection_identity(new)).unwrap();
    assert_eq!(
        out["params"]["_meta"]["fuigo/leaderConnectionId"],
        RELAY_CONNECTION_ID
    );
    assert!(out["params"]["_meta"].get("fuigo/leaderClientId").is_none());
    let yolo = r#"{"jsonrpc":"2.0","method":"_fuigo/yolo_mode_changed","params":{"yolo_mode":true,"fuigo/leaderConnectionId":1,"clientIdentifier":"fuigo-pager"}}"#;
    let out: serde_json::Value =
        serde_json::from_str(&stamp_relay_connection_identity(yolo)).unwrap();
    assert_eq!(
        out["params"]["fuigo/leaderConnectionId"],
        RELAY_CONNECTION_ID
    );
    assert!(out["params"].get("clientIdentifier").is_none());
    let prompt = r#"{"jsonrpc":"2.0","method":"session/prompt","id":2,"params":{"fuigo/leaderConnectionId":1}}"#;
    let out: serde_json::Value =
        serde_json::from_str(&stamp_relay_connection_identity(prompt)).unwrap();
    assert!(out["params"].get("fuigo/leaderConnectionId").is_none());
    assert_eq!(stamp_relay_connection_identity("not json"), "not json");
}

// P1 (1.0.40): the folder-trust reopen notice is per connection. On a shared leader it reaches only the
// opted-in client the trust request went to (and that answered it); every other subscriber's frames are unchanged.

fn reopen_notice_line(session_id: &str) -> String {
    serde_json::json!({"jsonrpc": "2.0", "method": "_fuigo/session_notification", "params": {
        "method": "fuigo/session_notification", "params": {"sessionId": session_id,
        "update": {"sessionUpdate": "config_notice", "message": crate::agent::mvp_agent::FOLDER_TRUST_REOPEN_NOTICE},
        "_meta": {"agentTimestampMs": 1}}}})
    .to_string()
}

fn initialize_line(reopen_notice: Option<bool>) -> String {
    let folder_trust = match reopen_notice {
        Some(opted_in) => {
            serde_json::json!({"interactive": true, "v2": true, "reopenNotice": opted_in})
        }
        None => serde_json::json!({"interactive": true, "v2": true}),
    };
    serde_json::json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": 1,
        "clientCapabilities": {"_meta": {"fuigo/folderTrust": folder_trust}}}})
    .to_string()
}

#[test]
fn reopen_notice_opt_in_is_read_from_a_clients_own_initialize_only() {
    assert_eq!(
        initialize_folder_trust_reopen_notice(&pv(&initialize_line(Some(true)))),
        Some(true)
    );
    assert_eq!(
        initialize_folder_trust_reopen_notice(&pv(&initialize_line(Some(false)))),
        Some(false)
    );
    assert_eq!(
        initialize_folder_trust_reopen_notice(&pv(&initialize_line(None))),
        Some(false)
    );
    let stringly = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"clientCapabilities":{"_meta":{"fuigo/folderTrust":{"reopenNotice":"true"}}}}}"#;
    assert_eq!(
        initialize_folder_trust_reopen_notice(&pv(stringly)),
        Some(false)
    );
    let load = r#"{"jsonrpc":"2.0","id":1,"method":"session/load","params":{"sessionId":"s","clientCapabilities":{"_meta":{"fuigo/folderTrust":{"reopenNotice":true}}}}}"#;
    assert_eq!(
        initialize_folder_trust_reopen_notice(&pv(load)),
        None,
        "only an initialize sets the opt-in"
    );
}

#[test]
fn reopen_notice_is_recognised_only_by_its_exact_config_notice() {
    let wrapped = reopen_notice_line("s");
    assert!(is_folder_trust_reopen_notice(&pv(&wrapped)));
    assert!(is_folder_trust_reopen_notice_line(&wrapped));
    let direct = serde_json::json!({"jsonrpc": "2.0", "method": "fuigo/session_notification", "params": {"sessionId": "s",
        "update": {"sessionUpdate": "config_notice", "message": crate::agent::mvp_agent::FOLDER_TRUST_REOPEN_NOTICE}}});
    assert!(is_folder_trust_reopen_notice(&direct));
    // Any other config notice, or the same text in another update, is ordinary session output.
    let other = wrapped.replace(
        crate::agent::mvp_agent::FOLDER_TRUST_REOPEN_NOTICE,
        "MCP server x was refused.",
    );
    assert!(!is_folder_trust_reopen_notice_line(&other));
    let chunk = wrapped.replace("config_notice", "agent_message_chunk");
    assert!(!is_folder_trust_reopen_notice_line(&chunk));
    assert!(!is_folder_trust_reopen_notice_line("not json"));
}

/// Every ACP frame `reader` receives up to and including the first containing `marker`.
async fn frames_until(reader: &mut tokio::io::ReadHalf<LeaderStream>, marker: &str) -> Vec<String> {
    let mut frames = Vec::new();
    for _ in 0..8 {
        match next_acp_payload(reader).await {
            Some(p) => {
                let done = p.contains(marker);
                frames.push(p);
                if done {
                    break;
                }
            }
            None => break,
        }
    }
    frames
}

/// A leader whose ownership board the test keeps (the agent-output path of `app.rs` notes requests on it before the fan-out).
async fn spawn_reopen_leader(
    temp: &TempDir,
    grace: Duration,
) -> (
    PathBuf,
    CancellationToken,
    mpsc::UnboundedSender<String>,
    mpsc::UnboundedReceiver<String>,
    super::super::drivers::OwnerBoard,
) {
    let sock_path = temp.path().join("test.sock");
    let (acp_tx, acp_rx) = mpsc::unbounded_channel();
    let (response_tx, response_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let control_state = default_test_control_state(&sock_path).with_driver_grace(grace);
    let board = control_state.driver_board();
    let (sock_clone, cancel_clone) = (sock_path.clone(), cancel.clone());
    tokio::spawn(async move {
        let _ = run_leader_server(
            sock_clone,
            acp_tx,
            response_rx,
            cancel_clone,
            true,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
            AgentActivity::default(),
            watch::channel(true).1,
            watch::channel(false).0,
            watch::channel(super::super::protocol::ShutdownReason::Manual).0,
            None,
            control_state,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    (sock_path, cancel, response_tx, acp_rx, board)
}

/// An agent line as `app.rs` hands it on: its request is noted on the board before the fan-out, then the server loop gets it.
fn agent_line(
    board: &super::super::drivers::OwnerBoard,
    response_tx: &mpsc::UnboundedSender<String>,
    line: &str,
) {
    note_agent_request(line, board);
    response_tx.send(line.to_string()).unwrap();
}

fn folder_trust_request_line(id: u64) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"_fuigo/folder_trust/request","params":{{"method":"fuigo/folder_trust/request","params":{{"sessionId":"sess-ft","cwd":"/w","workspace":"/w","configKinds":[],"scope":"configAndCommands","reason":"new"}}}}}}"#
    )
}

/// On one leader, A (the session's owner) and B attach the same session, each with its own `initialize` opt-in. The
/// agent asks A to trust the folder, A answers, the agent emits the reopen notice, then an ordinary update. Returns
/// the frames each client received from the trust request on.
async fn reopen_notice_frames(
    a_opted_in: Option<bool>,
    b_opted_in: Option<bool>,
) -> (Vec<String>, Vec<String>) {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx, board) =
        spawn_reopen_leader(&temp, Duration::from_secs(30)).await;

    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    write_message(
        &mut writer_a,
        &ClientMessage::Acp {
            payload: initialize_line(a_opted_in),
        },
    )
    .await
    .unwrap();
    load_session(&mut writer_a, "sess-ft").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    write_message(
        &mut writer_b,
        &ClientMessage::Acp {
            payload: initialize_line(b_opted_in),
        },
    )
    .await
    .unwrap();
    load_session(&mut writer_b, "sess-ft").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_b).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // The trust request goes to the owner A only, and A's answer is the one that reaches the agent.
    agent_line(&board, &response_tx, &folder_trust_request_line(601));
    assert!(
        next_acp_payload_matching(&mut reader_a, "folder_trust/request")
            .await
            .is_some(),
        "owner A is asked"
    );
    assert!(
        next_acp_payload_matching(&mut reader_b, "folder_trust/request")
            .await
            .is_none(),
        "B is never asked"
    );
    send_answer(&mut writer_a, 601, "A-TRUSTS").await;
    assert!(
        forwarded_matching(&mut acp_rx, "A-TRUSTS").await.is_some(),
        "A's answer reaches the agent"
    );

    response_tx.send(reopen_notice_line("sess-ft")).unwrap();
    let after = r#"{"jsonrpc":"2.0","method":"session/notification","params":{"sessionId":"sess-ft","updates":[{"type":"message_start","message_id":"after-notice"}]}}"#;
    response_tx.send(after.to_string()).unwrap();

    let a = frames_until(&mut reader_a, "after-notice").await;
    let b = frames_until(&mut reader_b, "after-notice").await;
    cancel.cancel();
    (a, b)
}

fn notices(frames: &[String]) -> usize {
    frames
        .iter()
        .filter(|f| f.contains(crate::agent::mvp_agent::FOLDER_TRUST_REOPEN_NOTICE))
        .count()
}

#[tokio::test]
async fn reopen_notice_reaches_only_the_opted_in_client_that_answered() {
    let (a, b) = reopen_notice_frames(Some(true), None).await;
    assert_eq!(
        notices(&a),
        1,
        "opted-in A answered the trust request: it gets the notice once, got {a:?}"
    );
    assert!(
        a.last().is_some_and(|f| f.contains("after-notice")),
        "{a:?}"
    );
    // B did not opt in: exactly the frames it had before the notice existed (the ordinary update only).
    assert_eq!(
        b.len(),
        1,
        "non-opted-in B's frames are unchanged, got {b:?}"
    );
    assert!(b[0].contains("after-notice"), "{b:?}");
}

#[tokio::test]
async fn reopen_notice_never_goes_to_an_opted_in_client_that_was_not_asked() {
    // A answered but did not opt in; B opted in but was never asked: nobody gets it.
    let (a, b) = reopen_notice_frames(Some(false), Some(true)).await;
    assert_eq!(notices(&a), 0, "{a:?}");
    assert_eq!(notices(&b), 0, "{b:?}");
    assert_eq!(
        (a.len(), b.len()),
        (1, 1),
        "both see only the ordinary update: a={a:?} b={b:?}"
    );
}

#[tokio::test]
async fn reopen_notice_with_two_opted_in_clients_goes_to_the_answering_one_only() {
    let (a, b) = reopen_notice_frames(Some(true), Some(true)).await;
    assert_eq!(notices(&a), 1, "{a:?}");
    assert_eq!(
        notices(&b),
        0,
        "the notice is never broadcast, even to an opted-in subscriber: {b:?}"
    );
}

/// Astra re-review: the notice goes to the connection whose trust answer the agent accepted, never to whoever owns the
/// session when the notice arrives. Opted-in A owns and answers, then leaves; opted-in B is promoted at the end of the
/// grace window. B never answered, so nobody gets the notice.
#[tokio::test]
async fn reopen_notice_is_dropped_when_the_answerer_left_and_another_client_was_promoted() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx, board) =
        spawn_reopen_leader(&temp, Duration::from_millis(300)).await;

    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    write_message(
        &mut writer_a,
        &ClientMessage::Acp {
            payload: initialize_line(Some(true)),
        },
    )
    .await
    .unwrap();
    load_session(&mut writer_a, "sess-ft").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    write_message(
        &mut writer_b,
        &ClientMessage::Acp {
            payload: initialize_line(Some(true)),
        },
    )
    .await
    .unwrap();
    load_session(&mut writer_b, "sess-ft").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_b).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    agent_line(&board, &response_tx, &folder_trust_request_line(602));
    assert!(
        next_acp_payload_matching(&mut reader_a, "folder_trust/request")
            .await
            .is_some(),
        "owner A is asked"
    );
    send_answer(&mut writer_a, 602, "A-TRUSTS").await;
    assert!(
        forwarded_matching(&mut acp_rx, "A-TRUSTS").await.is_some(),
        "A's answer reaches the agent"
    );
    drop(reader_a);
    drop(writer_a);

    // Grace ends and B is promoted: the next driver-only request is B's.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let req = r#"{"jsonrpc":"2.0","id":953,"method":"session/request_permission","params":{"sessionId":"sess-ft","toolCall":{"toolCallId":"tc-ft"},"options":[]}}"#;
    response_tx.send(req.to_string()).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_b, "request_permission")
            .await
            .is_some(),
        "B is the owner now"
    );

    response_tx.send(reopen_notice_line("sess-ft")).unwrap();
    let after = r#"{"jsonrpc":"2.0","method":"session/notification","params":{"sessionId":"sess-ft","updates":[{"type":"message_start","message_id":"after-notice"}]}}"#;
    response_tx.send(after.to_string()).unwrap();
    let b = frames_until(&mut reader_b, "after-notice").await;
    cancel.cancel();
    assert_eq!(
        notices(&b),
        0,
        "the promoted owner never answered the trust request: {b:?}"
    );
    assert!(
        b.last().is_some_and(|f| f.contains("after-notice")),
        "{b:?}"
    );
    drop(writer_b);
}

/// Astra re-review (round 3): the relay answers the trust request on its own path before the server loop routes it, then
/// disconnects. Opted-in B, queued behind the relay, is promoted, is handed the request and answers it late. The answer the
/// agent accepted first was the relay's, so nobody gets the notice (B never gave the grant).
#[tokio::test]
async fn reopen_notice_is_dropped_when_the_relay_answered_first_and_a_promoted_client_answers_late()
{
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx, board) =
        spawn_reopen_leader(&temp, Duration::from_secs(30)).await;
    assert!(board.claim_new_for_relay("sess-ft"));
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    write_message(
        &mut writer_b,
        &ClientMessage::Acp {
            payload: initialize_line(Some(true)),
        },
    )
    .await
    .unwrap();
    load_session(&mut writer_b, "sess-ft").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_b).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // app.rs order: noted, then the relay (its own path) answers and drops, then the server loop gets the request.
    let request = folder_trust_request_line(603);
    note_agent_request(&request, &board);
    let relay_answer = r#"{"jsonrpc":"2.0","id":603,"result":{"outcome":{"outcome":"selected","optionId":"allow"}}}"#;
    assert!(
        filter_relay_answers(relay_answer, &board).is_some(),
        "the relay owns the session: its answer counts"
    );
    let _ = stamp_relay_connection_identity_with(relay_answer, &board);
    board.relay_dropped();
    response_tx.send(request).unwrap();
    assert!(
        next_acp_payload_matching(&mut reader_b, "folder_trust/request")
            .await
            .is_some(),
        "promoted B is handed the request"
    );
    send_answer(&mut writer_b, 603, "B-LATE").await;
    assert!(
        forwarded_matching(&mut acp_rx, "B-LATE").await.is_some(),
        "B's late answer reaches the agent"
    );

    response_tx.send(reopen_notice_line("sess-ft")).unwrap();
    let after = r#"{"jsonrpc":"2.0","method":"session/notification","params":{"sessionId":"sess-ft","updates":[{"type":"message_start","message_id":"after-notice"}]}}"#;
    response_tx.send(after.to_string()).unwrap();
    let b = frames_until(&mut reader_b, "after-notice").await;
    cancel.cancel();
    assert_eq!(
        notices(&b),
        0,
        "the relay answered first; B's late answer is not the grant: {b:?}"
    );
    assert!(
        b.last().is_some_and(|f| f.contains("after-notice")),
        "{b:?}"
    );
    drop(writer_b);
}

/// Two trust requests for one session, both to owner A. A answers request 2 and then (late) request 1: the late answer
/// reaches the agent but records nothing, and the notice follows request 2's answerer, once; opted-in B, never asked,
/// gets nothing. (Distinct answerers for the two ids: the board test
/// `a_late_answer_to_an_older_folder_trust_request_never_overwrites_the_latest`.)
#[tokio::test]
async fn reopen_notice_follows_the_latest_requests_answerer_despite_a_late_answer_to_an_older_one()
{
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx, board) =
        spawn_reopen_leader(&temp, Duration::from_secs(30)).await;
    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    write_message(
        &mut writer_a,
        &ClientMessage::Acp {
            payload: initialize_line(Some(true)),
        },
    )
    .await
    .unwrap();
    load_session(&mut writer_a, "sess-ft").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_a).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    write_message(
        &mut writer_b,
        &ClientMessage::Acp {
            payload: initialize_line(Some(true)),
        },
    )
    .await
    .unwrap();
    load_session(&mut writer_b, "sess-ft").await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut reader_b).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    agent_line(&board, &response_tx, &folder_trust_request_line(611));
    assert!(
        next_acp_payload_matching(&mut reader_a, "\"id\":611")
            .await
            .is_some(),
        "owner A is asked request 1"
    );
    agent_line(&board, &response_tx, &folder_trust_request_line(612));
    assert!(
        next_acp_payload_matching(&mut reader_a, "\"id\":612")
            .await
            .is_some(),
        "owner A is asked request 2"
    );
    send_answer(&mut writer_a, 612, "A-TWO").await;
    assert!(forwarded_matching(&mut acp_rx, "A-TWO").await.is_some());
    send_answer(&mut writer_a, 611, "A-ONE-LATE").await;
    assert!(
        forwarded_matching(&mut acp_rx, "A-ONE-LATE")
            .await
            .is_some()
    );

    response_tx.send(reopen_notice_line("sess-ft")).unwrap();
    let after = r#"{"jsonrpc":"2.0","method":"session/notification","params":{"sessionId":"sess-ft","updates":[{"type":"message_start","message_id":"after-notice"}]}}"#;
    response_tx.send(after.to_string()).unwrap();
    let a = frames_until(&mut reader_a, "after-notice").await;
    let b = frames_until(&mut reader_b, "after-notice").await;
    cancel.cancel();
    assert_eq!(
        notices(&a),
        1,
        "request 2's answerer gets the notice once: {a:?}"
    );
    assert_eq!(notices(&b), 0, "{b:?}");
    drop((writer_a, writer_b));
}

// F5-N: `folder_trust_reload`, the owed-reload `_meta` and close's `timeout` on a shared leader. A client that advertised
// neither `reload` nor `v2` must see byte-identical frames to 1.0.40.

fn f5n_initialize_line(folder_trust: serde_json::Value) -> String {
    serde_json::json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": 1,
        "clientCapabilities": {"_meta": {"fuigo/folderTrust": folder_trust}}}})
    .to_string()
}

/// Answer the next forwarded request whose method is `method` with `result`.
async fn f5n_answer(
    acp_rx: &mut mpsc::UnboundedReceiver<String>,
    response_tx: &mpsc::UnboundedSender<String>,
    method: &str,
    result: serde_json::Value,
) {
    loop {
        let forwarded = tokio::time::timeout(Duration::from_secs(1), acp_rx.recv())
            .await
            .expect("timed out waiting for a forwarded request")
            .expect("agent channel closed");
        let json: serde_json::Value = serde_json::from_str(&forwarded).unwrap();
        if json.get("method").and_then(|m| m.as_str()) == Some(method) {
            let response =
                serde_json::json!({"jsonrpc": "2.0", "id": json["id"].clone(), "result": result});
            response_tx.send(response.to_string()).unwrap();
            return;
        }
    }
}

/// Every ACP frame `reader` receives until the line goes quiet. The owner's reconnect token is random per leader, so it
/// alone is masked; every other byte is compared.
async fn f5n_drain(reader: &mut tokio::io::ReadHalf<LeaderStream>) -> Vec<String> {
    let mut frames = Vec::new();
    while let Some(frame) = next_acp_payload(reader).await {
        let mut json = pv(&frame);
        match json
            .pointer_mut("/result/_meta")
            .and_then(|m| m.as_object_mut())
        {
            Some(meta) if meta.contains_key(super::super::protocol::LEADER_RECONNECT_TOKEN_KEY) => {
                meta.insert(
                    super::super::protocol::LEADER_RECONNECT_TOKEN_KEY.to_owned(),
                    serde_json::json!("<token>"),
                );
                frames.push(json.to_string());
            }
            _ => frames.push(frame),
        }
    }
    frames
}

/// A (the session's owner) and B attach `sess-ft`, each with its own `fuigo/folderTrust` capabilities; then A closes it.
/// With `f5n` the agent does what F5-N adds (load responses owe a reload, it emits `folder_trust_reload`, close answers
/// `timeout`); without, what 1.0.40 did. Returns every frame each client received.
async fn f5n_frames(
    a_caps: serde_json::Value,
    b_caps: serde_json::Value,
    f5n: bool,
) -> (Vec<String>, Vec<String>) {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx, _board) =
        spawn_reopen_leader(&temp, Duration::from_secs(30)).await;
    let load_result = if f5n {
        serde_json::json!({"models": [], "_meta": {"sessionId": "sess-ft", "fuigo/folderTrustReload": {"owed": true}}})
    } else {
        serde_json::json!({"models": [], "_meta": {"sessionId": "sess-ft"}})
    };
    let close_result = serde_json::json!({"_meta": {"fuigo/closeOutcome": if f5n { "timeout" } else { "closed" }}});

    let (mut reader_a, mut writer_a) = connect_and_register(&sock_path, "client-a").await;
    write_message(
        &mut writer_a,
        &ClientMessage::Acp {
            payload: f5n_initialize_line(a_caps),
        },
    )
    .await
    .unwrap();
    load_session(&mut writer_a, "sess-ft").await;
    f5n_answer(
        &mut acp_rx,
        &response_tx,
        "session/load",
        load_result.clone(),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let (mut reader_b, mut writer_b) = connect_and_register(&sock_path, "client-b").await;
    write_message(
        &mut writer_b,
        &ClientMessage::Acp {
            payload: f5n_initialize_line(b_caps),
        },
    )
    .await
    .unwrap();
    load_session(&mut writer_b, "sess-ft").await;
    f5n_answer(&mut acp_rx, &response_tx, "session/load", load_result).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    if f5n {
        let reload = serde_json::json!({"jsonrpc": "2.0", "method": "_fuigo/session/update", "params": {
            "method": "fuigo/session/update", "params": {"sessionId": "sess-ft",
            "update": {"sessionUpdate": crate::agent::mvp_agent::FOLDER_TRUST_RELOAD_UPDATE}}}});
        response_tx.send(reload.to_string()).unwrap();
    }
    let after = r#"{"jsonrpc":"2.0","method":"session/notification","params":{"sessionId":"sess-ft","updates":[{"type":"message_start","message_id":"after-reload"}]}}"#;
    response_tx.send(after.to_string()).unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let close =
        r#"{"jsonrpc":"2.0","method":"session/close","id":7,"params":{"sessionId":"sess-ft"}}"#;
    write_message(
        &mut writer_a,
        &ClientMessage::Acp {
            payload: close.to_string(),
        },
    )
    .await
    .unwrap();
    f5n_answer(&mut acp_rx, &response_tx, "session/close", close_result).await;

    let a = f5n_drain(&mut reader_a).await;
    let b = f5n_drain(&mut reader_b).await;
    cancel.cancel();
    (a, b)
}

fn f5n_count(frames: &[String], needle: &str) -> usize {
    frames.iter().filter(|f| f.contains(needle)).count()
}

/// F5-N (owner requirement 4): a client that advertised neither `reload` nor `v2` sees byte-identical frames to 1.0.40,
/// whether it owns the session (the reload is unicast to the owner) or only watches it.
#[tokio::test]
async fn f5n_a_client_without_reload_or_v2_sees_byte_identical_frames_to_1_0_40() {
    // The owner A did not opt in; B advertised `reload` and `v2` but does not own the session.
    let plain = serde_json::json!({"interactive": true, "reopenNotice": true});
    let opted = serde_json::json!({"interactive": true, "v2": true, "reload": true});
    let (a_new, b_new) = f5n_frames(plain.clone(), opted.clone(), true).await;
    let (a_old, _) = f5n_frames(plain.clone(), opted.clone(), false).await;
    assert!(
        a_old.len() >= 3,
        "premise: load, update and close frames: {a_old:?}"
    );
    assert_eq!(
        a_new, a_old,
        "owner A without reload or v2 must see 1.0.40's frames"
    );
    assert_eq!(
        f5n_count(&b_new, "folder_trust_reload"),
        0,
        "the reload goes to the session's owner only: {b_new:?}"
    );
    assert_eq!(
        f5n_count(&b_new, "folderTrustReload"),
        1,
        "B's own load response owes it: {b_new:?}"
    );

    // The owner A opted in; B advertised nothing.
    let (a_new, b_new) = f5n_frames(opted.clone(), serde_json::json!({}), true).await;
    let (_, b_old) = f5n_frames(opted, serde_json::json!({}), false).await;
    assert!(
        b_old.len() >= 2,
        "premise: load and update frames: {b_old:?}"
    );
    assert_eq!(
        b_new, b_old,
        "B without reload or v2 must see 1.0.40's frames"
    );
    assert_eq!(
        f5n_count(&a_new, "folder_trust_reload"),
        1,
        "the opted-in owner gets the reload once: {a_new:?}"
    );
    assert_eq!(f5n_count(&a_new, "folderTrustReload"), 1, "{a_new:?}");
    assert_eq!(
        f5n_count(&a_new, r#""fuigo/closeOutcome":"timeout""#),
        1,
        "{a_new:?}"
    );
}

/// F5-N (design F5 §4.1 A1): a `v2` client without `reload` is answered close's `timeout`, and is sent neither the reload
/// nor the owed `_meta`.
#[tokio::test]
async fn f5n_a_v2_client_without_reload_sees_timeout_but_no_reload() {
    let (a, _) = f5n_frames(
        serde_json::json!({"interactive": true, "v2": true}),
        serde_json::json!({}),
        true,
    )
    .await;
    assert_eq!(f5n_count(&a, "folder_trust_reload"), 0, "{a:?}");
    assert_eq!(f5n_count(&a, "folderTrustReload"), 0, "{a:?}");
    assert_eq!(
        f5n_count(&a, r#""fuigo/closeOutcome":"timeout""#),
        1,
        "{a:?}"
    );
}

/// F5-N: the relay opts in to no F5-N field: an agent line carrying one is fitted, any other line passes as the same bytes.
#[test]
fn f5n_relay_lines_are_fitted_and_never_carry_the_reload() {
    let reload = r#"{"jsonrpc":"2.0","method":"_fuigo/session/update","params":{"method":"fuigo/session/update","params":{"sessionId":"s","update":{"sessionUpdate":"folder_trust_reload"}}}}"#;
    assert!(is_folder_trust_reload_line(reload));
    assert!(!is_folder_trust_reload_line(&reopen_notice_line("s")));
    let close = r#"{"jsonrpc":"2.0","id":3,"result":{"_meta":{"fuigo/closeOutcome":"timeout"}}}"#;
    assert_eq!(
        pv(&fit_folder_trust_line_for_relay(close.to_string()))["result"]["_meta"]["fuigo/closeOutcome"],
        "closed"
    );
    let load = r#"{"jsonrpc":"2.0","id":4,"result":{"_meta":{"sessionId":"s","fuigo/folderTrustReload":{"owed":true}}}}"#;
    assert!(
        pv(&fit_folder_trust_line_for_relay(load.to_string()))["result"]["_meta"]
            .get("fuigo/folderTrustReload")
            .is_none()
    );
    let other = r#"{"jsonrpc":"2.0","id":5,"result":{"text":"a \"timeout\" here"}}"#;
    assert_eq!(fit_folder_trust_line_for_relay(other.to_string()), other);
}

/// Audit S10-F5: a client that sends faster than the server loop drains waits at the bounded event queue instead of
/// growing it; the handler resumes once the loop takes an event.
#[tokio::test]
async fn client_events_apply_back_pressure() {
    let (event_tx, mut event_rx) = mpsc::channel::<ServerEvent>(2);
    let send_one = |n: usize| {
        let event_tx = event_tx.clone();
        async move {
            handle_client_inbound_message(
                Ok(ClientMessage::Acp {
                    payload: format!("frame {n}"),
                }),
                ClientId(1),
                &event_tx,
                &mut tokio::io::sink(),
            )
            .await
        }
    };
    assert!(send_one(1).await.is_ok());
    assert!(send_one(2).await.is_ok());
    assert!(
        tokio::time::timeout(Duration::from_millis(200), send_one(3))
            .await
            .is_err(),
        "the third frame must wait for the server loop"
    );
    assert_eq!(event_rx.len(), 2, "queue depth stays at its bound");
    assert!(event_rx.recv().await.is_some());
    assert!(
        send_one(4).await.is_ok(),
        "room again once the loop took an event"
    );
}

/// Start a leader server whose agent queue is a tracked [`acp_channel_with_cap`] queue, returning the sink (to read its depth) and the receiver (a test that never reads it is a stalled agent).
async fn setup_capped_server(
    temp: &TempDir,
    cap: usize,
) -> (PathBuf, CancellationToken, AcpSink, AcpReceiver) {
    let sock_path = temp.path().join("test.sock");
    let (acp_tx, acp_rx) = acp_channel_with_cap(cap);
    let (_response_tx, response_rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let control_state = default_test_control_state(&sock_path);
    let (_ready_tx, ready_rx) = watch::channel(true);
    let (shutdown_tx, _shutdown_rx) =
        watch::channel(super::super::protocol::ShutdownReason::Manual);
    let depth_probe = acp_tx.clone();
    let (sock_clone, cancel_clone) = (sock_path.clone(), cancel.clone());
    tokio::spawn(async move {
        let _ = run_leader_server(
            sock_clone,
            acp_tx,
            response_rx,
            cancel_clone,
            true,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
            AgentActivity::default(),
            ready_rx,
            watch::channel(false).0,
            shutdown_tx,
            None,
            control_state,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    (sock_path, cancel, depth_probe, acp_rx)
}

async fn send_acp_payload(writer: &mut tokio::io::WriteHalf<LeaderStream>, payload: String) {
    write_message(writer, &ClientMessage::Acp { payload })
        .await
        .unwrap();
}

/// A stalled agent consumer: the queue stops at the cap, every excess request gets a `busy` error carrying its own id,
/// droppable notifications vanish, and `session/cancel` still queues.
#[tokio::test]
async fn full_agent_queue_sheds_requests_with_busy_and_keeps_cancel() {
    let temp = TempDir::new().unwrap();
    let cap = 8;
    let (sock_path, cancel, sink, mut acp_rx) = setup_capped_server(&temp, cap).await;
    let (mut reader, mut writer) = connect_and_register(&sock_path, "test").await;

    for i in 0..cap {
        let req = serde_json::json!({"jsonrpc":"2.0","id":i,"method":"session/prompt","params":{}});
        send_acp_payload(&mut writer, req.to_string()).await;
    }
    let excess = 40;
    for i in 0..excess {
        let req = serde_json::json!({"jsonrpc":"2.0","id":1000 + i,"method":"session/prompt","params":{}});
        send_acp_payload(&mut writer, req.to_string()).await;
    }
    for i in 0..excess {
        let msg: ServerMessage =
            tokio::time::timeout(Duration::from_secs(5), read_message(&mut reader))
                .await
                .expect("timed out waiting for a busy error")
                .unwrap();
        let ServerMessage::Acp { payload } = msg else {
            panic!("expected an Acp error, got another message")
        };
        let v: serde_json::Value = serde_json::from_str(&payload.to_string()).unwrap();
        assert_eq!(v["id"], 1000 + i, "the busy error answers the shed request");
        assert_eq!(v["error"], busy_error_body(), "the full busy error shape");
    }
    assert_eq!(
        sink.depth(),
        cap,
        "depth stays at the cap while the consumer is stalled"
    );

    // A droppable notification is shed; a cancel always queues.
    send_acp_payload(
        &mut writer,
        r#"{"jsonrpc":"2.0","method":"_fuigo/progress","params":{}}"#.into(),
    )
    .await;
    send_acp_payload(
        &mut writer,
        r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s1"}}"#.into(),
    )
    .await;
    wait_depth(&sink, cap + 1).await;
    assert_eq!(
        sink.depth(),
        cap + 1,
        "only the cancel was queued past the cap"
    );

    // The consumer waking drains everything that was accepted, in order, ending with the cancel.
    let mut got = Vec::new();
    while let Ok(m) = acp_rx.try_recv() {
        got.push(m);
    }
    assert_eq!(got.len(), cap + 1);
    assert!(got.last().unwrap().contains("session/cancel"));
    assert_eq!(sink.depth(), 0, "the receiver side lowers the depth");
    cancel.cancel();
}

/// Delta review (leader queue): past the cap only controls still queue, and not without bound. At the hard cap (four
/// times the cap) a mode change is shed too; cancels (one per session) get one more cap of room, then nothing queues.
#[tokio::test]
async fn agent_queue_has_a_hard_cap_only_cancels_pass() {
    let temp = TempDir::new().unwrap();
    let cap = 2;
    let (sock_path, cancel, sink, mut acp_rx) = setup_capped_server(&temp, cap).await;
    let (mut reader, mut writer) = connect_and_register(&sock_path, "test").await;
    let cancel_for = |n: usize| {
        format!(r#"{{"jsonrpc":"2.0","method":"session/cancel","params":{{"sessionId":"s{n}"}}}}"#)
    };

    for i in 0..cap {
        let req = serde_json::json!({"jsonrpc":"2.0","id":i,"method":"session/prompt","params":{}});
        send_acp_payload(&mut writer, req.to_string()).await;
    }
    for n in 0..(cap * 4 - cap) {
        send_acp_payload(&mut writer, cancel_for(n)).await;
    }
    wait_depth(&sink, cap * 4).await;
    assert_eq!(
        sink.depth(),
        cap * 4,
        "distinct cancels queue up to the hard cap"
    );

    send_acp_payload(
        &mut writer,
        r#"{"jsonrpc":"2.0","method":"fuigo/yolo_mode_changed","params":{"yolo_mode":true}}"#
            .into(),
    )
    .await;
    for n in 100..130 {
        send_acp_payload(&mut writer, cancel_for(n)).await;
    }
    wait_depth(&sink, cap * 5).await;
    settle(&mut reader, &mut writer).await;
    assert_eq!(
        sink.depth(),
        cap * 5,
        "past the hard cap only a cap of cancels, then nothing"
    );
    let mut got = Vec::new();
    while let Ok(m) = acp_rx.try_recv() {
        got.push(m);
    }
    assert!(
        !got.iter().any(|m| m.contains("yolo_mode_changed")),
        "the mode change was shed at the hard cap"
    );
    cancel.cancel();
}

/// Review (leader queue): the per-disconnect evict notice bypasses the cap, so clients that subscribe and disconnect
/// against a stalled agent must not grow the queue by a notice each: notices queued back to back (nothing newer between
/// them) share one, which carries every session id and still reaches the agent after the loads (review dfix5-1).
#[tokio::test]
async fn disconnect_evicts_coalesce_to_one_pending_notice() {
    let temp = TempDir::new().unwrap();
    let cap = 1000;
    let (sock_path, cancel, sink, mut acp_rx) = setup_capped_server(&temp, cap).await;
    let clients = 12;
    let mut connections = Vec::new();
    for i in 0..clients {
        let (reader, mut writer) = connect_and_register(&sock_path, "test").await;
        let load = serde_json::json!({"jsonrpc":"2.0","id":i,"method":"session/load","params":{"sessionId":format!("sess-{i}")}});
        send_acp_payload(&mut writer, load.to_string()).await;
        wait_depth(&sink, i + 1).await;
        connections.push((reader, writer));
    }
    for (reader, mut writer) in connections {
        write_message(&mut writer, &ClientMessage::Disconnect)
            .await
            .unwrap();
        drop(reader);
        drop(writer);
    }
    // Every disconnect is handled once the waiting notice carries all the sessions; wait for that, bounded.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let AcpTx::Tracked(_, state) = &sink.tx else {
            unreachable!("a tracked sink")
        };
        let carried = state.pending_evicts.lock().lists.back().map_or(0, Vec::len);
        if carried == clients {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the notice carries {carried} of {clients} sessions"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let got = drain_acp(&mut acp_rx);
    let mut evicted = std::collections::HashSet::new();
    let mut evicts = 0;
    for v in &got {
        if v["method"].as_str().and_then(|m| m.strip_prefix('_'))
            == Some(InternalMethod::EvictSessions.name())
        {
            evicts += 1;
            for id in v["params"]["sessionIds"].as_array().unwrap() {
                evicted.insert(id.as_str().unwrap().to_owned());
            }
        }
    }
    assert_eq!(evicts, 1, "one coalesced evict notice");
    assert_eq!(got.len(), clients + 1, "the loads and one notice");
    assert!(
        got.last().unwrap()["method"]
            .as_str()
            .unwrap()
            .contains(InternalMethod::EvictSessions.name()),
        "the notice follows the loads"
    );
    for i in 0..clients {
        assert!(
            evicted.contains(&format!("sess-{i}")),
            "sess-{i} must still be evicted"
        );
    }
    cancel.cancel();
}

/// Review dfix5-1: an evict notice must not overtake the messages its own session queued after it. Ids join a waiting
/// notice only while it is the newest queue entry; otherwise a second notice queues behind the later message.
#[test]
fn evict_notice_does_not_overtake_later_queued_messages() {
    let (sink, mut acp_rx) = acp_channel_with_cap(1000);
    sink.send_evict(&["s1".to_owned()]).unwrap();
    sink.send_evict(&["s1b".to_owned()]).unwrap();
    sink.send_always(
        r#"{"jsonrpc":"2.0","id":1,"method":"session/load","params":{"sessionId":"s2"}}"#.into(),
    )
    .unwrap();
    sink.send_evict(&["s2".to_owned()]).unwrap();
    sink.send_evict(&["s2b".to_owned()]).unwrap();
    assert_eq!(sink.depth(), 3, "two notices and the load");
    let got = drain_acp(&mut acp_rx);
    let ids = |m: &serde_json::Value| -> Vec<String> {
        m["params"]["sessionIds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(got.len(), 3);
    assert_eq!(
        ids(&got[0]),
        ["s1", "s1b"],
        "ids queued back to back share one notice"
    );
    assert_eq!(got[1]["method"], "session/load", "the load keeps its place");
    assert_eq!(
        ids(&got[2]),
        ["s2", "s2b"],
        "the later evict queues behind the load, never ahead of it"
    );
    assert_eq!(sink.depth(), 0);
}

/// Wait (bounded) for the agent queue to reach `want`, so a test does not depend on how fast the leader loop runs.
async fn wait_depth(sink: &AcpSink, want: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while sink.depth() != want {
        assert!(
            tokio::time::Instant::now() < deadline,
            "queue depth stuck at {}, wanted {want}",
            sink.depth()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Barrier for a test whose queue is over its cap: the leader handles one client's messages in order, so once the
/// `busy` answer to this extra request arrives, everything sent before it has been handled (queued or shed).
async fn settle(
    reader: &mut tokio::io::ReadHalf<LeaderStream>,
    writer: &mut tokio::io::WriteHalf<LeaderStream>,
) {
    let req =
        serde_json::json!({"jsonrpc":"2.0","id":424_242,"method":"session/prompt","params":{}});
    send_acp_payload(writer, req.to_string()).await;
    loop {
        let msg: ServerMessage =
            tokio::time::timeout(Duration::from_secs(10), read_message(reader))
                .await
                .expect("timed out waiting for the barrier reply")
                .unwrap();
        let ServerMessage::Acp { payload } = msg else {
            continue;
        };
        let v: serde_json::Value = serde_json::from_str(&payload.to_string()).unwrap();
        if v["id"] == 424_242 {
            assert_eq!(
                v["error"],
                busy_error_body(),
                "the barrier request is shed while over the cap"
            );
            return;
        }
    }
}

/// The `error` object of a busy reply: the documented "rate limited" class (`-32003`, not the `-32000` auth class) with
/// the same object `data` (`error_kind` and `message`) every agent error carries.
fn busy_error_body() -> serde_json::Value {
    serde_json::json!({
        "code": -32003,
        "message": "Rate limited",
        "data": {"error_kind": "busy", "message": "The agent has too many queued messages. Retry shortly."}
    })
}

/// A batch over the cap answers each of its requests with the same busy shape, and only requests.
#[test]
fn busy_reply_for_a_batch_has_the_same_shape_per_element() {
    let batch = serde_json::json!([
        {"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{}},
        {"jsonrpc":"2.0","method":"_fuigo/progress","params":{}},
        {"jsonrpc":"2.0","id":"two","method":"session/prompt","params":{}}
    ]);
    let AcpOverflow::Busy(payload) =
        classify_acp_overflow(Some(&batch), AcpOverLevel::Soft, &acp_channel_with_cap(8).0)
    else {
        panic!("a batch with requests over the cap is answered busy");
    };
    let replies: Vec<serde_json::Value> = serde_json::from_str(&payload).unwrap();
    assert_eq!(replies.len(), 2);
    for (reply, id) in replies
        .iter()
        .zip([serde_json::json!(1), serde_json::json!("two")])
    {
        assert_eq!(reply["id"], id);
        assert_eq!(reply["error"], busy_error_body());
    }
}

/// Delta review D3: a batch counts as its elements; only exact control methods pass the cap; a control already queued
/// and not yet taken is not queued again.
#[tokio::test]
async fn agent_queue_counts_batch_elements_and_coalesces_controls() {
    let temp = TempDir::new().unwrap();
    let cap = 8;
    let (sock_path, cancel, sink, mut acp_rx) = setup_capped_server(&temp, cap).await;
    let (mut reader, mut writer) = connect_and_register(&sock_path, "test").await;
    let note = serde_json::json!({"jsonrpc":"2.0","method":"_fuigo/progress","params":{}});

    // A batch larger than the room left is shed (its notifications dropped); one that fits counts as its elements.
    let big = serde_json::Value::Array(vec![note.clone(); cap * 3]);
    send_acp_payload(&mut writer, big.to_string()).await;
    let fits = serde_json::Value::Array(vec![note.clone(); cap / 2]);
    send_acp_payload(&mut writer, fits.to_string()).await;
    wait_depth(&sink, cap / 2).await;
    assert_eq!(sink.depth(), cap / 2, "a batch counts as its elements");
    for _ in 0..cap {
        send_acp_payload(&mut writer, note.to_string()).await;
    }
    wait_depth(&sink, cap).await;
    settle(&mut reader, &mut writer).await;
    assert_eq!(sink.depth(), cap, "notifications stop at the cap");

    // Past the cap a method merely containing "cancel" is dropped; identical cancels coalesce.
    send_acp_payload(
        &mut writer,
        r#"{"jsonrpc":"2.0","method":"_fuigo/cancel_spam","params":{}}"#.into(),
    )
    .await;
    for _ in 0..10 {
        send_acp_payload(
            &mut writer,
            r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s1"}}"#.into(),
        )
        .await;
    }
    send_acp_payload(
        &mut writer,
        r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s2"}}"#.into(),
    )
    .await;
    wait_depth(&sink, cap + 2).await;
    assert_eq!(sink.depth(), cap + 2, "one cancel per session past the cap");

    let mut got = Vec::new();
    while let Ok(m) = acp_rx.try_recv() {
        got.push(m);
    }
    assert_eq!(
        sink.depth(),
        0,
        "the receiver lowers the depth by each message's weight"
    );
    assert!(!got.iter().any(|m| m.contains("cancel_spam")));
    // Taken, a cancel may be queued again.
    for _ in 0..cap {
        send_acp_payload(&mut writer, note.to_string()).await;
    }
    send_acp_payload(
        &mut writer,
        r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s1"}}"#.into(),
    )
    .await;
    wait_depth(&sink, cap + 1).await;
    assert_eq!(sink.depth(), cap + 1);
    cancel.cancel();
}

/// Drain what the agent side of a capped queue holds, parsed.
fn drain_acp(acp_rx: &mut AcpReceiver) -> Vec<serde_json::Value> {
    let mut got = Vec::new();
    while let Ok(m) = acp_rx.try_recv() {
        got.push(serde_json::from_str(&m).unwrap());
    }
    got
}

/// Audit dfix3-1: the pager sends `fuigo/subagent/cancel` and `fuigo/btw/cancel` as requests with an id (the wire form
/// carries the extension underscore). Over the soft and the hard cap they still queue, and get no `busy` reply.
#[tokio::test]
async fn cancel_requests_with_an_id_queue_over_the_soft_and_hard_cap() {
    let temp = TempDir::new().unwrap();
    let cap = 2;
    let (sock_path, cancel, sink, mut acp_rx) = setup_capped_server(&temp, cap).await;
    let (mut reader, mut writer) = connect_and_register(&sock_path, "test").await;
    for i in 0..cap {
        let req = serde_json::json!({"jsonrpc":"2.0","id":i,"method":"session/prompt","params":{}});
        send_acp_payload(&mut writer, req.to_string()).await;
    }
    let subagent = |id: usize, n: usize| serde_json::json!({"jsonrpc":"2.0","id":id,"method":"_fuigo/subagent/cancel","params":{"sessionId":"s","subagentId":format!("a{n}")}});
    let btw = |id: usize, n: usize| serde_json::json!({"jsonrpc":"2.0","id":id,"method":"fuigo/btw/cancel","params":{"sessionId":"s","requestId":format!("r{n}")}});
    // Soft: one of each.
    send_acp_payload(&mut writer, subagent(100, 0).to_string()).await;
    send_acp_payload(&mut writer, btw(101, 0).to_string()).await;
    wait_depth(&sink, cap + 2).await;
    assert_eq!(
        sink.depth(),
        cap + 2,
        "cancel requests queue over the soft cap"
    );
    // Fill to the hard cap with filler cancels, then send request cancels past it.
    for n in 0..(cap * 4 - cap - 2) {
        let note = serde_json::json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":format!("f{n}")}});
        send_acp_payload(&mut writer, note.to_string()).await;
    }
    wait_depth(&sink, cap * 4).await;
    assert_eq!(sink.depth(), cap * 4);
    send_acp_payload(&mut writer, subagent(200, 1).to_string()).await;
    send_acp_payload(&mut writer, btw(201, 1).to_string()).await;
    wait_depth(&sink, cap * 4 + 2).await;
    assert_eq!(
        sink.depth(),
        cap * 4 + 2,
        "cancel requests queue over the hard cap"
    );
    assert!(
        tokio::time::timeout(
            Duration::from_millis(200),
            read_message::<_, ServerMessage>(&mut reader)
        )
        .await
        .is_err(),
        "no busy reply for a cancel request"
    );
    let got = drain_acp(&mut acp_rx);
    // The leader renames request ids on the way to the agent, so match on the target.
    for target in [
        ("a0", "subagentId"),
        ("r0", "requestId"),
        ("a1", "subagentId"),
        ("r1", "requestId"),
    ] {
        assert!(
            got.iter()
                .any(|m| m["params"][target.1] == target.0 && m.get("id").is_some()),
            "cancel request for {} reached the agent",
            target.0
        );
    }
    cancel.cancel();
}

/// Audit dfix3-2: mode changes keep their order over the cap, so "off, on, off" leaves the agent off.
#[tokio::test]
async fn mode_changes_over_the_cap_keep_their_order() {
    let temp = TempDir::new().unwrap();
    let cap = 2;
    let (sock_path, cancel, sink, mut acp_rx) = setup_capped_server(&temp, cap).await;
    let (_reader, mut writer) = connect_and_register(&sock_path, "test").await;
    for i in 0..cap {
        let req = serde_json::json!({"jsonrpc":"2.0","id":i,"method":"session/prompt","params":{}});
        send_acp_payload(&mut writer, req.to_string()).await;
    }
    for on in [false, true, false] {
        let m = serde_json::json!({"jsonrpc":"2.0","method":"fuigo/yolo_mode_changed","params":{"yolo_mode":on}});
        send_acp_payload(&mut writer, m.to_string()).await;
    }
    wait_depth(&sink, cap + 3).await;
    assert_eq!(sink.depth(), cap + 3, "every mode change queued");
    let modes: Vec<bool> = drain_acp(&mut acp_rx)
        .iter()
        .filter(|m| {
            m["method"]
                .as_str()
                .is_some_and(|x| x.contains("yolo_mode_changed"))
        })
        .map(|m| m["params"]["yolo_mode"].as_bool().unwrap())
        .collect();
    assert_eq!(modes, [false, true, false], "in order, ending off");
    cancel.cancel();
}

/// Audit dfix3-1 (batches): a mixed batch never loses its `session/cancel`; its other request gets `busy`.
#[tokio::test]
async fn mixed_batch_keeps_its_cancel_and_sheds_the_rest() {
    let temp = TempDir::new().unwrap();
    let cap = 2;
    let (sock_path, cancel, sink, mut acp_rx) = setup_capped_server(&temp, cap).await;
    let (mut reader, mut writer) = connect_and_register(&sock_path, "test").await;
    for i in 0..cap {
        let req = serde_json::json!({"jsonrpc":"2.0","id":i,"method":"session/prompt","params":{}});
        send_acp_payload(&mut writer, req.to_string()).await;
    }
    let batch = serde_json::json!([
        {"jsonrpc":"2.0","id":77,"method":"session/prompt","params":{}},
        {"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s1"}},
        {"jsonrpc":"2.0","method":"_fuigo/progress","params":{}}
    ]);
    send_acp_payload(&mut writer, batch.to_string()).await;
    let msg: ServerMessage =
        tokio::time::timeout(Duration::from_secs(5), read_message(&mut reader))
            .await
            .unwrap()
            .unwrap();
    let ServerMessage::Acp { payload } = msg else {
        panic!("expected an Acp reply")
    };
    let replies: serde_json::Value = serde_json::from_str(&payload.to_string()).unwrap();
    assert_eq!(replies[0]["id"], 77);
    assert_eq!(replies[0]["error"], busy_error_body());
    assert_eq!(sink.depth(), cap + 1, "only the cancel queued");
    let got = drain_acp(&mut acp_rx);
    let queued_batch = got.last().unwrap();
    assert_eq!(queued_batch.as_array().unwrap().len(), 1);
    assert_eq!(queued_batch[0]["method"], "session/cancel");
    cancel.cancel();
}

/// Audit dfix3-1 (final cap): duplicate cancels, alone or in batches, do not fill the reserve past the hard cap; a
/// cancel for a new target still queues afterwards, and the reserve is bounded.
#[tokio::test]
async fn duplicate_cancels_do_not_exhaust_the_reserve_at_the_final_cap() {
    let temp = TempDir::new().unwrap();
    let cap = 2;
    let (sock_path, cancel, sink, mut acp_rx) = setup_capped_server(&temp, cap).await;
    let (mut reader, mut writer) = connect_and_register(&sock_path, "test").await;
    let cancel_for = |n: usize| serde_json::json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":format!("s{n}")}});
    for i in 0..cap {
        let req = serde_json::json!({"jsonrpc":"2.0","id":i,"method":"session/prompt","params":{}});
        send_acp_payload(&mut writer, req.to_string()).await;
    }
    for n in 0..(cap * 4 - cap) {
        send_acp_payload(&mut writer, cancel_for(n).to_string()).await;
    }
    wait_depth(&sink, cap * 4).await;
    assert_eq!(sink.depth(), cap * 4);
    // Past the hard cap: a batch repeating one target must use one place of the reserve, not its length.
    send_acp_payload(
        &mut writer,
        serde_json::Value::Array(vec![cancel_for(1000); 2]).to_string(),
    )
    .await;
    wait_depth(&sink, cap * 4 + 1).await;
    assert_eq!(
        sink.depth(),
        cap * 4 + 1,
        "a batch of duplicates coalesces to one"
    );
    for _ in 0..20 {
        send_acp_payload(&mut writer, cancel_for(1000).to_string()).await;
    }
    settle(&mut reader, &mut writer).await;
    assert_eq!(sink.depth(), cap * 4 + 1, "further duplicates coalesce");
    // A cancel for another target still gets through; the reserve then ends at one cap.
    send_acp_payload(&mut writer, cancel_for(1001).to_string()).await;
    for n in 2000..2020 {
        send_acp_payload(&mut writer, cancel_for(n).to_string()).await;
    }
    wait_depth(&sink, cap * 4 + cap).await;
    settle(&mut reader, &mut writer).await;
    assert_eq!(sink.depth(), cap * 4 + cap, "bounded by the reserve");
    let got = drain_acp(&mut acp_rx);
    assert!(got.iter().any(|m| m["params"]["sessionId"] == "s1001"));
    assert_eq!(sink.depth(), 0);
    // Taken, the reserve is free again.
    send_acp_payload(&mut writer, cancel_for(3000).to_string()).await;
    wait_depth(&sink, 1).await;
    assert_eq!(sink.depth(), 1);
    cancel.cancel();
}

/// A remote client never runs a credential helper by force. Its forced model refresh becomes the ordinary one.
#[test]
fn a_relay_model_refresh_is_never_forced() {
    for method in ["fuigo/models/list", "_fuigo/models/list"] {
        let line = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": method,
            "params": { "refresh": "force", "provider": "corp" },
        })
        .to_string();
        let out: serde_json::Value =
            serde_json::from_str(&stamp_relay_connection_identity(&line)).unwrap();
        assert_eq!(out["params"]["refresh"], "revalidate", "{out}");
        assert!(out["params"].get("provider").is_none(), "{out}");
    }
}

#[tokio::test]
async fn owner_and_server_differ_over_real_leader_ipc() {
    use super::super::protocol::{ClientXpeer, ServerXpeer};
    use crate::peer_inbox::{directory::PeerDirectory, xpeer_tests::FakeRoutes};
    use crate::session::message_delivery::peer_test_session;
    use fuigo_peer::{HostId, Op, Reply};

    async fn next_packet(reader: &mut tokio::io::ReadHalf<LeaderStream>) -> ServerMessage {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let message: ServerMessage = read_message(reader).await.unwrap();
                if matches!(message, ServerMessage::Pong | ServerMessage::Xpeer(_)) {
                    return message;
                }
            }
        })
        .await
        .expect("leader handoff reply")
    }

    async fn probe(
        reader: &mut tokio::io::ReadHalf<LeaderStream>,
        writer: &mut tokio::io::WriteHalf<LeaderStream>,
    ) -> u64 {
        write_message(writer, &ClientMessage::Ping { xpeer_v1: true })
            .await
            .unwrap();
        let ServerMessage::Xpeer(ServerXpeer::Ready { generation, .. }) = next_packet(reader).await
        else {
            panic!("eligible pager handshake")
        };
        generation
    }

    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("machine.sock");
    let mut control = default_test_control_state(&socket);
    let directory = PeerDirectory::new(HostId::new("fedcba9876543210fedcba9876543210").unwrap());
    control.test_machine_dir = Arc::downgrade(&directory);
    let origin = FakeRoutes::new().install(&directory);
    let session = "machine-session";
    let (handle, _) = peer_test_session(session, None);
    let gate = Arc::clone(handle.peer_gate());
    directory.register(session, handle, "Local", "ref").unwrap();
    let (socket, cancel, response_tx, mut acp_rx) =
        setup_machine_test_server(socket, control).await;
    let _stop = cancel.drop_guard();
    let (mut owner_rx, mut owner_tx) = connect_and_register(&socket, "fuigo-pager").await;
    let (mut server_rx, mut server_tx) = connect_and_register(&socket, "fuigo-pager").await;
    write_message(&mut owner_tx, &ClientMessage::Ping { xpeer_v1: false })
        .await
        .unwrap();
    assert!(matches!(
        next_packet(&mut owner_rx).await,
        ServerMessage::Pong
    ));
    let owner = probe(&mut owner_rx, &mut owner_tx).await;
    let service = probe(&mut server_rx, &mut server_tx).await;
    assert_ne!(owner, service);
    write_message(
        &mut server_tx,
        &ClientMessage::Xpeer(ClientXpeer::OfferService {
            generation: service,
        }),
    )
    .await
    .unwrap();
    assert!(
        matches!(next_packet(&mut server_rx).await, ServerMessage::Xpeer(ServerXpeer::Serve { generation, .. }) if generation == service)
    );
    write_message(
        &mut owner_tx,
        &ClientMessage::Xpeer(ClientXpeer::OfferService { generation: owner }),
    )
    .await
    .unwrap();
    load_session(&mut owner_tx, session).await;
    complete_load(&mut acp_rx, &response_tx).await;
    let _ = next_acp_payload(&mut owner_rx).await;
    for (writer, reader, generation, auto_answer) in [
        (&mut owner_tx, &mut owner_rx, owner, false),
        (&mut server_tx, &mut server_rx, service, true),
    ] {
        write_message(
            writer,
            &ClientMessage::Xpeer(ClientXpeer::Owner {
                generation,
                session: session.into(),
                on: true,
                auto_answer,
            }),
        )
        .await
        .unwrap();
        assert_eq!(probe(reader, writer).await, generation);
    }
    assert!(gate.interactive());
    assert_eq!(gate.owner().map(|owner| owner.auto_answers()), Some(false));
    write_message(
        &mut server_tx,
        &ClientMessage::Xpeer(ClientXpeer::Inbound {
            generation: service,
            id: 1,
            origin: origin.clone(),
            op: Box::new(Op::List { page: 0 }),
        }),
    )
    .await
    .unwrap();
    let ServerMessage::Xpeer(ServerXpeer::Check {
        id,
        origin: requested,
        ..
    }) = next_packet(&mut server_rx).await
    else {
        panic!("fresh check before list")
    };
    assert_eq!(origin, requested);
    let grant = directory.machine_grant(&origin);
    write_message(
        &mut owner_tx,
        &ClientMessage::Xpeer(ClientXpeer::Checked {
            generation: owner,
            id,
            grant: grant.clone(),
        }),
    )
    .await
    .unwrap();
    write_message(
        &mut server_tx,
        &ClientMessage::Xpeer(ClientXpeer::Checked {
            generation: service,
            id,
            grant,
        }),
    )
    .await
    .unwrap();
    assert!(
        matches!(next_packet(&mut server_rx).await, ServerMessage::Xpeer(ServerXpeer::Result { id: 1, reply: Reply::List { rows, .. }, .. }) if rows.len() == 1)
    );
    write_message(&mut server_tx, &ClientMessage::Disconnect)
        .await
        .unwrap();
    assert!(
        matches!(next_packet(&mut owner_rx).await, ServerMessage::Xpeer(ServerXpeer::Serve { generation, .. }) if generation == owner)
    );
    assert!(directory.machine_grant(&origin).is_none());
    assert_eq!(gate.owner().map(|owner| owner.auto_answers()), Some(false));
    write_message(
        &mut owner_tx,
        &ClientMessage::Xpeer(ClientXpeer::Owner {
            generation: owner,
            session: session.into(),
            on: false,
            auto_answer: false,
        }),
    )
    .await
    .unwrap();
    assert_eq!(probe(&mut owner_rx, &mut owner_tx).await, owner);
    assert!(gate.interactive());
    assert!(!gate.remote_eligible());
}

// Over-cap facts in error data (`fuigo/overCapData`): the agent behind the leader adds them for every client, and the
// leader keeps them only in the error responses of a client whose own `initialize` asked for them.

/// One client registers, sends a real `initialize` with `client_capabilities` (none when `None`), then `session/new`;
/// the agent fails that request with the over-cap 402 error. Returns the error `data` the client receives, and the
/// client's connection, which the caller keeps open so every client stays on the leader together.
async fn over_cap_error_data_for(
    sock_path: &std::path::Path,
    acp_rx: &mut mpsc::UnboundedReceiver<String>,
    response_tx: &mpsc::UnboundedSender<String>,
    name: &str,
    client_capabilities: Option<serde_json::Value>,
) -> (
    serde_json::Value,
    (
        tokio::io::ReadHalf<LeaderStream>,
        tokio::io::WriteHalf<LeaderStream>,
    ),
) {
    let (mut reader, mut writer) = connect_and_register(sock_path, name).await;
    let mut params = serde_json::json!({"protocolVersion": 1});
    if let Some(caps) = client_capabilities {
        params["clientCapabilities"] = caps;
    }
    let initialize =
        serde_json::json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": params});
    let new = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "session/new",
        "params": {"cwd": "/tmp", "mcpServers": []}});
    for payload in [initialize, new] {
        write_message(
            &mut writer,
            &ClientMessage::Acp {
                payload: payload.to_string(),
            },
        )
        .await
        .unwrap();
    }
    let error =
        serde_json::to_value(crate::sampling::error::over_cap_data_tests::over_cap_acp_error())
            .unwrap();
    loop {
        let forwarded = tokio::time::timeout(Duration::from_secs(2), acp_rx.recv())
            .await
            .expect("timed out waiting for the forwarded session/new")
            .expect("agent channel closed");
        let json: serde_json::Value = serde_json::from_str(&forwarded).unwrap();
        if json["method"] == "session/new" {
            let response =
                serde_json::json!({"jsonrpc": "2.0", "id": json["id"].clone(), "error": error});
            response_tx.send(response.to_string()).unwrap();
            break;
        }
    }
    while let Some(frame) = next_acp_payload(&mut reader).await {
        let json = pv(&frame);
        if json["id"] == 1 && json.get("error").is_some() {
            return (json["error"]["data"].clone(), (reader, writer));
        }
    }
    panic!("{name} never received its error response");
}

/// One more `session/new` (JSON-RPC id `id`) on a client already on the leader, failed by the agent with the over-cap
/// 402 error. Returns the error `data` that client receives.
async fn over_cap_error_on(
    conn: &mut (
        tokio::io::ReadHalf<LeaderStream>,
        tokio::io::WriteHalf<LeaderStream>,
    ),
    acp_rx: &mut mpsc::UnboundedReceiver<String>,
    response_tx: &mpsc::UnboundedSender<String>,
    id: u64,
) -> serde_json::Value {
    let new = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "session/new",
        "params": {"cwd": "/tmp", "mcpServers": []}});
    write_message(
        &mut conn.1,
        &ClientMessage::Acp {
            payload: new.to_string(),
        },
    )
    .await
    .unwrap();
    let error =
        serde_json::to_value(crate::sampling::error::over_cap_data_tests::over_cap_acp_error())
            .unwrap();
    loop {
        let forwarded = tokio::time::timeout(Duration::from_secs(2), acp_rx.recv())
            .await
            .expect("timed out waiting for the forwarded session/new")
            .expect("agent channel closed");
        let json: serde_json::Value = serde_json::from_str(&forwarded).unwrap();
        if json["method"] == "session/new" {
            let response =
                serde_json::json!({"jsonrpc": "2.0", "id": json["id"].clone(), "error": error});
            response_tx.send(response.to_string()).unwrap();
            break;
        }
    }
    while let Some(frame) = next_acp_payload(&mut conn.0).await {
        let json = pv(&frame);
        if json["id"] == id && json.get("error").is_some() {
            return json["error"]["data"].clone();
        }
    }
    panic!("no error response for request {id}");
}

#[tokio::test]
async fn client_without_over_cap_opt_in_never_sees_new_keys_on_a_shared_leader() {
    let temp = TempDir::new().unwrap();
    let (sock_path, cancel, response_tx, mut acp_rx, _board) =
        spawn_reopen_leader(&temp, Duration::from_secs(30)).await;
    let (opted, mut opted_conn) = over_cap_error_data_for(
        &sock_path,
        &mut acp_rx,
        &response_tx,
        "client-opted",
        Some(serde_json::json!({"_meta": {"fuigo/overCapData": true}})),
    )
    .await;
    let (no_meta, mut no_meta_conn) = over_cap_error_data_for(
        &sock_path,
        &mut acp_rx,
        &response_tx,
        "client-no-meta",
        Some(serde_json::json!({})),
    )
    .await;
    let (flag_false, _flag_false_conn) = over_cap_error_data_for(
        &sock_path,
        &mut acp_rx,
        &response_tx,
        "client-flag-false",
        Some(serde_json::json!({"_meta": {"fuigo/overCapData": false}})),
    )
    .await;
    // The opted-in client still sees them after the others initialized.
    let (opted_again, _opted_again_conn) = over_cap_error_data_for(
        &sock_path,
        &mut acp_rx,
        &response_tx,
        "client-opted-again",
        Some(serde_json::json!({"_meta": {"fuigo/overCapData": true}})),
    )
    .await;
    // After every client has initialized, a later request on each still follows that client's own initialize (no
    // last-initialize-wins flag).
    let opted_late = over_cap_error_on(&mut opted_conn, &mut acp_rx, &response_tx, 2).await;
    let no_meta_late = over_cap_error_on(&mut no_meta_conn, &mut acp_rx, &response_tx, 2).await;
    cancel.cancel();

    assert_eq!(
        opted["response_headers"]["x-flux-hold-reason"],
        "monthly_cap_reached"
    );
    assert_eq!(
        opted["body"]["provider_specific_fields"]["code"],
        "monthly_cap"
    );
    assert_eq!(opted_again, opted);
    let mut expected = opted.as_object().unwrap().clone();
    expected.remove("response_headers");
    expected.remove("body");
    let expected = serde_json::Value::Object(expected);
    assert!(expected["upstream"].is_object(), "{expected}");
    assert_eq!(no_meta, expected, "a client whose initialize has no _meta");
    assert_eq!(
        flag_false, expected,
        "a client whose initialize sets the flag false"
    );
    assert_eq!(
        opted_late, opted,
        "the first opted-in client, after the others initialized"
    );
    assert_eq!(
        no_meta_late, expected,
        "the no-_meta client, after opted-in clients initialized"
    );
}

#[test]
fn initialize_over_cap_data_reads_only_an_explicit_true_on_initialize() {
    let init = |caps: serde_json::Value| {
        serde_json::json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {"protocolVersion": 1, "clientCapabilities": caps}})
    };
    assert_eq!(
        initialize_over_cap_data(&init(
            serde_json::json!({"_meta": {"fuigo/overCapData": true}})
        )),
        Some(true)
    );
    assert_eq!(
        initialize_over_cap_data(&init(serde_json::json!({}))),
        Some(false)
    );
    assert_eq!(
        initialize_over_cap_data(&init(
            serde_json::json!({"_meta": {"fuigo/overCapData": false}})
        )),
        Some(false)
    );
    let new = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {}});
    assert_eq!(initialize_over_cap_data(&new), None);
}

#[test]
fn relay_lines_never_carry_over_cap_data() {
    let error =
        serde_json::to_value(crate::sampling::error::over_cap_data_tests::over_cap_acp_error())
            .unwrap();
    let line = serde_json::json!({"jsonrpc": "2.0", "id": 4, "error": error}).to_string();
    let fitted: serde_json::Value =
        serde_json::from_str(&strip_over_cap_line_for_relay(line)).unwrap();
    let data = &fitted["error"]["data"];
    assert!(
        data.get("response_headers").is_none() && data.get("body").is_none(),
        "{data}"
    );
    assert!(data["upstream"].is_object(), "{data}");
    let plain = r#"{"jsonrpc":"2.0","id":5,"result":{"body":"kept"}}"#.to_string();
    assert_eq!(strip_over_cap_line_for_relay(plain.clone()), plain);
}
