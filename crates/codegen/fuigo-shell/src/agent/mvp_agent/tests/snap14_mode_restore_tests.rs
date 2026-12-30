//! F3-SNAP-14, end to end through the real `load_session`, `fuigo/yolo_mode_changed` and `fuigo/session/fork`:
//! the shell is the one source of a session's approval mode. It stores the effective mode in order, restores it on the
//! owner's load and reports what it applied, and a foreign attach gets nothing.
//!
//! Real agent, env redirected, so it runs alone in its own process.

use std::sync::Arc;

use agent_client_protocol::{self as acp, Agent as _};
use fuigo_test_support::EnvGuard;
use serde_json::json;

use crate::leader::protocol::{
    LEADER_CONNECTION_ID_KEY, LEADER_FOREIGN_DRIVER_KEY, LEADER_OWNED_SESSIONS_KEY, RECONNECT_PERMISSION_MODE_KEY,
};
use crate::session::info::Info;
use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};

const PREFIX: &str = "agent::mvp_agent::tests::snap14_mode_restore_tests::";
const RESTORE: &str = "fuigo/restorePermissionMode";

async fn seed(cwd: &std::path::Path, id: &str, stored: Option<&str>) {
    let info = Info { id: acp::SessionId::new(id), cwd: cwd.to_string_lossy().into_owned() };
    JsonlStorageAdapter::new().init_session(&info, acp::ModelId::new("test-model")).await.expect("init session");
    if let Some(mode) = stored {
        crate::session::persistence::write_permission_mode_marker(&info, mode).await.expect("stored mode");
    }
}

/// A TUI load: the window's own mode in `yoloMode`/`autoMode`, and (`restore`) the ask to restore the stored mode.
async fn load(
    agent: &crate::agent::mvp_agent::MvpAgentHandle,
    cwd: &std::path::Path,
    id: &str,
    foreign: bool,
    restore: bool,
    window_auto: bool,
) -> Option<String> {
    load_with(agent, cwd, id, foreign, restore, window_auto, false).await
}

/// [`load`], with `from_cli` the TUI's mark that its mode is a command-line flag.
async fn load_with(
    agent: &crate::agent::mvp_agent::MvpAgentHandle,
    cwd: &std::path::Path,
    id: &str,
    foreign: bool,
    restore: bool,
    window_auto: bool,
    from_cli: bool,
) -> Option<String> {
    let mut meta = json!({
        LEADER_CONNECTION_ID_KEY: 7, LEADER_FOREIGN_DRIVER_KEY: foreign,
        "yoloMode": false, "autoMode": window_auto,
    });
    if restore {
        meta[RESTORE] = json!(true);
    }
    if from_cli {
        meta["fuigo/permissionModeFromCli"] = json!(true);
    }
    let req = acp::LoadSessionRequest::new(acp::SessionId::new(id), cwd.to_path_buf()).meta(meta.as_object().cloned());
    let resp = tokio::time::timeout(std::time::Duration::from_secs(120), agent.load_session(req))
        .await
        .expect("load timed out")
        .expect("load failed");
    resp.meta.as_ref().and_then(|m| m.get(RESTORE)).and_then(|v| v.as_str()).map(str::to_owned)
}

/// The session's effective (yolo, auto), read after a command-queue barrier.
async fn live(agent: &crate::agent::mvp_agent::MvpAgentHandle, id: &str) -> (bool, bool) {
    let handle = agent.resident_handle(&acp::SessionId::new(id)).expect("resident");
    let (tx, rx) = tokio::sync::oneshot::channel();
    handle.cmd_tx.send(crate::session::SessionCommand::GetToolOverrides { respond_to: tx }).expect("actor alive");
    rx.await.expect("barrier");
    (handle.permission_handle.is_yolo_mode(), handle.permission_handle.is_auto_mode())
}

fn stored(id: &str) -> Option<String> {
    crate::session::persistence::find_summary_by_session_id(id).and_then(|s| s.permission_mode)
}

async fn notify(agent: &crate::agent::mvp_agent::MvpAgentHandle, id: &str, mut params: serde_json::Value) {
    params[LEADER_OWNED_SESSIONS_KEY] = json!([id]);
    let raw = serde_json::value::to_raw_value(&params).expect("params");
    agent
        .ext_notification(acp::ExtNotification::new("fuigo/yolo_mode_changed".to_owned(), Arc::from(raw)))
        .await
        .expect("ext_notification");
}

/// Runs `body` against a real leader-mode agent in its own process (`test` is the calling test's name).
fn run<F, Fut>(test: &str, body: F)
where
    F: FnOnce(crate::agent::mvp_agent::MvpAgentHandle, std::path::PathBuf) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    run_with(test, |_| {}, body)
}

/// [`run`], with `configure` applied to the agent's config first.
fn run_with<F, Fut>(test: &str, configure: impl FnOnce(&mut crate::agent::config::Config), body: F)
where
    F: FnOnce(crate::agent::mvp_agent::MvpAgentHandle, std::path::PathBuf) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let Some(_home) = fuigo_test_support::env::fresh_process_home(&format!("{PREFIX}{test}")) else {
        return;
    };
    fuigo_extra_ca::ensure_default_crypto_provider();
    let mock_rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().expect("mock runtime");
    let server = mock_rt.block_on(fuigo_test_support::MockInferenceServer::start()).expect("mock server");
    let home = tempfile::tempdir().expect("home");
    let workdir = tempfile::tempdir().expect("workdir");
    let url = server.url();
    let _env = [
        EnvGuard::set("HOME", home.path()),
        EnvGuard::set("USERPROFILE", home.path()),
        EnvGuard::set("FUIGO_CLI_CHAT_PROXY_BASE_URL", &url),
        EnvGuard::set("FUIGO_API_BASE_URL", &url),
        EnvGuard::set("FUIGO_API_KEY", "test-key-for-ci"),
        EnvGuard::set("FUIGO_TELEMETRY_ENABLED", "false"),
        EnvGuard::set("FUIGO_FEEDBACK_ENABLED", "false"),
        EnvGuard::set("FUIGO_TRACE_UPLOAD", "false"),
        EnvGuard::set("FUIGO_TURN_SUMMARY", "false"),
        EnvGuard::unset("FUIGO_MODELS_BASE_URL"),
        EnvGuard::unset("FUIGO_MODELS_LIST_URL"),
    ];

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("agent runtime");
    tokio::task::LocalSet::new().block_on(&rt, async {
        let mut agent_config = crate::agent::config::Config::default();
        configure(&mut agent_config);
        let (tx, mut gw_rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::task::spawn_local(async move {
            while let Some(message) = gw_rx.recv().await {
                match message {
                    fuigo_acp_lib::AcpClientMessage::ExtNotification(args) => {
                        let _ = args.response_tx.send(Ok(()));
                    }
                    fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                        let _ = args.response_tx.send(Ok(()));
                    }
                    _ => {}
                }
            }
        });
        let mut agent = crate::agent::mvp_agent::MvpAgent::new(
            crate::agent::mvp_agent::GatewaySender::new(tx),
            &agent_config,
            std::sync::Arc::new(agent_config.create_auth_manager()),
            None,
        )
        .expect("agent");
        agent.set_leader_mode();
        let init = agent
            .initialize(
                acp::InitializeRequest::new(acp::ProtocolVersion::V1)
                    .client_capabilities(acp::ClientCapabilities::new().fs(acp::FileSystemCapabilities::new()).terminal(false))
                    .meta(
                        json!({
                            "startupHints": {"nonInteractive": true, "skipGitStatus": true, "skipProjectLayout": true},
                            "clientType": "snap14-mode-restore",
                            "clientVersion": "0.0-test",
                        })
                        .as_object()
                        .cloned(),
                    ),
            )
            .await
            .expect("initialize");
        let method = init.auth_methods.iter().find(|m| &*m.id().0 == "fuigo.api_key").expect("api key auth method");
        agent
            .authenticate(acp::AuthenticateRequest::new(method.id().clone()).meta(json!({ "headless": true }).as_object().cloned()))
            .await
            .expect("authenticate");
        body(agent, workdir.path().to_path_buf()).await;
    });
}

/// The real load path: the owner's cold load restores the stored mode over the window's and reports what it applied.
#[test]
#[serial_test::serial]
fn owner_load_restores_and_reports_the_stored_mode() {
    run("owner_load_restores_and_reports_the_stored_mode", |agent, cwd| async move {
        seed(&cwd, "owner-aa", Some("always-approve")).await;
        assert_eq!(load(&agent, &cwd, "owner-aa", false, true, false).await.as_deref(), Some("always-approve"));
        assert_eq!(live(&agent, "owner-aa").await, (true, false), "the owner's load runs the stored mode");
    });
}

/// A second owner load of the now-resident session keeps its own mode: the window's Auto raises nothing.
#[test]
#[serial_test::serial]
fn second_owner_load_keeps_the_restored_mode() {
    run("second_owner_load_keeps_the_restored_mode", |agent, cwd| async move {
        seed(&cwd, "owner-ask", Some("ask")).await;
        for attempt in ["cold", "resident"] {
            assert_eq!(load(&agent, &cwd, "owner-ask", false, true, true).await.as_deref(), Some("ask"), "{attempt}");
            assert_eq!(live(&agent, "owner-ask").await, (false, false), "{attempt}");
        }
        assert_eq!(stored("owner-ask").as_deref(), Some("ask"));
    });
}

#[test]
#[serial_test::serial]
fn the_new_owner_can_tighten_before_a_late_change_from_the_old_owner() {
    run(
        "the_new_owner_can_tighten_before_a_late_change_from_the_old_owner",
        |agent, cwd| async move {
            seed(&cwd, "shared", Some("always-approve")).await;
            load(&agent, &cwd, "shared", false, true, false).await;
            let change = |mode: &str, owned: &str| {
                let params = json!({
                    "sessionId": "shared", "permission_mode": mode, LEADER_OWNED_SESSIONS_KEY: [owned],
                });
                acp::ExtRequest::new(
                    "fuigo/yolo_mode_changed",
                    serde_json::value::to_raw_value(&params).unwrap().into(),
                )
            };
            agent
                .ext_method(change("ask", "shared"))
                .await
                .expect("owner can tighten");
            assert!(
                agent
                    .ext_method(change("always-approve", "other"))
                    .await
                    .is_err()
            );
            assert_eq!(live(&agent, "shared").await, (false, false));
            assert_eq!(stored("shared").as_deref(), Some("ask"));
        },
    );
}

fn reconnect(cwd: &std::path::Path, id: &str, foreign: bool, yolo: bool) -> acp::LoadSessionRequest {
    let meta = json!({
        LEADER_CONNECTION_ID_KEY: 8, LEADER_FOREIGN_DRIVER_KEY: foreign,
        RECONNECT_PERMISSION_MODE_KEY: true, "fuigo/permissionModeFromCli": true,
        "yoloMode": yolo, "autoMode": false,
    });
    acp::LoadSessionRequest::new(acp::SessionId::new(id), cwd.to_path_buf()).meta(meta.as_object().cloned())
}

#[test]
#[serial_test::serial]
fn only_the_owner_reconnect_repairs_an_unanswered_mode_change() {
    run("only_the_owner_reconnect_repairs_an_unanswered_mode_change", |agent, cwd| async move {
        let id = "shared";
        seed(&cwd, id, Some("ask")).await;
        load(&agent, &cwd, id, false, true, false).await;
        load(&agent, &cwd, id, true, true, false).await;
        let change = json!({
            "sessionId": id, "permission_mode": "always-approve", LEADER_OWNED_SESSIONS_KEY: [id],
        });
        agent.ext_method(acp::ExtRequest::new(
            "fuigo/yolo_mode_changed",
            serde_json::value::to_raw_value(&change).unwrap().into(),
        )).await.unwrap();
        agent.load_session(reconnect(&cwd, id, true, false)).await.unwrap();
        assert_eq!(live(&agent, id).await, (true, false), "a viewer cannot reset the owner");
        agent.load_session(reconnect(&cwd, id, false, false)).await.unwrap();
        let handle = agent.resident_handle(&acp::SessionId::new(id)).unwrap();
        assert!(!handle.yolo_mode, "subagents inherit Ask");
        assert!(!handle.permission_handle.is_yolo_mode() && !handle.permission_handle.is_auto_mode());
        assert_eq!(stored(id).as_deref(), Some("ask"));
    });
}

#[test]
#[serial_test::serial]
fn reconnect_cannot_release_work_without_a_mode_acknowledgement() {
    run("reconnect_cannot_release_work_without_a_mode_acknowledgement", |agent, cwd| async move {
        let id = "unanswered";
        seed(&cwd, id, Some("always-approve")).await;
        load(&agent, &cwd, id, false, true, false).await;
        let (real, rx) = stall_actor(&agent, id, true);
        let mut rx = rx.unwrap();
        tokio::task::spawn_local(async move {
            while let Some(cmd) = rx.recv().await {
                if !matches!(cmd, crate::session::SessionCommand::GetPermissionMode { .. }) {
                    let _ = real.send(cmd);
                }
            }
        });
        assert!(agent.load_session(reconnect(&cwd, id, false, false)).await.is_err());
        assert_eq!(live(&agent, id).await, (false, false));
    });
}

#[test]
#[serial_test::serial]
fn cold_reconnect_does_not_store_a_cli_override() {
    run(
        "cold_reconnect_does_not_store_a_cli_override",
        |agent, cwd| async move {
            let id = "unmarked";
            seed(&cwd, id, None).await;
            agent
                .load_session(reconnect(&cwd, id, false, false))
                .await
                .unwrap();
            assert_eq!(live(&agent, id).await, (false, false));
            assert_eq!(stored(id), None);
        },
    );
}

#[test]
#[serial_test::serial]
fn slow_reconnect_keeps_the_confirmed_mode() {
    run(
        "slow_reconnect_keeps_the_confirmed_mode",
        |agent, cwd| async move {
            let id = "slow";
            seed(&cwd, id, Some("always-approve")).await;
            load(&agent, &cwd, id, false, true, false).await;
            let (real, rx) = stall_actor(&agent, id, true);
            let mut rx = rx.unwrap();
            tokio::task::spawn_local(async move {
                while let Some(cmd) = rx.recv().await {
                    if matches!(
                        cmd,
                        crate::session::SessionCommand::EmitBackgroundTasksSnapshot { .. }
                    ) {
                        tokio::time::pause();
                        tokio::time::sleep(std::time::Duration::from_secs(12)).await;
                        tokio::time::resume();
                    }
                    let _ = real.send(cmd);
                }
            });
            let response = agent
                .load_session(reconnect(&cwd, id, false, true))
                .await
                .unwrap();
            assert!(response.meta.unwrap().get(RESTORE).is_none());
            assert_eq!(live(&agent, id).await, (true, false));
            assert_eq!(stored(id).as_deref(), Some("always-approve"));
        },
    );
}

#[test]
#[serial_test::serial]
fn reconnect_never_raises_a_different_live_mode() {
    run(
        "reconnect_never_raises_a_different_live_mode",
        |agent, cwd| async move {
            let id = "different";
            seed(&cwd, id, Some("auto")).await;
            load(&agent, &cwd, id, false, true, false).await;
            assert_eq!(live(&agent, id).await, (false, true));
            let response = agent
                .load_session(reconnect(&cwd, id, false, true))
                .await
                .unwrap();
            assert_eq!(response.meta.unwrap()[RESTORE], "ask");
            let handle = agent.resident_handle(&acp::SessionId::new(id)).unwrap();
            assert!(
                !handle.yolo_mode
                    && !handle.permission_handle.is_yolo_mode()
                    && !handle.permission_handle.is_auto_mode()
            );
            assert_eq!(stored(id).as_deref(), Some("ask"));
        },
    );
}

#[test]
#[serial_test::serial]
fn reconnect_without_an_actor_snapshot_falls_back_to_ask() {
    run("reconnect_without_an_actor_snapshot_falls_back_to_ask", |agent, cwd| async move {
        let id = "uncertain";
        seed(&cwd, id, Some("always-approve")).await;
        load(&agent, &cwd, id, false, true, false).await;
        let (real, rx) = stall_actor(&agent, id, true);
        let mut rx = rx.unwrap();
        tokio::task::spawn_local(async move {
            while let Some(cmd) = rx.recv().await {
                if !matches!(cmd, crate::session::SessionCommand::EmitBackgroundTasksSnapshot { .. }) {
                    let _ = real.send(cmd);
                }
            }
        });
        let response = agent.load_session(reconnect(&cwd, id, false, true)).await.unwrap();
        assert_eq!(response.meta.unwrap()[RESTORE], "ask");
        assert_eq!(live(&agent, id).await, (false, false));
    });
}

/// A foreign attach applies nothing of its own and is told nothing (so its pager shows no notice). the session
/// it spawned runs the configured default (always-approve here), but a foreign load never writes the marker, so the stored
/// ask survives and the owner's next resume is ask.
#[test]
#[serial_test::serial]
fn foreign_attach_applies_and_reports_nothing() {
    let configure = |cfg: &mut crate::agent::config::Config| cfg.default_yolo_mode = true;
    run_with("foreign_attach_applies_and_reports_nothing", configure, |agent, cwd| async move {
        seed(&cwd, "foreign-ask", Some("ask")).await;
        assert_eq!(load(&agent, &cwd, "foreign-ask", true, true, false).await, None, "a foreign attach gets no mode");
        assert_eq!(live(&agent, "foreign-ask").await, (true, false), "a foreign load runs the configured default");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(stored("foreign-ask").as_deref(), Some("ask"), "a foreign load never writes the marker");
        assert_eq!(
            load(&agent, &cwd, "foreign-ask", false, true, false).await.as_deref(),
            Some("ask"),
            "the owner's next resume (of the actor the foreign load started) is ask"
        );
        assert_eq!(live(&agent, "foreign-ask").await, (false, false));
        assert_eq!(stored("foreign-ask").as_deref(), Some("ask"));
        let mirror = agent.resident_handle(&acp::SessionId::new("foreign-ask")).expect("resident").yolo_mode;
        assert!(!mirror, "a subagent inherits ask, not the foreign default");
    });
}

/// A stored `default` is no override: the user's configured default (Auto here) stands.
#[test]
#[serial_test::serial]
fn stored_default_keeps_the_users_auto_default() {
    run("stored_default_keeps_the_users_auto_default", |agent, cwd| async move {
        seed(&cwd, "stored-default", Some("default")).await;
        assert_eq!(load(&agent, &cwd, "stored-default", false, true, true).await.as_deref(), Some("auto"));
        assert_eq!(live(&agent, "stored-default").await, (false, true), "the user's Auto default stays");
    });
}

/// Trusted path: a command-line flag wins. The pager asks no restore and is told nothing; the load runs the flag, and
///  stores it, since the session now runs in it.
#[test]
#[serial_test::serial]
fn cli_flag_wins_and_is_stored() {
    run("cli_flag_wins_and_is_stored", |agent, cwd| async move {
        seed(&cwd, "cli-flag", Some("always-approve")).await;
        assert_eq!(load(&agent, &cwd, "cli-flag", false, false, true).await, None);
        assert_eq!(live(&agent, "cli-flag").await, (false, true));
        assert_eq!(stored("cli-flag").as_deref(), Some("auto"), "the flag's mode is the session's mode now");
    });
}

/// A TUI resume with `--permission-mode ask` over an unmarked session stores ask, so the owner's next resume
/// with the window in Auto stays ask instead of falling to the looser default.
#[test]
#[serial_test::serial]
fn cli_ask_over_unmarked_session_is_stored() {
    run("cli_ask_over_unmarked_session_is_stored", |agent, cwd| async move {
        seed(&cwd, "cli-ask", None).await;
        assert_eq!(load_with(&agent, &cwd, "cli-ask", false, false, false, true).await, None);
        assert_eq!(live(&agent, "cli-ask").await, (false, false));
        assert_eq!(stored("cli-ask").as_deref(), Some("ask"), "the explicit ask is stored");
        assert_eq!(load(&agent, &cwd, "cli-ask", false, true, true).await.as_deref(), Some("ask"), "the next resume");
    });
}

/// The owner's flagged load of a session that is already running stores the flag's mode.
#[test]
#[serial_test::serial]
fn cli_ask_load_of_running_session_is_stored() {
    run("cli_ask_load_of_running_session_is_stored", |agent, cwd| async move {
        seed(&cwd, "cli-running", None).await;
        assert_eq!(load(&agent, &cwd, "cli-running", false, false, false).await, None);
        assert_eq!(stored("cli-running"), None, "an unflagged load stores nothing");
        assert_eq!(load_with(&agent, &cwd, "cli-running", false, false, false, true).await, None);
        live(&agent, "cli-running").await;
        assert_eq!(stored("cli-running").as_deref(), Some("ask"), "the flagged load stores its ask");
    });
}

/// R-106 (2), headless: `-p --permission-mode default` (ask) over an unmarked session stores ask too.
#[test]
#[serial_test::serial]
fn headless_cli_ask_over_unmarked_session_is_stored() {
    let configure = |cfg: &mut crate::agent::config::Config| {
        cfg.cli_agent_overrides.permission_mode = Some(fuigo_agent::config::PermissionMode::Default);
    };
    run_with("headless_cli_ask_over_unmarked_session_is_stored", configure, |agent, cwd| async move {
        seed(&cwd, "headless-ask", None).await;
        assert_eq!(load(&agent, &cwd, "headless-ask", false, false, false).await, None);
        assert_eq!(stored("headless-ask").as_deref(), Some("ask"), "the explicit ask is stored");
    });
}

/// `agent --permission-mode` carries only the explicit bit (no override), and stores ask like the TUI flag.
#[test]
#[serial_test::serial]
fn agent_flag_explicit_bit_alone_stores_ask() {
    let configure = |cfg: &mut crate::agent::config::Config| {
        cfg.permission_mode_explicit = true;
    };
    run_with("agent_flag_explicit_bit_alone_stores_ask", configure, |agent, cwd| async move {
        seed(&cwd, "agent-flag", None).await;
        assert_eq!(load(&agent, &cwd, "agent-flag", false, false, false).await, None);
        assert_eq!(stored("agent-flag").as_deref(), Some("ask"), "the explicit bit alone stores ask");
    });
}

/// A rejected request is not stored, so it is never restored: Auto asked for with its gate off.
#[test]
#[serial_test::serial]
fn rejected_request_is_not_stored() {
    run("rejected_request_is_not_stored", |agent, cwd| async move {
        seed(&cwd, "rejected", None).await;
        load(&agent, &cwd, "rejected", false, true, false).await;
        crate::util::config::cache_remote_auto_permission_mode_enabled(Some(false));
        notify(&agent, "rejected", json!({ "permission_mode": "auto", "auto_mode": true })).await;
        assert_eq!(live(&agent, "rejected").await, (false, false), "the gate refused Auto");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(stored("rejected"), None, "the refused Auto is not stored");
        crate::util::config::cache_remote_auto_permission_mode_enabled(None);
    });
}

/// A fast always-approve then ask: the writes land in order, and a fork right after copies ask.
#[test]
#[serial_test::serial]
fn fast_always_approve_then_ask_stores_and_forks_ask() {
    run("fast_always_approve_then_ask_stores_and_forks_ask", |agent, cwd| async move {
        seed(&cwd, "fast", None).await;
        load(&agent, &cwd, "fast", false, true, false).await;
        notify(&agent, "fast", json!({ "yolo_mode": true, "permission_mode": "always-approve" })).await;
        notify(&agent, "fast", json!({ "yolo_mode": false, "permission_mode": "ask" })).await;
        let params = json!({ "sourceSessionId": "fast", "sourceCwd": cwd, "newCwd": cwd });
        let raw = serde_json::value::to_raw_value(&params).expect("params");
        let resp = agent
            .ext_method(acp::ExtRequest::new("fuigo/session/fork".to_owned(), Arc::from(raw)))
            .await
            .expect("fork");
        let body: serde_json::Value = serde_json::from_str(resp.0.get()).expect("fork response json");
        let fork_id = body["newSessionId"].as_str().expect("newSessionId").to_owned();
        assert_eq!(stored(&fork_id).as_deref(), Some("ask"), "the fork snapshots the mode at fork time");
        assert_eq!(stored("fast").as_deref(), Some("ask"), "the last change is the one stored");
    });
}

/// `fuigo/session/fork` of `source` (from `source_cwd` into `new_cwd`); returns the child's id.
async fn fork(
    agent: &crate::agent::mvp_agent::MvpAgentHandle,
    source: &str,
    source_cwd: &std::path::Path,
    new_cwd: &std::path::Path,
    new_id: Option<&str>,
) -> String {
    let mut params = json!({ "sourceSessionId": source, "sourceCwd": source_cwd, "newCwd": new_cwd });
    if let Some(id) = new_id {
        params["newSessionId"] = json!(id);
    }
    let raw = serde_json::value::to_raw_value(&params).expect("params");
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        agent.ext_method(acp::ExtRequest::new("fuigo/session/fork".to_owned(), Arc::from(raw))),
    )
    .await
    .expect("fork timed out")
    .expect("fork");
    let body: serde_json::Value = serde_json::from_str(resp.0.get()).expect("fork response json");
    body["newSessionId"].as_str().expect("newSessionId").to_owned()
}

/// Points the resident session's command queue at a channel the test holds: `keep_receiver` true stalls the actor's
/// answers (a barrier times out), false closes them (a barrier fails). The returned sender keeps the real actor alive.
fn stall_actor(
    agent: &crate::agent::mvp_agent::MvpAgentHandle,
    id: &str,
    keep_receiver: bool,
) -> (
    tokio::sync::mpsc::UnboundedSender<crate::session::SessionCommand>,
    Option<tokio::sync::mpsc::UnboundedReceiver<crate::session::SessionCommand>>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let real = agent
        .with_resident_mut(&acp::SessionId::new(id), |h| std::mem::replace(&mut h.cmd_tx, tx))
        .expect("resident");
    (real, keep_receiver.then_some(rx))
}

/// `/always-approve off` (the slash path, outside the queued setters) is stored, so the next resume is ask.
#[test]
#[serial_test::serial]
fn always_approve_off_slash_then_resume_is_ask() {
    run("always_approve_off_slash_then_resume_is_ask", |agent, cwd| async move {
        seed(&cwd, "slash-off", Some("always-approve")).await;
        assert_eq!(load(&agent, &cwd, "slash-off", false, true, false).await.as_deref(), Some("always-approve"));
        let off = acp::PromptRequest::new(
            acp::SessionId::new("slash-off"),
            vec![acp::ContentBlock::Text(acp::TextContent::new("/always-approve off".to_owned()))],
        );
        tokio::time::timeout(std::time::Duration::from_secs(60), agent.prompt(off))
            .await
            .expect("slash turn timed out")
            .expect("slash turn");
        assert_eq!(live(&agent, "slash-off").await, (false, false), "the slash turned always-approve off");
        assert_eq!(stored("slash-off").as_deref(), Some("ask"), "the slash's change is stored, so a resume is ask");
    });
}

/// R-99 (2), (3): resume with `--permission-mode ask` over a stored always-approve, then fork: the child is ask.
#[test]
#[serial_test::serial]
fn cli_ask_resume_then_fork_is_ask() {
    run("cli_ask_resume_then_fork_is_ask", |agent, cwd| async move {
        seed(&cwd, "flag-fork", Some("always-approve")).await;
        assert_eq!(load(&agent, &cwd, "flag-fork", false, false, false).await, None);
        assert_eq!(live(&agent, "flag-fork").await, (false, false));
        let child = fork(&agent, "flag-fork", &cwd, &cwd, None).await;
        assert_eq!(stored(&child).as_deref(), Some("ask"), "the fork takes the mode the source runs in");
        assert_eq!(stored("flag-fork").as_deref(), Some("ask"), "the resume stored the mode it runs in");
    });
}

/// A worktree fork named by a remote parent copies its restored local child, and takes that child's live mode.
#[test]
#[serial_test::serial]
fn restored_child_remap_worktree_fork_takes_the_child_mode() {
    run("restored_child_remap_worktree_fork_takes_the_child_mode", |agent, cwd| async move {
        remap_worktree_fork_is_ask(&agent, &cwd, false).await;
    });
}

/// With persist-on-start off (the restored child is loaded by a foreign connection, so its copied
/// always-approve marker stays), only a barrier on the remapped id gives the child's live ask.
#[test]
#[serial_test::serial]
fn remap_barrier_queries_the_restored_child_without_persist_on_start() {
    run("remap_barrier_queries_the_restored_child_without_persist_on_start", |agent, cwd| async move {
        remap_worktree_fork_is_ask(&agent, &cwd, true).await;
    });
}

/// A remote parent's restored child (loaded by a `foreign` connection or the owner, running ask) is worktree-forked by
/// the parent's id; the fork's child must be stored ask.
#[allow(clippy::disallowed_methods, reason = "test code: a git fixture in a test-owned temp dir")]
async fn remap_worktree_fork_is_ask(
    agent: &crate::agent::mvp_agent::MvpAgentHandle,
    cwd: &std::path::Path,
    foreign: bool,
) -> String {
    let repo = cwd.join("repo");
    let elsewhere = cwd.join("elsewhere");
    std::fs::create_dir_all(&repo).expect("repo dir");
    std::fs::create_dir_all(&elsewhere).expect("elsewhere dir");
    crate::test_support::ensure_hermetic_git_on_path();
    for args in [
        &["init"][..],
        &["config", "user.email", "test@test.com"],
        &["config", "user.name", "Test"],
        &["commit", "--allow-empty", "-m", "initial"],
    ] {
        let out = std::process::Command::new("git").current_dir(&repo).args(args).output().expect("git");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    // The remote parent's only local copy is its restored child in the repo (the parent itself is elsewhere).
    seed(&elsewhere, "remote-parent", Some("always-approve")).await;
    fork(agent, "remote-parent", &elsewhere, &repo, Some("restored-child")).await;
    assert_eq!(load(agent, &repo, "restored-child", foreign, false, false).await, None);
    assert_eq!(live(agent, "restored-child").await, (false, false), "the restored child runs ask");
    if foreign {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(stored("restored-child").as_deref(), Some("always-approve"), "persist-on-start is off");
    }
    let params = json!({
        "sessionId": "remote-parent", "sourceCwd": repo, "copyMode": "clean", "restoreCode": false,
    });
    let raw = serde_json::value::to_raw_value(&params).expect("params");
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        agent.ext_method(acp::ExtRequest::new("fuigo/git/worktree/resume_session".to_owned(), Arc::from(raw))),
    )
    .await
    .expect("worktree fork timed out")
    .expect("worktree fork");
    let body: serde_json::Value = serde_json::from_str(resp.0.get()).expect("worktree response json");
    let body = &body["result"];
    assert_eq!(body["parentSessionId"].as_str(), Some("restored-child"), "{body}");
    let child = body["sessionId"].as_str().expect("sessionId");
    assert_eq!(stored(child).as_deref(), Some("ask"), "the worktree fork takes the restored child's live mode");
    child.to_owned()
}

/// A resident source whose actor does not answer forks as ask, never its marker (`keep_receiver`: see
/// [`stall_actor`]).
async fn barrier_fork_gives_ask(agent: &crate::agent::mvp_agent::MvpAgentHandle, cwd: &std::path::Path, id: &str, keep_receiver: bool) {
    seed(cwd, id, Some("always-approve")).await;
    assert_eq!(load(agent, cwd, id, false, true, false).await.as_deref(), Some("always-approve"), "{id}");
    let _held = stall_actor(agent, id, keep_receiver);
    let child = fork(agent, id, cwd, cwd, None).await;
    assert_eq!(stored(&child).as_deref(), Some("ask"), "{id}: the child gets ask, never the disk marker");
}

/// A stalled queue (the barrier times out).
#[test]
#[serial_test::serial]
fn fork_barrier_timeout_gives_ask() {
    run("fork_barrier_timeout_gives_ask", |agent, cwd| async move {
        barrier_fork_gives_ask(&agent, &cwd, "barrier-stalled", true).await;
    });
}

/// A closed queue (the barrier fails), on its own.
#[test]
#[serial_test::serial]
fn fork_barrier_closed_queue_gives_ask() {
    run("fork_barrier_closed_queue_gives_ask", |agent, cwd| async move {
        barrier_fork_gives_ask(&agent, &cwd, "barrier-closed", false).await;
    });
}

/// An actor slower than the barrier still gets its mode reported (shown late, never hidden).
#[test]
#[serial_test::serial]
fn slow_report_still_names_the_mode() {
    run("slow_report_still_names_the_mode", |agent, cwd| async move {
        seed(&cwd, "slow-report", Some("always-approve")).await;
        assert_eq!(load(&agent, &cwd, "slow-report", false, true, false).await.as_deref(), Some("always-approve"));
        // Every command reaches the actor except the mode report, which is held unanswered (slower than the barrier).
        let (real, rx) = stall_actor(&agent, "slow-report", true);
        let mut rx = rx.expect("receiver");
        let held = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        tokio::task::spawn_local({
            let held = held.clone();
            async move {
                while let Some(cmd) = rx.recv().await {
                    match cmd {
                        crate::session::SessionCommand::GetPermissionMode { respond_to } => {
                            held.borrow_mut().push(respond_to);
                        }
                        other => {
                            let _ = real.send(other);
                        }
                    }
                }
            }
        });
        assert_eq!(
            load(&agent, &cwd, "slow-report", false, true, false).await.as_deref(),
            Some("always-approve"),
            "a late report still names the mode"
        );
    });
}

/// An owner's load of a resident session with no stored mode takes the window's mode, as a cold load.
#[test]
#[serial_test::serial]
fn resident_owner_load_without_stored_mode_takes_window_default() {
    run("resident_owner_load_without_stored_mode_takes_window_default", |agent, cwd| async move {
        seed(&cwd, "resident-raise", None).await;
        assert_eq!(load(&agent, &cwd, "resident-raise", false, true, false).await.as_deref(), Some("ask"));
        assert_eq!(
            load(&agent, &cwd, "resident-raise", false, true, true).await.as_deref(),
            Some("auto"),
            "the window's Auto raises a session with no stored mode, as a cold load would"
        );
        assert_eq!(live(&agent, "resident-raise").await, (false, true));
    });
}

/// Trusted path: a default resume (nothing stored, the window in ask) applies nothing new and stores nothing.
#[test]
#[serial_test::serial]
fn default_resume_changes_and_stores_nothing() {
    run("default_resume_changes_and_stores_nothing", |agent, cwd| async move {
        seed(&cwd, "default-resume", None).await;
        assert_eq!(load(&agent, &cwd, "default-resume", false, true, false).await.as_deref(), Some("ask"));
        assert_eq!(live(&agent, "default-resume").await, (false, false));
        assert_eq!(stored("default-resume"), None, "a default resume writes no marker");
    });
}

/// An owner load of an actor a foreign load started (running its ask default over a stored always-approve)
/// whose actor answers slower than the barrier: the queued apply will run the stored mode, so the report names it (and
/// the pager shows the notice), not the live ask the apply has not replaced yet.
#[test]
#[serial_test::serial]
fn barrier_timeout_reports_the_stored_mode_the_queued_apply_runs() {
    run("barrier_timeout_reports_the_stored_mode_the_queued_apply_runs", |agent, cwd| async move {
        seed(&cwd, "timeout-stored", Some("always-approve")).await;
        assert_eq!(load(&agent, &cwd, "timeout-stored", true, true, false).await, None);
        assert_eq!(live(&agent, "timeout-stored").await, (false, false), "the foreign load runs the ask default");
        // Every command reaches the actor except the stored-mode apply and the mode report, which are held.
        let (real, rx) = stall_actor(&agent, "timeout-stored", true);
        let mut rx = rx.expect("receiver");
        let held = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        tokio::task::spawn_local({
            let held = held.clone();
            async move {
                while let Some(cmd) = rx.recv().await {
                    match cmd {
                        crate::session::SessionCommand::GetPermissionMode { respond_to } => {
                            held.borrow_mut().push(respond_to);
                        }
                        crate::session::SessionCommand::ApplyStoredPermissionMode => {}
                        other => {
                            let _ = real.send(other);
                        }
                    }
                }
            }
        });
        assert_eq!(
            load(&agent, &cwd, "timeout-stored", false, true, false).await.as_deref(),
            Some("always-approve"),
            "a timed-out report names the stored mode the queued apply runs"
        );
    });
}

/// A fork whose child's mode cannot be stored fails, and the child is removed: it is never left behind with
/// the marker it copied from the source.
#[test]
#[serial_test::serial]
fn fork_child_whose_mode_write_fails_is_removed() {
    run("fork_child_whose_mode_write_fails_is_removed", |agent, cwd| async move {
        seed(&cwd, "fork-src", Some("always-approve")).await;
        assert_eq!(load(&agent, &cwd, "fork-src", false, true, false).await.as_deref(), Some("always-approve"));
        crate::session::persistence::FAIL_PERMISSION_MODE_MARKER_WRITES.with(|f| f.set(true));
        let params = json!({
            "sourceSessionId": "fork-src", "sourceCwd": cwd, "newCwd": cwd, "newSessionId": "fork-child",
        });
        let raw = serde_json::value::to_raw_value(&params).expect("params");
        let resp = agent.ext_method(acp::ExtRequest::new("fuigo/session/fork".to_owned(), Arc::from(raw))).await;
        crate::session::persistence::FAIL_PERMISSION_MODE_MARKER_WRITES.with(|f| f.set(false));
        assert!(resp.is_err(), "the fork reports the failed write");
        assert!(
            crate::session::persistence::find_summary_by_session_id("fork-child").is_none(),
            "the child is removed, not left with the source's always-approve marker"
        );
    });
}

/// A new session's first stored mode is the one it starts in: always-approve from the window, and
/// an explicit command-line ask over the user's default.
#[test]
#[serial_test::serial]
fn new_session_stores_its_first_mode() {
    run("new_session_stores_its_first_mode", |agent, cwd| async move {
        for (yolo, from_cli, expected) in [(true, false, "always-approve"), (false, true, "ask")] {
            let mut meta = json!({
                LEADER_CONNECTION_ID_KEY: 7, LEADER_FOREIGN_DRIVER_KEY: false, "yoloMode": yolo, "autoMode": false,
            });
            if from_cli {
                meta["fuigo/permissionModeFromCli"] = json!(true);
            }
            let req = acp::NewSessionRequest::new(cwd.clone()).meta(meta.as_object().cloned());
            let resp = tokio::time::timeout(std::time::Duration::from_secs(120), agent.new_session(req))
                .await
                .expect("new session timed out")
                .expect("new session");
            let id = resp.session_id.0.to_string();
            assert_eq!(live(&agent, &id).await, (yolo, false), "{expected}");
            assert_eq!(stored(&id).as_deref(), Some(expected), "a new session stores the mode it starts in");
        }
    });
}

/// The owner's `--permission-mode ask` load of a session running always-approve applies the flag
/// the live mode and the stored mode both say ask, as the flagged window's tab does.
#[test]
#[serial_test::serial]
fn cli_ask_load_of_running_always_approve_session_lowers_it() {
    run("cli_ask_load_of_running_always_approve_session_lowers_it", |agent, cwd| async move {
        seed(&cwd, "cli-lower", Some("always-approve")).await;
        assert_eq!(load(&agent, &cwd, "cli-lower", false, true, false).await.as_deref(), Some("always-approve"));
        assert_eq!(live(&agent, "cli-lower").await, (true, false), "running always-approve");
        assert_eq!(load_with(&agent, &cwd, "cli-lower", false, false, false, true).await, None);
        assert_eq!(live(&agent, "cli-lower").await, (false, false), "the flag's ask runs");
        assert_eq!(stored("cli-lower").as_deref(), Some("ask"), "the flag's ask is stored");
    });
}

/// A fork whose child's mode cannot be stored, and whose child then cannot be removed, tells the client both,
/// not only the log.
#[test]
#[serial_test::serial]
fn fork_whose_unstamped_child_cannot_be_removed_says_so() {
    run("fork_whose_unstamped_child_cannot_be_removed_says_so", |agent, cwd| async move {
        seed(&cwd, "fork-src-2", Some("always-approve")).await;
        assert_eq!(load(&agent, &cwd, "fork-src-2", false, true, false).await.as_deref(), Some("always-approve"));
        crate::session::persistence::FAIL_PERMISSION_MODE_MARKER_WRITES.with(|f| f.set(true));
        crate::session::persistence::FAIL_SESSION_HISTORY_DELETES.with(|f| f.set(true));
        let params = json!({
            "sourceSessionId": "fork-src-2", "sourceCwd": cwd, "newCwd": cwd, "newSessionId": "fork-child-2",
        });
        let raw = serde_json::value::to_raw_value(&params).expect("params");
        let resp = agent.ext_method(acp::ExtRequest::new("fuigo/session/fork".to_owned(), Arc::from(raw))).await;
        crate::session::persistence::FAIL_PERMISSION_MODE_MARKER_WRITES.with(|f| f.set(false));
        crate::session::persistence::FAIL_SESSION_HISTORY_DELETES.with(|f| f.set(false));
        let Err(error) = resp else { panic!("the fork reports the failed write") };
        let told = format!("{error:?}");
        assert!(
            told.contains("could not be removed") && told.contains("fork-child-2"),
            "the client is told the copy is still there: {told}"
        );
    });
}

/// The worktree fork stores its child's mode under its own claim on the child, as the session fork does.
#[test]
#[serial_test::serial]
fn worktree_fork_stamps_its_child_under_its_claim() {
    run("worktree_fork_stamps_its_child_under_its_claim", |agent, cwd| async move {
        crate::session::persistence::MARKER_WRITES_CLAIMED.with(|w| w.borrow_mut().clear());
        let child = remap_worktree_fork_is_ask(&agent, &cwd, false).await;
        let writes = crate::session::persistence::MARKER_WRITES_CLAIMED.with(|w| w.borrow().clone());
        let stamps: Vec<_> = writes.iter().filter(|(id, _)| *id == child).collect();
        assert!(
            !stamps.is_empty() && stamps.iter().all(|(_, claimed)| *claimed),
            "the child's mode is written while this request holds it: {writes:?}"
        );
    });
}

/// Two sessions of one window (both owned by the sender); a mode change naming session A changes
/// A only, and session B keeps its mode, for Always-Approve and for Auto.
#[test]
#[serial_test::serial]
fn a_notice_naming_one_session_leaves_its_sibling_unchanged() {
    run("a_notice_naming_one_session_leaves_its_sibling_unchanged", |agent, cwd| async move {
        for id in ["tab-a", "tab-b"] {
            seed(&cwd, id, None).await;
            load(&agent, &cwd, id, false, true, false).await;
        }
        async fn send_to_a(agent: &crate::agent::mvp_agent::MvpAgentHandle, mut params: serde_json::Value) {
            params[LEADER_OWNED_SESSIONS_KEY] = json!(["tab-a", "tab-b"]);
            params["sessionId"] = json!("tab-a");
            let raw = serde_json::value::to_raw_value(&params).expect("params");
            agent
                .ext_notification(acp::ExtNotification::new("fuigo/yolo_mode_changed".to_owned(), Arc::from(raw)))
                .await
                .expect("ext_notification");
        }
        send_to_a(&agent, json!({ "yolo_mode": true, "auto_mode": false, "permission_mode": "always-approve" })).await;
        assert_eq!(live(&agent, "tab-a").await, (true, false), "A takes Always-Approve");
        assert_eq!(live(&agent, "tab-b").await, (false, false), "B is not changed by A's notice");
        crate::util::config::cache_remote_auto_permission_mode_enabled(Some(true));
        send_to_a(&agent, json!({ "yolo_mode": false, "auto_mode": true, "permission_mode": "auto" })).await;
        assert_eq!(live(&agent, "tab-a").await, (false, true), "A takes Auto");
        assert_eq!(live(&agent, "tab-b").await, (false, false), "B is not changed by A's notice");
        crate::util::config::cache_remote_auto_permission_mode_enabled(None);
    });
}

#[test]
#[serial_test::serial]
#[allow(clippy::disallowed_methods, reason = "test-owned writer lock fixture")]
fn r333_unstamped_fork_is_removed_on_an_unlockable_home() {
    run("r333_unstamped_fork_is_removed_on_an_unlockable_home", |agent, cwd| async move {
        let id = "unstamped-child";
        seed(&cwd, id, Some("always-approve")).await;
        let child = Info { id: acp::SessionId::new(id), cwd: cwd.to_string_lossy().into_owned() };
        let dir = crate::session::persistence::session_dir(&child);
        let lock = dir.join(fuigo_session_writer::lock::SESSION_WRITER_LOCK_FILE);
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(lock).unwrap();
        agent.remove_unstamped_fork(&child, &std::io::Error::other("stamp failed")).await;
        assert!(!dir.exists(), "left the child with its copied approval mode");
    });
}

#[cfg(unix)]
#[allow(clippy::disallowed_methods, reason = "test-owned lock and tombstone fixtures")]
async fn blocked_fork_cleanup(agent: &crate::agent::mvp_agent::MvpAgentHandle, cwd: &std::path::Path, link: bool) {
    let id = "blocked-child";
    seed(cwd, id, Some("always-approve")).await;
    let child = Info { id: acp::SessionId::new(id), cwd: cwd.to_string_lossy().into_owned() };
    let dir = crate::session::persistence::session_dir(&child);
    let lock = dir.join(fuigo_session_writer::lock::SESSION_WRITER_LOCK_FILE);
    std::fs::remove_file(&lock).unwrap();
    let outside = tempfile::tempdir().unwrap();
    let sentinel = outside.path().join("keep");
    std::fs::write(&sentinel, b"outside").unwrap();
    if link {
        std::os::unix::fs::symlink(outside.path(), &lock).unwrap();
    } else {
        std::fs::create_dir(lock).unwrap();
    }
    let tombstone = dir.with_file_name(format!(".fuigo-deleting-{id}-{}", std::process::id()));
    std::fs::write(&tombstone, b"block rename").unwrap();
    agent.remove_unstamped_fork(&child, &std::io::Error::other("stamp failed")).await;
    assert_eq!(std::fs::read(sentinel).unwrap(), b"outside");
    assert_eq!(std::fs::read(tombstone).unwrap(), b"block rename");
    assert!(!dir.exists(), "left the child with its copied approval mode");
}

#[cfg(unix)]
#[test]
#[serial_test::serial]
fn r333_blocked_fork_wipes_without_locks() {
    run("r333_blocked_fork_wipes_without_locks", |agent, cwd| async move {
        blocked_fork_cleanup(&agent, &cwd, false).await;
    });
}

#[cfg(unix)]
#[test]
#[serial_test::serial]
fn r333_blocked_fork_unlinks_directory_symlink_without_following_it() {
    run("r333_blocked_fork_unlinks_directory_symlink_without_following_it", |agent, cwd| async move {
        blocked_fork_cleanup(&agent, &cwd, true).await;
    });
}

#[cfg(unix)]
#[test]
#[serial_test::serial]
fn r365_hook_checkout_survives_worktree_stamp_failure() {
    run(
        "r365_hook_checkout_survives_worktree_stamp_failure",
        |agent, cwd| async move {
            let repo = cwd.join("repo");
            std::fs::create_dir(&repo).unwrap();
            fuigo_test_utils::git::init_git_repo(&repo);
            std::fs::write(repo.join("sentinel"), "keep").unwrap();
            fuigo_test_utils::git::run_git(&repo, &["add", "sentinel"]);
            fuigo_test_utils::git::run_git(&repo, &["commit", "-m", "seed"]);
            let tree = cwd.join("checkout");
            fuigo_test_utils::git::run_git(
                &repo,
                &["worktree", "add", "--detach", tree.to_str().unwrap()],
            );
            let hooks = repo.join(".fuigo/hooks");
            std::fs::create_dir_all(&hooks).unwrap();
            std::fs::write(
                hooks.join("worktree.json"),
                json!({"hooks":{"WorktreeCreate":[{"hooks":[
                    {"type":"command","command":"echo ../checkout"}
                ]}]}})
                .to_string(),
            )
            .unwrap();
            seed(&repo, "stamp-parent", None).await;
            load(&agent, &repo, "stamp-parent", false, false, false).await;
            let raw = serde_json::value::to_raw_value(&json!({
                "sessionId":"stamp-parent", "sourceCwd":repo, "copyMode":"clean", "restoreCode":false
            })).unwrap();
            let req = acp::ExtRequest::new("fuigo/git/worktree/resume_session", Arc::from(raw));
            crate::session::persistence::FAIL_PERMISSION_MODE_MARKER_WRITES.with(|f| f.set(true));
            let response = agent.ext_method(req).await;
            crate::session::persistence::FAIL_PERMISSION_MODE_MARKER_WRITES.with(|f| f.set(false));
            let error = response.expect_err("the stamp failure must be returned");
            assert!(
                format!("{error:?}").contains("could not store the fork's approval mode"),
                "{error:?}"
            );
            assert!(tree.join("sentinel").is_file());
            assert!(
                crate::session::worktree::open_db()
                    .unwrap()
                    .hook_path(&tree)
                    .unwrap()
                    .is_some()
            );
        },
    );
}
