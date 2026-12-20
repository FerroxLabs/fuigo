//! 1.0.36 item a: the session side of the launch permission policy, through the real `session/new`, `session/load` and
//! `session/close` of an agent (`_meta` key + hash, the ack, the in-process binding and the stored marker).

use std::sync::Arc;
use std::time::Duration;

use acp::Agent as _;
use agent_client_protocol as acp;
use fuigo_test_support::EnvGuard;
use fuigo_workspace::permission::launch_policy::{self, META_ACK, META_PATH, META_SHA256};
use serde_json::json;

fn policy_code(e: &acp::Error) -> String {
    e.data
        .as_ref()
        .and_then(|d| d.get("policy_error"))
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_owned()
}

fn meta(value: serde_json::Value) -> Option<acp::Meta> {
    value.as_object().cloned()
}

/// No process policy: `fuigo/capabilities` has no `permissionPolicy` entry, and its keys are exactly the known ones.
#[test]
fn u36_capability_absent_without_a_process_policy() {
    assert!(launch_policy::process().is_none());
    let caps = super::super::acp_agent::fuigo_capabilities();
    let obj = caps.as_object().expect("object");
    assert!(!obj.contains_key("permissionPolicy"), "{caps}");
    let mut known: Vec<String> = ["toolOverrides", "authenticateApiKey", "sessionPark", "retryDiscard", "peerMessaging"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    known.extend(crate::agent::init_flags::capability_entries().keys().cloned());
    for key in obj.keys() {
        assert!(known.contains(key), "unexpected capability key {key}");
    }
}

/// What each flow test gets: a fresh agent (initialized), a workdir and a verified policy file.
pub(super) struct Fixture {
    pub(super) cwd: std::path::PathBuf,
    policy_path: String,
    policy_sha: String,
}

/// Run `body` in its own process with a mock inference server, a fresh home and an initialized agent.
#[allow(clippy::disallowed_methods, reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there")]
pub(super) fn run_with_agent<F, Fut>(test_name: &str, body: F)
where
    F: FnOnce(super::MvpAgentHandle, Fixture) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let Some(_home) = fuigo_test_support::env::fresh_process_home(test_name) else {
        return;
    };
    fuigo_extra_ca::ensure_default_crypto_provider();
    let mock_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("mock runtime");
    let server = mock_rt
        .block_on(fuigo_test_support::MockInferenceServer::start())
        .expect("mock server");
    let home = tempfile::tempdir().expect("home");
    let workdir = tempfile::tempdir().expect("workdir");
    let policy_dir = tempfile::tempdir().expect("policy dir");
    let policy_path = policy_dir.path().join("policy.toml");
    let policy_bytes = b"[permission]\nask = [\"Bash\"]\n";
    std::fs::write(&policy_path, policy_bytes).expect("write policy");
    let fixture = Fixture {
        cwd: workdir.path().to_path_buf(),
        policy_path: policy_path.to_string_lossy().into_owned(),
        policy_sha: launch_policy::sha256_hex(policy_bytes),
    };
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
        EnvGuard::unset(launch_policy::ENV_PATH),
        EnvGuard::unset(launch_policy::ENV_SHA256),
    ];
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("agent runtime");
    tokio::task::LocalSet::new().block_on(&rt, async {
        let agent = initialized_agent().await;
        body(agent, fixture).await;
    });
}

/// An agent with a gateway that acks every notification, initialized; must run inside a `LocalSet`.
async fn initialized_agent() -> super::MvpAgentHandle {
    initialized_agent_with_leader(false).await
}

pub(crate) async fn initialized_agent_with_leader(leader: bool) -> super::MvpAgentHandle {
    let agent_config = crate::agent::config::Config::default();
    let (tx, mut gw_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut agent = super::MvpAgent::new(
        super::GatewaySender::new(tx),
        &agent_config,
        Arc::new(agent_config.create_auth_manager()),
        None,
    )
    .expect("agent");
    if leader {
        agent.set_leader_mode();
    }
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
    agent
        .initialize(
            acp::InitializeRequest::new(acp::ProtocolVersion::V1)
                .client_capabilities(
                    acp::ClientCapabilities::new()
                        .fs(acp::FileSystemCapabilities::new())
                        .terminal(false),
                )
                .meta(meta(json!({
                    "startupHints": {"nonInteractive": true, "skipGitStatus": true, "skipProjectLayout": true},
                    "clientType": "u36-policy",
                    "clientVersion": "0.0-test",
                }))),
        )
        .await
        .expect("initialize");
    agent
}

/// A governed `session/new` (key + hash), returning its id.
async fn new_governed(agent: &super::MvpAgentHandle, fx: &Fixture) -> acp::SessionId {
    let governed_meta = json!({ META_PATH: fx.policy_path, META_SHA256: fx.policy_sha });
    tokio::time::timeout(
        WAIT,
        agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone()).meta(meta(governed_meta))),
    )
    .await
    .expect("governed new timed out")
    .expect("governed new")
    .session_id
}

const WAIT: Duration = Duration::from_secs(120);
const FLOW_TEST: &str = "agent::mvp_agent::tests::u36_launch_policy_tests::u36_session_policy_new_load_flow";

/// One agent, end to end: ungoverned `session/new` (no ack); a path without a hash (`hash_missing`); a verified policy
/// (ack carries the sha256, marker stored); a resident load without the key (`session_policy_conflict`); after close, a
/// cold load without the key (`session_policy_missing`); a cold load with the key (ack again).
#[test]
#[serial_test::serial]
fn u36_session_policy_new_load_flow() {
    run_with_agent(FLOW_TEST, |agent, fx| async move {
        let cwd = fx.cwd.clone();
        let policy_sha = fx.policy_sha.clone();

        // (e) Ungoverned: no ack key.
        let plain = tokio::time::timeout(WAIT, agent.new_session(acp::NewSessionRequest::new(cwd.clone())))
            .await
            .expect("new timed out")
            .expect("ungoverned new");
        assert!(
            plain.meta.as_ref().is_some_and(|m| !m.contains_key(META_ACK)),
            "ungoverned response has no ack: {:?}",
            plain.meta
        );

        // (b) A path without its hash.
        let err = agent
            .new_session(acp::NewSessionRequest::new(cwd.clone()).meta(meta(json!({ META_PATH: fx.policy_path }))))
            .await
            .expect_err("path without hash is refused");
        assert_eq!(policy_code(&err), "hash_missing", "{err:?}");

        // (c) A verified policy: the ack carries its sha256, the id is bound and the marker is stored.
        let governed_meta = json!({ META_PATH: fx.policy_path, META_SHA256: policy_sha });
        let governed = tokio::time::timeout(
            WAIT,
            agent.new_session(acp::NewSessionRequest::new(cwd.clone()).meta(meta(governed_meta.clone()))),
        )
        .await
        .expect("governed new timed out")
        .expect("governed new");
        let ack = governed.meta.as_ref().and_then(|m| m.get(META_ACK)).cloned();
        assert_eq!(ack, Some(json!({ "sha256": policy_sha })));
        let sid = governed.session_id.clone();
        assert_eq!(
            launch_policy::session_binding(sid.0.as_ref()).map(|b| b.sha256),
            Some(policy_sha.clone()),
            "the governed id is bound in this process"
        );
        let dir = crate::session::persistence::find_persisted_session_dir(sid.0.as_ref()).expect("session dir");
        let summary: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("summary.json")).expect("summary")).expect("summary json");
        assert_eq!(summary["permission_policy"]["sha256"], json!(policy_sha), "marker stored");

        // (d) Resident load without the key: the installed policy differs from the request's (none).
        let err = agent
            .load_session(acp::LoadSessionRequest::new(sid.clone(), cwd.clone()))
            .await
            .expect_err("resident load without the key");
        assert_eq!(policy_code(&err), "session_policy_conflict", "{err:?}");

        // (d) After close, a cold load without the key of the bound id.
        agent
            .close_session(acp::CloseSessionRequest::new(sid.clone()))
            .await
            .expect("close");
        let err = agent
            .load_session(acp::LoadSessionRequest::new(sid.clone(), cwd.clone()))
            .await
            .expect_err("cold load without the key");
        assert_eq!(policy_code(&err), "session_policy_missing", "{err:?}");

        // A cold load with the key reattaches under the same policy, acked.
        let loaded = tokio::time::timeout(
            WAIT,
            agent.load_session(acp::LoadSessionRequest::new(sid.clone(), cwd.clone()).meta(meta(governed_meta))),
        )
        .await
        .expect("governed load timed out")
        .expect("governed load");
        assert_eq!(loaded.meta.as_ref().and_then(|m| m.get(META_ACK)).cloned(), Some(json!({ "sha256": policy_sha })));
    });
}

const FORK_TEST: &str = "agent::mvp_agent::tests::u36_launch_policy_tests::u36_fork_of_governed_session_needs_the_key";

/// `fuigo/session/fork` of a governed source: without the key → `session_policy_missing`; with key + hash → the response
/// carries the ack and the new id is bound to the same policy.
#[test]
#[serial_test::serial]
fn u36_fork_of_governed_session_needs_the_key() {
    run_with_agent(FORK_TEST, |agent, fx| async move {
        let source = new_governed(&agent, &fx).await;
        let cwd = fx.cwd.to_string_lossy().into_owned();
        let fork = |params: serde_json::Value| {
            let raw = serde_json::value::to_raw_value(&params).expect("params");
            agent.ext_method(acp::ExtRequest::new("fuigo/session/fork".to_owned(), Arc::from(raw)))
        };
        let base = json!({ "sourceSessionId": source.0.as_ref(), "sourceCwd": cwd, "newCwd": cwd });

        let err = fork(base.clone()).await.expect_err("fork without the key");
        assert_eq!(policy_code(&err), "session_policy_missing", "{err:?}");

        let mut with_key = base;
        with_key["_meta"] = json!({ META_PATH: fx.policy_path, META_SHA256: fx.policy_sha });
        let resp = fork(with_key).await.expect("fork with the key");
        let body: serde_json::Value = serde_json::from_str(resp.0.get()).expect("fork response json");
        assert_eq!(body["_meta"][META_ACK], json!({ "sha256": fx.policy_sha }), "{body}");
        let new_id = body["newSessionId"].as_str().expect("newSessionId");
        assert_eq!(
            launch_policy::session_binding(new_id).map(|b| b.sha256),
            Some(fx.policy_sha.clone()),
            "the fork's id is bound to the same policy"
        );
    });
}

const RACE_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::u36_overlapping_new_sessions_cannot_replace_a_governed_actor";

/// A client-chosen `_meta.sessionId` must be a UUID.
const RACE_SEQ: &str = "01936f00-0000-7000-8000-000000000361";

/// What the id's resident actor runs under, if one is resident.
struct Resident {
    installed: Option<launch_policy::PolicyBinding>,
}

/// The resident actor (if any) and its launch policy binding (`None`: ungoverned), next to the id's binding in this
/// process.
fn installed_vs_bound(agent: &super::MvpAgentHandle, sid: &acp::SessionId) -> (Option<Resident>, Option<launch_policy::PolicyBinding>) {
    let resident = agent.resident_handle(sid).map(|handle| Resident {
        installed: handle.permission_handle.launch_policy().map(|policy| policy.binding()),
    });
    (resident, launch_policy::session_binding(sid.0.as_ref()))
}

/// Astra r1 #1: an ungoverned (or differently governed) `session/new` naming the same `_meta.sessionId` as a governed one
/// can never leave an actor resident whose policy differs from the id's binding, whether it runs after the governed one
/// or overlaps it.
#[test]
#[serial_test::serial]
fn u36_overlapping_new_sessions_cannot_replace_a_governed_actor() {
    run_with_agent(RACE_TEST, |agent, fx| async move {
        let cwd = fx.cwd.clone();
        let governed_meta = |sid: &str| json!({ "sessionId": sid, META_PATH: fx.policy_path, META_SHA256: fx.policy_sha });
        // Sequential: the governed session is resident; an ungoverned new for its id is refused and changes nothing.
        let sid = acp::SessionId::new(RACE_SEQ);
        tokio::time::timeout(
            WAIT,
            agent.new_session(acp::NewSessionRequest::new(cwd.clone()).meta(meta(governed_meta(RACE_SEQ)))),
        )
        .await
        .expect("governed new timed out")
        .expect("governed new");
        let err = agent
            .new_session(acp::NewSessionRequest::new(cwd.clone()).meta(meta(json!({ "sessionId": RACE_SEQ }))))
            .await
            .expect_err("an ungoverned new for a governed id");
        assert!(matches!(policy_code(&err).as_str(), "session_policy_missing" | ""), "{err:?}");
        let (resident, bound) = installed_vs_bound(&agent, &sid);
        assert_eq!(resident.expect("the governed actor stays resident").installed, bound);
        assert!(bound.is_some());

        // Overlapping: both requests in flight at once, in both orders. Whatever each returns, the resident actor runs
        // under exactly the id's binding.
        for (round, governed_first) in [(0, true), (1, false)] {
            let id = format!("01936f00-0000-7000-8000-00000000036{}", round + 2);
            let sid = acp::SessionId::new(id.as_str());
            let governed = agent.new_session(acp::NewSessionRequest::new(cwd.clone()).meta(meta(governed_meta(&id))));
            let plain = agent.new_session(acp::NewSessionRequest::new(cwd.clone()).meta(meta(json!({ "sessionId": id }))));
            let (governed, plain) = if governed_first {
                tokio::time::timeout(WAIT, async { tokio::join!(governed, plain) }).await.expect("race timed out")
            } else {
                let (plain, governed) =
                    tokio::time::timeout(WAIT, async { tokio::join!(plain, governed) }).await.expect("race timed out");
                (governed, plain)
            };
            if let Err(err) = &plain {
                assert!(matches!(policy_code(err).as_str(), "session_policy_missing" | ""), "round {round}: {err:?}");
            }
            let (resident, bound) = installed_vs_bound(&agent, &sid);
            if governed.is_ok() {
                assert!(bound.is_some(), "round {round}: the governed request bound the id");
            }
            if let Some(resident) = resident {
                assert_eq!(resident.installed, bound, "round {round}: resident actor vs the id's binding");
            }
        }
    });
}

const WORKTREE_FORK_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::u36_worktree_fork_of_governed_session_passes_the_claim";

/// Every stored session (its `summary.json`) under the fuigo home.
fn stored_sessions() -> usize {
    fn walk(dir: &std::path::Path) -> usize {
        let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
        entries
            .flatten()
            .map(|e| {
                let path = e.path();
                if path.is_dir() {
                    walk(&path)
                } else {
                    usize::from(path.file_name().is_some_and(|n| n == "summary.json"))
                }
            })
            .sum()
    }
    walk(&crate::util::fuigo_home::fuigo_home())
}

/// `fuigo/git/worktree/resume_session` of a governed source passes the request's `_meta` claim to the fork: without it
/// the fork is refused (`session_policy_missing`) and no session copy is left; with key + hash the child is bound to the
/// same policy, carries the stored marker and the response carries the ack.
#[allow(clippy::disallowed_methods, reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there")]
#[test]
#[serial_test::serial]
fn u36_worktree_fork_of_governed_session_passes_the_claim() {
    run_with_agent(WORKTREE_FORK_TEST, |agent, fx| async move {
        crate::test_support::ensure_hermetic_git_on_path();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&fx.cwd)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q"]);
        std::fs::write(fx.cwd.join("file.txt"), "x").expect("write");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);

        let source = new_governed(&agent, &fx).await;
        let cwd = fx.cwd.to_string_lossy().into_owned();
        let resume = |params: serde_json::Value| {
            let raw = serde_json::value::to_raw_value(&params).expect("params");
            agent.ext_method(acp::ExtRequest::new("fuigo/git/worktree/resume_session".to_owned(), Arc::from(raw)))
        };
        let base = json!({ "sessionId": source.0.as_ref(), "sourceCwd": cwd, "restoreCode": false });
        let before = stored_sessions();
        assert!(before >= 1, "the governed source is stored");

        let resp = tokio::time::timeout(WAIT, resume(base.clone())).await.expect("timed out").expect("ext response");
        let body: serde_json::Value = serde_json::from_str(resp.0.get()).expect("json");
        assert!(body["result"].is_null(), "refused without the claim: {body}");
        let error = body["error"].to_string();
        assert!(error.contains("session_policy_missing"), "{body}");
        assert_eq!(stored_sessions(), before, "a refused worktree fork leaves no session copy");

        let mut with_key = base;
        with_key["_meta"] = json!({ META_PATH: fx.policy_path, META_SHA256: fx.policy_sha });
        let resp = tokio::time::timeout(WAIT, resume(with_key)).await.expect("timed out").expect("ext response");
        let body: serde_json::Value = serde_json::from_str(resp.0.get()).expect("json");
        let result = &body["result"];
        assert!(result.is_object(), "worktree fork with the claim: {body}");
        assert_eq!(result["_meta"][META_ACK], json!({ "sha256": fx.policy_sha }), "{body}");
        let child = result["sessionId"].as_str().expect("sessionId");
        assert_ne!(child, source.0.as_ref());
        assert_eq!(
            launch_policy::session_binding(child).map(|b| b.sha256),
            Some(fx.policy_sha.clone()),
            "the worktree fork's id is bound to the same policy"
        );
        assert_eq!(stored_sessions(), before + 1, "exactly one copy: the bound child");
        let info = crate::session::info::Info {
            id: acp::SessionId::new(child.to_owned()),
            cwd: result["effectiveCwd"].as_str().expect("effectiveCwd").to_owned(),
        };
        let summary: crate::session::persistence::Summary = serde_json::from_str(
            &std::fs::read_to_string(crate::session::persistence::session_dir(&info).join("summary.json"))
                .expect("child summary"),
        )
        .expect("summary json");
        assert_eq!(
            summary.permission_policy.map(|b| b.sha256),
            Some(fx.policy_sha.clone()),
            "the child carries the stored marker"
        );
    });
}

const WATCHER_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::r94_catalog_drop_watcher_starts_once_per_agent";

/// R-94 (2): the catalog-drop watcher starts once per agent, from whichever `session_setup.rs` site runs first
/// (`session/new` or a cold `session/load`), and a later agent allocated at the same address starts its own. Counted as
/// catalog-reload subscribers: the helper rebuild watcher and the catalog-drop watcher are the only two.
#[test]
#[serial_test::serial]
fn r94_catalog_drop_watcher_starts_once_per_agent() {
    run_with_agent(WATCHER_TEST, |agent, fx| async move {
        let cwd = fx.cwd.clone();
        let watchers = |agent: &super::MvpAgentHandle| agent.models_manager.catalog_reload_subscribers();
        async fn new_plain(agent: &super::MvpAgentHandle, cwd: &std::path::Path) -> acp::SessionId {
            let call = agent.new_session(acp::NewSessionRequest::new(cwd.to_path_buf()));
            tokio::time::timeout(WAIT, call).await.expect("new timed out").expect("new").session_id
        }
        async fn cold_load(agent: &super::MvpAgentHandle, sid: &acp::SessionId, cwd: &std::path::Path) {
            let call = agent.load_session(acp::LoadSessionRequest::new(sid.clone(), cwd.to_path_buf()));
            tokio::time::timeout(WAIT, call).await.expect("load timed out").expect("cold load");
        }
        async fn close(agent: &super::MvpAgentHandle, sid: &acp::SessionId) {
            agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.expect("close");
        }

        let idle = watchers(&agent);
        let first = new_plain(&agent, &cwd).await;
        assert_eq!(watchers(&agent), idle + 2, "session/new starts the catalog-drop watcher");
        let second = new_plain(&agent, &cwd).await;
        close(&agent, &first).await;
        cold_load(&agent, &first, &cwd).await;
        assert_eq!(watchers(&agent), idle + 2, "a second session/new and a cold load start no second watcher");
        close(&agent, &first).await;
        close(&agent, &second).await;
        let address = std::ptr::from_ref::<super::MvpAgent>(&agent) as usize;
        drop(agent);

        let agent = initialized_agent().await;
        let reused = address == std::ptr::from_ref::<super::MvpAgent>(&agent) as usize;
        eprintln!("r94: the second agent reuses the first one's address: {reused}");
        let idle = watchers(&agent);
        cold_load(&agent, &first, &cwd).await;
        assert_eq!(watchers(&agent), idle + 2, "a new agent's cold load starts its own watcher (address reused: {reused})");
        new_plain(&agent, &cwd).await;
        assert_eq!(watchers(&agent), idle + 2, "and its session/new starts no second one");
    });
}

const R101_WINDOW_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::r101_auto_switch_keeps_the_sessions_effective_window";

/// R-101 (3), superseded by R-116 (1): with no menu selection an automatic switch takes the new row's default through
/// the one window function, never above the pair's known limit (R-54/R-64); a model switch is a resolution, so a
/// runtime lowering does not carry over (R-64). Real `session/new`, real session actor.
#[test]
#[serial_test::serial]
fn r101_auto_switch_keeps_the_sessions_effective_window() {
    run_with_agent(R101_WINDOW_TEST, |agent, fx| async move {
        const LOWERED: u64 = 64_000;
        let call = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone()));
        let sid = tokio::time::timeout(WAIT, call).await.expect("new timed out").expect("new").session_id;
        let handle = agent.resident_handle(&sid).expect("resident");
        let models = agent.models_manager.models();
        let current = crate::agent::config::find_model_by_id(&models, handle.model_id.0.as_ref())
            .expect("the session's model is in the catalog");
        // Another model of the same harness if the catalog has one, else the session's own (the window rule is the
        // same either way).
        let (target, target_window) = models
            .iter()
            .find(|(key, e)| {
                key.as_str() != handle.model_id.0.as_ref()
                    && e.info.user_selectable
                    && e.info.agent_type == current.info.agent_type
                    && e.info.context_window.get() > LOWERED
            })
            .map_or((handle.model_id.0.to_string(), current.info.context_window.get()), |(key, e)| {
                (key.clone(), e.info.context_window.get())
            });
        eprintln!("r101: {} -> {target} (row window {target_window})", handle.model_id.0);
        assert!(target_window > LOWERED, "precondition: the new row's default is larger than the session's window");
        let mut sampling = handle.chat_state_handle.get_sampling_config().await.expect("sampling config");
        sampling.context_window = std::num::NonZeroU64::new(LOWERED).expect("non-zero");
        handle.chat_state_handle.update_sampling_config(sampling);

        crate::agent::handlers::model_switch::apply(
            &agent,
            acp::SetSessionModelRequest::new(sid.clone(), acp::ModelId::new(target.clone())),
            crate::agent::handlers::model_switch::SwitchEffort::Preserve,
            crate::agent::handlers::model_switch::SwitchContextWindow::Preserve,
            crate::agent::handlers::model_switch::ConfigNotice::Skip,
            Some(crate::session::ModelSwitchOrigin::Auto),
        )
        .await
        .expect("the automatic switch");
        let after = agent.resident_handle(&sid).expect("resident");
        assert_eq!(after.model_id.0.as_ref(), target.as_str());
        let window = after.chat_state_handle.get_sampling_config().await.expect("sampling config").context_window.get();
        let sampling = after.chat_state_handle.get_sampling_config().await.expect("sampling config");
        let (limit, _) = crate::agent::config::window_for_pair(&sampling.model, &sampling.base_url, std::num::NonZeroU64::new(target_window));
        assert_eq!(window, limit.get(), "R-116: the automatic switch takes the row's {target_window}, capped by window_for_pair");
    });
}

/// R-104 (4): add a row that routes `flux-auto` (a router floor below 1M) but lists a 1M window, as a gateway may.
fn r104_add_flux_1m_row(agent: &super::MvpAgentHandle, key: &str, agent_type: &str) {
    let mut cfg = agent.cfg.borrow().clone();
    cfg.config_models.insert(
        key.to_owned(),
        crate::agent::config::ConfigModelOverride {
            model: Some("flux-auto".to_owned()),
            context_window: Some(1_000_000),
            context_windows: Some(vec![std::num::NonZeroU64::new(1_000_000).expect("non-zero")]),
            agent_type: Some(agent_type.to_owned()),
            ..Default::default()
        },
    );
    agent.models_manager.apply_config(cfg);
}

/// R-104 (4): an automatic switch with the watcher's `Preserve`; returns the session's window after it.
async fn r104_auto_switch_window(agent: &super::MvpAgentHandle, sid: &acp::SessionId, target: &str) -> (u64, u64) {
    crate::agent::handlers::model_switch::apply(
        agent,
        acp::SetSessionModelRequest::new(sid.clone(), acp::ModelId::new(target.to_owned())),
        crate::agent::handlers::model_switch::SwitchEffort::Preserve,
        crate::agent::handlers::model_switch::SwitchContextWindow::Preserve,
        crate::agent::handlers::model_switch::ConfigNotice::Skip,
        Some(crate::session::ModelSwitchOrigin::Auto),
    )
    .await
    .expect("the automatic switch");
    let after = agent.resident_handle(sid).expect("resident");
    assert_eq!(after.model_id.0.as_ref(), target);
    let sampling = after.chat_state_handle.get_sampling_config().await.expect("sampling config");
    let (limit, _) = crate::agent::config::window_for_pair(
        &sampling.model,
        &sampling.base_url,
        std::num::NonZeroU64::new(1_000_000),
    );
    (sampling.context_window.get(), limit.get())
}

const R104_SELECTION_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::r104_a_1m_menu_selection_never_raises_the_auto_window";

/// R-104 (4): the automatic window is final. The session runs a 1M menu selection; the automatic switch lands on a row
/// that lists 1M but whose pair is known to be smaller. The stored selection must not raise the window above
/// `window_for_pair`. Real `session/new`, real session actor.
#[test]
#[serial_test::serial]
fn r104_a_1m_menu_selection_never_raises_the_auto_window() {
    run_with_agent(R104_SELECTION_TEST, |agent, fx| async move {
        const MILLION: u64 = 1_000_000;
        let call = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone()));
        let sid = tokio::time::timeout(WAIT, call).await.expect("new timed out").expect("new").session_id;
        let handle = agent.resident_handle(&sid).expect("resident");
        let agent_type = {
            let models = agent.models_manager.models();
            crate::agent::config::find_model_by_id(&models, handle.model_id.0.as_ref())
                .expect("the session's model is in the catalog")
                .info
                .agent_type
                .clone()
        };
        r104_add_flux_1m_row(&agent, "r104-flux-1m", &agent_type);
        handle.context_window_selection.store(MILLION, std::sync::atomic::Ordering::Relaxed);
        let mut sampling = handle.chat_state_handle.get_sampling_config().await.expect("sampling config");
        sampling.context_window = std::num::NonZeroU64::new(MILLION).expect("non-zero");
        handle.chat_state_handle.update_sampling_config(sampling);

        let (window, limit) = r104_auto_switch_window(&agent, &sid, "r104-flux-1m").await;
        assert!(limit < MILLION, "precondition: the pair's known limit ({limit}) is below the 1M the row lists");
        assert_eq!(window, limit, "a stored 1M selection must not raise the automatic window above window_for_pair");
    });
}

const R104_PIN_RESUME_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::r104_the_pin_survives_resume";

/// R-104 (6): the pin survives resume. The user picks the session's model, the session is closed, and a new agent (a
/// restarted process) loads it: the model is still pinned, so a later catalog drop blocks it instead of switching it.
#[test]
#[serial_test::serial]
fn r104_the_pin_survives_resume() {
    run_with_agent(R104_PIN_RESUME_TEST, |agent, fx| async move {
        let call = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone()));
        let sid = tokio::time::timeout(WAIT, call).await.expect("new timed out").expect("new").session_id;
        let model = agent.resident_handle(&sid).expect("resident").model_id;
        assert!(!agent.session_model_pinned(&sid), "precondition: a default model is not pinned");
        crate::agent::handlers::model_switch::apply(
            &agent,
            acp::SetSessionModelRequest::new(sid.clone(), model.clone()),
            crate::agent::handlers::model_switch::SwitchEffort::Preserve,
            crate::agent::handlers::model_switch::SwitchContextWindow::Preserve,
            crate::agent::handlers::model_switch::ConfigNotice::Skip,
            Some(crate::session::ModelSwitchOrigin::Client { source: "picker", confirm_token: None }),
        )
        .await
        .expect("the user picks the model");
        assert!(agent.session_model_pinned(&sid));
        agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.expect("close");
        drop(agent);

        let agent = initialized_agent().await;
        let call = agent.load_session(acp::LoadSessionRequest::new(sid.clone(), fx.cwd.clone()));
        tokio::time::timeout(WAIT, call).await.expect("load timed out").expect("cold load");
        assert_eq!(agent.resident_handle(&sid).expect("resident").model_id, model);
        assert!(agent.session_model_pinned(&sid), "a resumed session keeps the user's pin");
    });
}
const R104_OVERRIDE_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::r104_an_override_never_raises_the_auto_window";

#[test]
#[serial_test::serial]
fn r104_an_override_never_raises_the_auto_window() {
    run_with_agent(R104_OVERRIDE_TEST, |agent, fx| async move {
        let _debug = EnvGuard::set("FUIGO_DEBUG_CONTEXT_WINDOW", "256000");
        let call = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone()));
        let sid = tokio::time::timeout(WAIT, call).await.expect("new timed out").expect("new").session_id;
        let handle = agent.resident_handle(&sid).expect("resident");
        let agent_type = {
            let models = agent.models_manager.models();
            crate::agent::config::find_model_by_id(&models, handle.model_id.0.as_ref())
                .expect("the session's model is in the catalog")
                .info
                .agent_type
                .clone()
        };
        r104_add_flux_1m_row(&agent, "r104-flux-1m", &agent_type);
        let (window, limit) = r104_auto_switch_window(&agent, &sid, "r104-flux-1m").await;
        assert!(limit < 256_000, "precondition: the pair's known limit ({limit}) is below the override");
        assert_eq!(window, limit, "context_window_override must not raise the automatic window above window_for_pair");
    });
}

const R114_SELECTION_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::r114_an_auto_switch_keeps_the_stored_window_selection";

/// R-114 (1): an automatic switch changes the numeric window only; the user's stored menu selection is untouched.
#[test]
#[serial_test::serial]
fn r114_an_auto_switch_keeps_the_stored_window_selection() {
    run_with_agent(R114_SELECTION_TEST, |agent, fx| async move {
        const MILLION: u64 = 1_000_000;
        let call = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone()));
        let sid = tokio::time::timeout(WAIT, call).await.expect("new timed out").expect("new").session_id;
        let handle = agent.resident_handle(&sid).expect("resident");
        let agent_type = {
            let models = agent.models_manager.models();
            crate::agent::config::find_model_by_id(&models, handle.model_id.0.as_ref())
                .expect("the session's model is in the catalog")
                .info
                .agent_type
                .clone()
        };
        r104_add_flux_1m_row(&agent, "r114-flux-1m", &agent_type);
        handle.context_window_selection.store(MILLION, std::sync::atomic::Ordering::Relaxed);
        let mut sampling = handle.chat_state_handle.get_sampling_config().await.expect("sampling config");
        sampling.context_window = std::num::NonZeroU64::new(MILLION).expect("non-zero");
        handle.chat_state_handle.update_sampling_config(sampling);

        let (window, limit) = r104_auto_switch_window(&agent, &sid, "r114-flux-1m").await;
        assert!(limit < MILLION, "precondition: the pair's known limit ({limit}) is below the 1M selection");
        assert_eq!(window, limit);
        let stored = agent.resident_handle(&sid).expect("resident").context_window_selection.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(stored, MILLION, "an automatic switch must not overwrite the user's stored window selection");
    });
}

const R116_TURN_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::r116_a_turn_after_an_auto_switch_keeps_the_capped_window";

/// R-116 (1): one function computes the numeric window. An automatic switch from a 1M selection onto a pair whose known
/// limit is lower lands on the limit, and the next TURN keeps it (the turn-start reapply raised it back to the stored
/// 1M). The fallback row is keyed by its own slug, so the reapply's lookup finds the row that lists 1M. Switching back
/// to a row with no lower limit restores the kept selection. Real `session/new`, real actor, a real prompt.
#[test]
#[serial_test::serial]
fn r116_a_turn_after_an_auto_switch_keeps_the_capped_window() {
    run_with_agent(R116_TURN_TEST, |agent, fx| async move {
        const MILLION: u64 = 1_000_000;
        let million = std::num::NonZeroU64::new(MILLION).expect("non-zero");
        let call = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone()));
        let sid = tokio::time::timeout(WAIT, call).await.expect("new timed out").expect("new").session_id;
        let handle = agent.resident_handle(&sid).expect("resident");
        assert_ne!(handle.model_id.0.as_ref(), "flux-fast", "precondition: the session starts on another model");
        let agent_type = {
            let models = agent.models_manager.models();
            crate::agent::config::find_model_by_id(&models, handle.model_id.0.as_ref())
                .expect("the session's model is in the catalog")
                .info
                .agent_type
                .clone()
        };
        let mut cfg = agent.cfg.borrow().clone();
        for (key, model) in [("flux-fast", "flux-fast"), ("r116-own-1m", "r116-own-1m")] {
            cfg.config_models.insert(
                key.to_owned(),
                crate::agent::config::ConfigModelOverride {
                    model: Some(model.to_owned()),
                    context_window: Some(MILLION),
                    context_windows: Some(vec![million]),
                    agent_type: Some(agent_type.clone()),
                    ..Default::default()
                },
            );
        }
        agent.models_manager.apply_config(cfg);
        {
            let models = agent.models_manager.models();
            let row = crate::agent::config::find_model_by_id(&models, "flux-fast").expect("the fallback row");
            assert!(row.info.supports_context_window(million), "precondition: the reapply's lookup finds the row that lists 1M");
        }
        handle.context_window_selection.store(MILLION, std::sync::atomic::Ordering::Relaxed);
        let mut sampling = handle.chat_state_handle.get_sampling_config().await.expect("sampling config");
        sampling.context_window = million;
        handle.chat_state_handle.update_sampling_config(sampling);

        let (window, limit) = r104_auto_switch_window(&agent, &sid, "flux-fast").await;
        assert!(limit < MILLION, "precondition: the pair's known limit ({limit}) is below the 1M the row lists");
        assert_eq!(window, limit, "the automatic switch lands on window_for_pair");

        let prompt = agent.prompt(acp::PromptRequest::new(
            sid.clone(),
            vec![acp::ContentBlock::Text(acp::TextContent::new("hi"))],
        ));
        let _ = tokio::time::timeout(WAIT, prompt).await.expect("prompt timed out");
        let after = agent.resident_handle(&sid).expect("resident");
        let window = after.chat_state_handle.get_sampling_config().await.expect("sampling config").context_window.get();
        assert_eq!(window, limit, "a turn after the automatic switch must not raise the window above window_for_pair");
        assert_eq!(after.context_window_selection.load(std::sync::atomic::Ordering::Relaxed), MILLION, "the selection is kept");

        r114_pick(&agent, &sid, &acp::ModelId::new("r116-own-1m")).await.expect("the user switches back");
        let window = after.chat_state_handle.get_sampling_config().await.expect("sampling config").context_window.get();
        assert_eq!(window, MILLION, "a row that supports the kept selection restores it");
    });
}

async fn r114_pick(agent: &super::MvpAgentHandle, sid: &acp::SessionId, model: &acp::ModelId) -> Result<acp::SetSessionModelResponse, acp::Error> {
    crate::agent::handlers::model_switch::apply(
        agent,
        acp::SetSessionModelRequest::new(sid.clone(), model.clone()),
        crate::agent::handlers::model_switch::SwitchEffort::Preserve,
        crate::agent::handlers::model_switch::SwitchContextWindow::Preserve,
        crate::agent::handlers::model_switch::ConfigNotice::Skip,
        Some(crate::session::ModelSwitchOrigin::Client { source: "picker", confirm_token: None }),
    )
    .await
}

const R114_PIN_RETRY_TEST: &str = "agent::mvp_agent::tests::u36_launch_policy_tests::r114_a_failed_pin_write_is_retried";

/// R-114 (2): the pin is written on every user pick, so one lost write is repaired by the next pick of the model.
#[test]
#[serial_test::serial]
fn r114_a_failed_pin_write_is_retried() {
    run_with_agent(R114_PIN_RETRY_TEST, |agent, fx| async move {
        let call = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone()));
        let sid = tokio::time::timeout(WAIT, call).await.expect("new timed out").expect("new").session_id;
        let handle = agent.resident_handle(&sid).expect("resident");
        r114_pick(&agent, &sid, &handle.model_id).await.expect("the user picks the model");
        let read = || {
            crate::session::storage::JsonlStorageAdapter::with_root(crate::util::fuigo_home::fuigo_home())
                .read_summary_sync(&handle.info)
                .expect("summary")
                .model_pinned
        };
        assert!(read(), "precondition: the first pick is recorded");
        // The write is lost (as an I/O error would lose it) while the in-memory pin stays.
        crate::session::persistence::write_model_pinned(&handle.info, false).await.expect("un-stamp");
        assert!(!read());
        r114_pick(&agent, &sid, &handle.model_id).await.expect("the user picks it again");
        assert!(read(), "the next pick must write the pin again");
    });
}

const R114_LOAD_TEST: &str = "agent::mvp_agent::tests::u36_launch_policy_tests::r114_a_pinned_model_missing_at_load_session_keeps_the_pin";

/// R-114 (3): the pinned-missing case through the real `session/load`, not the restore helper: the pin and the persisted
/// model stay, and the session is blocked.
#[test]
#[serial_test::serial]
fn r114_a_pinned_model_missing_at_load_session_keeps_the_pin() {
    run_with_agent(R114_LOAD_TEST, |agent, fx| async move {
        let call = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone()));
        let sid = tokio::time::timeout(WAIT, call).await.expect("new timed out").expect("new").session_id;
        let agent_type = {
            let handle = agent.resident_handle(&sid).expect("resident");
            let models = agent.models_manager.models();
            crate::agent::config::find_model_by_id(&models, handle.model_id.0.as_ref())
                .expect("the session's model is in the catalog")
                .info
                .agent_type
                .clone()
        };
        // A row with its own routing slug: the saved session records the slug, which the next process's catalog lacks.
        let mut cfg = agent.cfg.borrow().clone();
        cfg.config_models.insert(
            "r114-gone".to_owned(),
            crate::agent::config::ConfigModelOverride {
                model: Some("r114-gone-model".to_owned()),
                agent_type: Some(agent_type.clone()),
                ..Default::default()
            },
        );
        agent.models_manager.apply_config(cfg);
        crate::agent::handlers::model_switch::apply(
            &agent,
            acp::SetSessionModelRequest::new(sid.clone(), acp::ModelId::new("r114-gone")),
            crate::agent::handlers::model_switch::SwitchEffort::Preserve,
            crate::agent::handlers::model_switch::SwitchContextWindow::Preserve,
            crate::agent::handlers::model_switch::ConfigNotice::Skip,
            Some(crate::session::ModelSwitchOrigin::Client { source: "picker", confirm_token: None }),
        )
        .await
        .expect("the user picks the model");
        agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.expect("close");
        drop(agent);

        // A new process whose catalog no longer has the row.
        let agent = initialized_agent().await;
        agent.models_manager.mark_real_catalog();
        let call = agent.load_session(acp::LoadSessionRequest::new(sid.clone(), fx.cwd.clone()));
        tokio::time::timeout(WAIT, call).await.expect("load timed out").expect("cold load");
        assert_eq!(agent.resident_handle(&sid).expect("resident").model_id.0.as_ref(), "r114-gone-model", "no silent fallback");
        assert!(agent.session_model_pinned(&sid), "the pin survives the load");
        assert_eq!(
            agent.session_registry.unavailable_model(&sid).map(|m| m.0.to_string()),
            Some("r114-gone-model".to_string()),
            "the session is blocked"
        );
    });
}

const R119_NOTIFY_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::r119_the_client_is_told_the_effective_window_after_an_auto_switch";

/// R-119 (1, Fable M3): after an automatic switch onto a pair whose known limit is below the stored 1M selection, the
/// model list's meta (and the model-changed notification, from the same function) carries the effective window, while
/// the stored selection itself is kept.
#[test]
#[serial_test::serial]
fn r119_the_client_is_told_the_effective_window_after_an_auto_switch() {
    run_with_agent(R119_NOTIFY_TEST, |agent, fx| async move {
        const MILLION: u64 = 1_000_000;
        let call = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone()));
        let sid = tokio::time::timeout(WAIT, call).await.expect("new timed out").expect("new").session_id;
        let handle = agent.resident_handle(&sid).expect("resident");
        let agent_type = {
            let models = agent.models_manager.models();
            crate::agent::config::find_model_by_id(&models, handle.model_id.0.as_ref())
                .expect("the session's model is in the catalog")
                .info
                .agent_type
                .clone()
        };
        r104_add_flux_1m_row(&agent, "r119-flux-1m", &agent_type);
        handle.context_window_selection.store(MILLION, std::sync::atomic::Ordering::Relaxed);
        let mut sampling = handle.chat_state_handle.get_sampling_config().await.expect("sampling config");
        sampling.context_window = std::num::NonZeroU64::new(MILLION).expect("non-zero");
        handle.chat_state_handle.update_sampling_config(sampling);

        let (window, limit) = r104_auto_switch_window(&agent, &sid, "r119-flux-1m").await;
        assert!(limit < MILLION, "precondition: the pair's known limit ({limit}) is below the 1M selection");
        assert_eq!(window, limit);
        let state = agent.session_model_state(&sid).await;
        let told = state
            .available_models
            .iter()
            .find(|info| info.model_id == state.current_model_id)
            .and_then(|info| info.meta.as_ref())
            .and_then(|meta| meta.get(fuigo_sampling_types::CONTEXT_WINDOW_META_KEY))
            .and_then(serde_json::Value::as_u64);
        assert_eq!(told, Some(limit), "the client must be told the effective window, not the stale stored selection");
        let stored = agent.resident_handle(&sid).expect("resident").context_window_selection.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(stored, MILLION, "the selection itself is kept");
    });
}

const R119_PIN_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::r119_a_pin_written_before_the_summary_exists_lands_with_it";

/// R-119 (2): a pin write that finds no stored summary yet (no session writer exists) is queued in the pending
/// mechanism and lands with the first summary write after the summary appears.
#[test]
#[serial_test::serial]
fn r119_a_pin_written_before_the_summary_exists_lands_with_it() {
    run_with_agent(R119_PIN_TEST, |agent, fx| async move {
        let call = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone()));
        let sid = tokio::time::timeout(WAIT, call).await.expect("new timed out").expect("new").session_id;
        let mut info = agent.resident_handle(&sid).expect("resident").info.clone();
        info.id = acp::SessionId::new("r119-ghost");
        crate::session::persistence::write_model_pinned(&info, true).await.expect("the pin is queued, not an error");
        let adapter = crate::session::storage::JsonlStorageAdapter::with_root(crate::util::fuigo_home::fuigo_home());
        crate::session::storage::StorageAdapter::init_session(&adapter, &info, crate::session::persistence::default_model_id())
            .await
            .expect("the summary appears");
        let activity = crate::session::storage::summary_write::SummaryPatch { record_activity: true, ..Default::default() };
        adapter.apply_summary_patch(&info, activity).await.expect("the next summary write");
        assert!(adapter.read_summary_sync(&info).expect("summary").model_pinned, "the queued pin must land");
    });
}

// ---- R-127 -----------------------------------------------------------------------------------------------------
const R127_MILLION: u64 = 1_000_000;
const R127_ROW: &str = "flux-fast";

/// A config row keyed on its own slug (`flux-fast`) whose window the user set to 1M, on the session's agent type.
fn r127_add_row(agent: &super::MvpAgentHandle, agent_type: &str) {
    let mut cfg = agent.cfg.borrow().clone();
    cfg.config_models.insert(
        R127_ROW.to_owned(),
        crate::agent::config::ConfigModelOverride {
            model: Some(R127_ROW.to_owned()),
            context_window: Some(R127_MILLION),
            context_windows: Some(vec![std::num::NonZeroU64::new(R127_MILLION).expect("non-zero")]),
            agent_type: Some(agent_type.to_owned()),
            ..Default::default()
        },
    );
    agent.models_manager.apply_config(cfg);
}

async fn r127_new_session(agent: &super::MvpAgentHandle, fx: &Fixture) -> (acp::SessionId, String) {
    let call = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone()));
    let sid = tokio::time::timeout(WAIT, call).await.expect("new timed out").expect("new").session_id;
    let handle = agent.resident_handle(&sid).expect("resident");
    let agent_type = {
        let models = agent.models_manager.models();
        crate::agent::config::find_model_by_id(&models, handle.model_id.0.as_ref())
            .expect("the session's model is in the catalog")
            .info
            .agent_type
            .clone()
    };
    (sid, agent_type)
}

async fn r127_sampling(agent: &super::MvpAgentHandle, sid: &acp::SessionId) -> fuigo_sampling_types::SamplingConfig {
    agent.resident_handle(sid).expect("resident").chat_state_handle.get_sampling_config().await.expect("sampling config")
}

async fn r127_window(agent: &super::MvpAgentHandle, sid: &acp::SessionId) -> u64 {
    r127_sampling(agent, sid).await.context_window.get()
}

/// A real turn; it must complete (R-132 Medium: the prompt's own result is asserted, not only the timeout).
async fn r127_turn(agent: &super::MvpAgentHandle, sid: &acp::SessionId) {
    let prompt = agent.prompt(acp::PromptRequest::new(
        sid.clone(),
        vec![acp::ContentBlock::Text(acp::TextContent::new("hi"))],
    ));
    let response = tokio::time::timeout(WAIT, prompt).await.expect("prompt timed out");
    response.expect("the turn completes");
}

/// Close the session, restart the agent (a new process catalog with the same config row) and resume it.
async fn r127_resume(agent: super::MvpAgentHandle, sid: &acp::SessionId, fx: &Fixture, agent_type: &str) -> super::MvpAgentHandle {
    agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.expect("close");
    drop(agent);
    let agent = initialized_agent().await;
    r127_add_row(&agent, agent_type);
    let call = agent.load_session(acp::LoadSessionRequest::new(sid.clone(), fx.cwd.clone()));
    tokio::time::timeout(WAIT, call).await.expect("load timed out").expect("cold load");
    agent
}

const R127_PROBE_TEST: &str = "agent::mvp_agent::tests::u36_launch_policy_tests::r127_the_window_follows_the_switch_origin";

/// R-127: the known-limit probe as the regression test. The `flux-fast` row is set to 1M by the user, above the pair's
/// known limit (`window_for_pair` the 1M row's known limit). A user pick keeps the user's 1M (and the next turn keeps it, the bbcd850e
/// behaviour R-116 broke); an automatic switch, on a second unpinned session, is capped. Every value is the bbcd850e
/// column, asserted at once so a failure shows the whole column.
#[test]
#[serial_test::serial]
fn r127_the_window_follows_the_switch_origin() {
    run_with_agent(R127_PROBE_TEST, |agent, fx| async move {
        let mut seen: Vec<(&str, u64)> = Vec::new();
        let (sid, agent_type) = r127_new_session(&agent, &fx).await;
        seen.push(("session/new", r127_window(&agent, &sid).await));
        r127_add_row(&agent, &agent_type);
        r114_pick(&agent, &sid, &acp::ModelId::new(R127_ROW)).await.expect("the user picks the 1M row");
        seen.push(("user pick", r127_window(&agent, &sid).await));
        let sampling = r127_sampling(&agent, &sid).await;
        let limit = crate::agent::config::window_for_pair(&sampling.model, &sampling.base_url, std::num::NonZeroU64::new(R127_MILLION)).0.get();
        assert_eq!(limit, 922_000, "precondition: the pair's known limit is below the row's 1M");
        r127_turn(&agent, &sid).await;
        seen.push(("next prompt", r127_window(&agent, &sid).await));
        let agent = r127_resume(agent, &sid, &fx, &agent_type).await;
        seen.push(("resume", r127_window(&agent, &sid).await));
        r127_turn(&agent, &sid).await;
        seen.push(("resume+prompt", r127_window(&agent, &sid).await));
        // A second, unpinned session: an automatic switch onto the row (a pinned session refuses it).
        let (sid2, _) = r127_new_session(&agent, &fx).await;
        crate::agent::handlers::model_switch::apply(
            &agent,
            acp::SetSessionModelRequest::new(sid2.clone(), acp::ModelId::new(R127_ROW.to_owned())),
            crate::agent::handlers::model_switch::SwitchEffort::Preserve,
            crate::agent::handlers::model_switch::SwitchContextWindow::Preserve,
            crate::agent::handlers::model_switch::ConfigNotice::Skip,
            Some(crate::session::ModelSwitchOrigin::Auto),
        )
        .await
        .expect("the automatic switch");
        assert_eq!(r127_sampling(&agent, &sid2).await.model, R127_ROW, "the automatic switch landed on the row");
        seen.push(("auto switch", r127_window(&agent, &sid2).await));
        r127_turn(&agent, &sid2).await;
        seen.push(("auto+prompt", r127_window(&agent, &sid2).await));
        let agent = r127_resume(agent, &sid2, &fx, &agent_type).await;
        seen.push(("resume", r127_window(&agent, &sid2).await));
        r127_turn(&agent, &sid2).await;
        seen.push(("resume+prompt", r127_window(&agent, &sid2).await));
        // R-478 (1): the resumed session keeps its hidden `flux-fast` row while no list is in, so the prompt after a resume
        // runs on it: the user's 1M after the user pick, the capped window after the automatic switch.
        let expected: Vec<(&str, u64)> = vec![
            ("session/new", 129_024),
            ("user pick", R127_MILLION),
            ("next prompt", R127_MILLION),
            ("resume", 129_024),
            ("resume+prompt", R127_MILLION),
            ("auto switch", 922_000),
            ("auto+prompt", 922_000),
            ("resume", 129_024),
            ("resume+prompt", 922_000),
        ];
        assert_eq!(seen, expected, "the bbcd850e column");
    });
}

const R127_UNLISTED_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::r127_the_client_is_told_the_window_when_the_selection_is_unlisted";

/// R-127 (a), Fable M1: after an automatic switch, a stored selection the new row does not list falls back to the row's
/// window; the client is told that window, not the smaller stale selection.
#[test]
#[serial_test::serial]
fn r127_the_client_is_told_the_window_when_the_selection_is_unlisted() {
    run_with_agent(R127_UNLISTED_TEST, |agent, fx| async move {
        const SMALL: u64 = 64_000;
        let (sid, agent_type) = r127_new_session(&agent, &fx).await;
        // The R-119 row shape (keyed apart from its model), so the client's model list carries the window meta.
        r104_add_flux_1m_row(&agent, "r127-unlisted", &agent_type);
        {
            let models = agent.models_manager.models();
            let row = crate::agent::config::find_model_by_id(&models, "r127-unlisted").expect("the row");
            assert!(
                !row.info.supports_context_window(std::num::NonZeroU64::new(SMALL).expect("non-zero")),
                "precondition: the row does not list the stored selection"
            );
        }
        let handle = agent.resident_handle(&sid).expect("resident");
        handle.context_window_selection.store(SMALL, std::sync::atomic::Ordering::Relaxed);
        // An automatic switch keeps the stored selection (R-114), so the client still has one to be told.
        let (window, _) = r104_auto_switch_window(&agent, &sid, "r127-unlisted").await;
        let state = agent.session_model_state(&sid).await;
        let told = state
            .available_models
            .iter()
            .find(|info| info.model_id == state.current_model_id)
            .and_then(|info| info.meta.as_ref())
            .and_then(|meta| meta.get(fuigo_sampling_types::CONTEXT_WINDOW_META_KEY))
            .and_then(serde_json::Value::as_u64);
        assert_eq!(told, Some(window), "the client must be told the session's window, not the unlisted selection");
    });
}

const R127_PIN_HELD_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::r127_a_pin_whose_writer_cannot_be_claimed_is_queued";

/// R-127 (b), Fable M2: a pin write that fails while claiming the session's writer (the session is held elsewhere) is
/// queued and lands with the next summary write.
#[allow(clippy::disallowed_methods, reason = "test code: the test stands in for another process holding the session's lock file in a test FUIGO_HOME")]
#[test]
#[serial_test::serial]
fn r127_a_pin_whose_writer_cannot_be_claimed_is_queued() {
    run_with_agent(R127_PIN_HELD_TEST, |agent, fx| async move {
        let (sid, _) = r127_new_session(&agent, &fx).await;
        let mut info = agent.resident_handle(&sid).expect("resident").info.clone();
        info.id = acp::SessionId::new("r127-dormant");
        let adapter = crate::session::storage::JsonlStorageAdapter::with_root(crate::util::fuigo_home::fuigo_home());
        crate::session::storage::StorageAdapter::init_session(&adapter, &info, crate::session::persistence::default_model_id())
            .await
            .expect("a dormant session with a summary");
        // What another process holds while the session is open there (an OS lock belongs to the open file).
        let other = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(adapter.session_dir(&info).join(crate::session::session_writer_lock::SESSION_WRITER_LOCK_FILE))
            .expect("open the lock file");
        other.try_lock().expect("the other process takes the session");
        let result = crate::session::persistence::write_model_pinned(&info, true).await;
        other.unlock().expect("the other process lets go");
        assert!(result.is_err(), "precondition: the writer cannot be claimed");
        let activity = crate::session::storage::summary_write::SummaryPatch { record_activity: true, ..Default::default() };
        adapter.apply_summary_patch(&info, activity).await.expect("the next summary write");
        assert!(adapter.read_summary_sync(&info).expect("summary").model_pinned, "the queued pin must land");
    });
}

// ---- R-132 -----------------------------------------------------------------------------------------------------
const R132_ROW: &str = R127_ROW;

/// The R-127 row (keyed on its own slug, so the session saves the key), also selectable under API auth.
fn r132_add_row(agent: &super::MvpAgentHandle, key: &str, agent_type: &str) {
    let mut cfg = agent.cfg.borrow().clone();
    cfg.config_models.insert(
        key.to_owned(),
        crate::agent::config::ConfigModelOverride {
            model: Some(key.to_owned()),
            context_window: Some(R127_MILLION),
            context_windows: Some(vec![std::num::NonZeroU64::new(R127_MILLION).expect("non-zero")]),
            agent_type: Some(agent_type.to_owned()),
            supported_in_api: Some(true),
            hidden: Some(false),
            ..Default::default()
        },
    );
    agent.models_manager.apply_config(cfg);
}
const R132_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::r132_an_auto_capped_selection_stays_capped_after_cold_resume";

/// R-132 (Astra R5 High, Fable R5): an unpinned session holding a 1M selection is switched automatically onto a row that
/// lists 1M, so its window is capped at the pair's known limit while the selection is kept and saved. A cold resume
/// (with no turn) and the next turn keep the cap: the switch origin is saved with the session. The row is the R-119
/// shape (keyed apart from its model), which stays selectable in the resumed process, so the resume keeps the session on
/// it (a load before the list keeps the saved hidden R-127 `flux-fast` row, R-479; a later pick falls back to another model).
#[test]
#[serial_test::serial]
fn r132_an_auto_capped_selection_stays_capped_after_cold_resume() {
    run_with_agent(R132_TEST, |agent, fx| async move {
        let mut seen: Vec<(&str, u64)> = Vec::new();
        let (sid, agent_type) = r127_new_session(&agent, &fx).await;
        r132_add_row(&agent, R132_ROW, &agent_type);
        agent
            .resident_handle(&sid)
            .expect("resident")
            .context_window_selection
            .store(R127_MILLION, std::sync::atomic::Ordering::Relaxed);
        crate::agent::handlers::model_switch::apply(
            &agent,
            acp::SetSessionModelRequest::new(sid.clone(), acp::ModelId::new(R132_ROW.to_owned())),
            crate::agent::handlers::model_switch::SwitchEffort::Preserve,
            crate::agent::handlers::model_switch::SwitchContextWindow::Preserve,
            crate::agent::handlers::model_switch::ConfigNotice::Skip,
            Some(crate::session::ModelSwitchOrigin::Auto),
        )
        .await
        .expect("the automatic switch");
        let on_row = |agent: &super::MvpAgentHandle| agent.resident_handle(&sid).expect("resident").model_id.0.to_string();
        assert_eq!(on_row(&agent), R132_ROW, "the automatic switch landed on the row");
        let sampling = r127_sampling(&agent, &sid).await;
        let limit = crate::agent::config::window_for_pair(
            &sampling.model,
            &sampling.base_url,
            std::num::NonZeroU64::new(R127_MILLION),
        )
        .0
        .get();
        assert!(limit < R127_MILLION, "precondition: the pair's known limit ({limit}) is below the row's 1M");
        seen.push(("auto switch", r127_window(&agent, &sid).await));
        r127_turn(&agent, &sid).await;
        seen.push(("auto+prompt", r127_window(&agent, &sid).await));
        let info = agent.resident_handle(&sid).expect("resident").info.clone();
        agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.expect("close");
        drop(agent);
        let adapter = crate::session::storage::JsonlStorageAdapter::with_root(crate::util::fuigo_home::fuigo_home());
        let saved = adapter.read_summary_sync(&info).expect("summary");
        assert_eq!(saved.context_window.map(std::num::NonZeroU64::get), Some(R127_MILLION), "precondition: the 1M selection is saved");
        assert!(!saved.model_pinned, "precondition: the session is unpinned");
        let agent = initialized_agent().await;
        r132_add_row(&agent, R132_ROW, &agent_type);
        let call = agent.load_session(acp::LoadSessionRequest::new(sid.clone(), fx.cwd.clone()));
        tokio::time::timeout(WAIT, call).await.expect("load timed out").expect("cold load");
        assert_eq!(on_row(&agent), R132_ROW, "the resumed session runs the row");
        seen.push(("resume", r127_window(&agent, &sid).await));
        r127_turn(&agent, &sid).await;
        seen.push(("resume+prompt", r127_window(&agent, &sid).await));
        let expected: Vec<(&str, u64)> =
            vec![("auto switch", limit), ("auto+prompt", limit), ("resume", limit), ("resume+prompt", limit)];
        assert_eq!(seen, expected, "an automatic switch stays capped across a cold resume");
    });
}

// ---- R-138 -----------------------------------------------------------------------------------------------------
const R138_SAVED: &str = "r138-saved";

/// The pair's known limit for the session's model (what `window_for_pair` allows a 1M ask).
async fn r138_limit(agent: &super::MvpAgentHandle, sid: &acp::SessionId) -> u64 {
    let sampling = r127_sampling(agent, sid).await;
    crate::agent::config::window_for_pair(&sampling.model, &sampling.base_url, std::num::NonZeroU64::new(R127_MILLION))
        .0
        .get()
}

/// The R-132 setup: an unpinned session holding a 1M selection is switched automatically onto `key`, then closed.
async fn r138_auto_capped_session(
    agent: super::MvpAgentHandle,
    fx: &Fixture,
    key: &str,
) -> (acp::SessionId, String, crate::session::info::Info) {
    let (sid, agent_type) = r127_new_session(&agent, fx).await;
    r132_add_row(&agent, key, &agent_type);
    agent
        .resident_handle(&sid)
        .expect("resident")
        .context_window_selection
        .store(R127_MILLION, std::sync::atomic::Ordering::Relaxed);
    crate::agent::handlers::model_switch::apply(
        &agent,
        acp::SetSessionModelRequest::new(sid.clone(), acp::ModelId::new(key.to_owned())),
        crate::agent::handlers::model_switch::SwitchEffort::Preserve,
        crate::agent::handlers::model_switch::SwitchContextWindow::Preserve,
        crate::agent::handlers::model_switch::ConfigNotice::Skip,
        Some(crate::session::ModelSwitchOrigin::Auto),
    )
    .await
    .expect("the automatic switch");
    let info = agent.resident_handle(&sid).expect("resident").info.clone();
    agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.expect("close");
    drop(agent);
    (sid, agent_type, info)
}

fn r138_summary(info: &crate::session::info::Info) -> crate::session::persistence::Summary {
    crate::session::storage::JsonlStorageAdapter::with_root(crate::util::fuigo_home::fuigo_home())
        .read_summary_sync(info)
        .expect("summary")
}

/// The R-132 row config (visible, 1M) on `key`, plus an optional `allowed_models` list.
fn r138_config(agent: &super::MvpAgentHandle, keys: &[&str], agent_type: &str, allowed: Option<&[&str]>) -> crate::agent::config::Config {
    let mut cfg = agent.cfg.borrow().clone();
    for key in keys {
        cfg.config_models.insert(
            (*key).to_owned(),
            crate::agent::config::ConfigModelOverride {
                model: Some((*key).to_owned()),
                context_window: Some(R127_MILLION),
                context_windows: Some(vec![std::num::NonZeroU64::new(R127_MILLION).expect("non-zero")]),
                agent_type: Some(agent_type.to_owned()),
                supported_in_api: Some(true),
                hidden: Some(false),
                ..Default::default()
            },
        );
    }
    cfg.models.allowed_models = allowed.map(|keys| keys.iter().map(|key| (*key).to_owned()).collect());
    cfg
}

const R138_FAILED_RESTORE_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::r138_a_failed_restore_still_caps_the_next_turn";

/// R-138 (1): the saved switch origin is loaded before the restore switch. Here the restore cannot run (no model is
/// selectable at load, so the saved model is kept unverified and is not in the catalog), and the catalog wait does not
/// settle, so the 1M selection is kept for the next turn. When the catalog arrives, that turn stays capped.
#[test]
#[serial_test::serial]
fn r138_a_failed_restore_still_caps_the_next_turn() {
    run_with_agent(R138_FAILED_RESTORE_TEST, |agent, fx| async move { r138_failed_restore(agent, fx, false).await });
}

const R143_FAILED_RESTORE_OVERRIDE_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::r143_a_failed_restore_caps_a_debug_override_window";

/// R-143 (Astra R6): the same with `FUIGO_DEBUG_CONTEXT_WINDOW=1000000`; the turn reapply skips an override, so the
/// load itself caps the current numeric window.
#[test]
#[serial_test::serial]
fn r143_a_failed_restore_caps_a_debug_override_window() {
    run_with_agent(R143_FAILED_RESTORE_OVERRIDE_TEST, |agent, fx| async move { r138_failed_restore(agent, fx, true).await });
}

async fn r138_failed_restore(agent: super::MvpAgentHandle, fx: Fixture, debug_override: bool) {
    {
        let (sid, agent_type, info) = r138_auto_capped_session(agent, &fx, R138_SAVED).await;
        let saved = r138_summary(&info);
        assert!(saved.auto_window, "precondition: the automatic switch is saved");
        assert_eq!(saved.context_window.map(std::num::NonZeroU64::get), Some(R127_MILLION), "precondition: 1M saved");
        // A new process: the spawn default's row lists 1M, nothing is selectable, and the saved row is unknown.
        let agent = initialized_agent().await;
        let _debug = debug_override.then(|| EnvGuard::set("FUIGO_DEBUG_CONTEXT_WINDOW", "1000000"));
        let default_key = agent.models_manager.current_model_id().0.to_string();
        let default_row: &[&str] = &[default_key.as_str()];
        agent.models_manager.apply_config(r138_config(&agent, default_row, &agent_type, Some(&["r138-nothing"])));
        assert!(agent.models_manager.available().is_empty(), "precondition: nothing is selectable at load");
        let call = agent.load_session(acp::LoadSessionRequest::new(sid.clone(), fx.cwd.clone()));
        tokio::time::timeout(WAIT, call).await.expect("load timed out").expect("cold load");
        assert_eq!(r127_sampling(&agent, &sid).await.model, default_key, "precondition: the restore did not run");
        let limit = r138_limit(&agent, &sid).await;
        assert!(limit < R127_MILLION, "precondition: the pair's known limit ({limit}) is below the row's 1M");
        // The catalog arrives and still does not name the saved model (R-234: a list that names it restores it, and the window
        // is then the saved model's own): the restore cannot run, and the stand-in keeps the automatic cap.
        agent.models_manager.apply_config(r138_config(&agent, default_row, &agent_type, None));
        r127_turn(&agent, &sid).await;
        assert_eq!(r127_window(&agent, &sid).await, limit, "the next turn keeps the automatic cap");
    }
}

const R138_FALLBACK_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::r138_a_load_fallback_is_an_automatic_switch";

/// R-138 (2): an unpinned session whose saved model left the catalog falls back at load; that is an automatic switch,
/// so a saved 1M selection is capped on the fallback row, and the cap is saved for the next resume.
#[test]
#[serial_test::serial]
fn r138_a_load_fallback_is_an_automatic_switch() {
    run_with_agent(R138_FALLBACK_TEST, |agent, fx| async move {
        let (sid, agent_type) = r127_new_session(&agent, &fx).await;
        r132_add_row(&agent, "r138-gone", &agent_type);
        // A session-setup switch (no origin): neither a user pick nor an automatic switch.
        crate::agent::handlers::model_switch::apply(
            &agent,
            acp::SetSessionModelRequest::new(sid.clone(), acp::ModelId::new("r138-gone")),
            crate::agent::handlers::model_switch::SwitchEffort::Preserve,
            crate::agent::handlers::model_switch::SwitchContextWindow::Set(std::num::NonZeroU64::new(R127_MILLION)),
            crate::agent::handlers::model_switch::ConfigNotice::Skip,
            None,
        )
        .await
        .expect("the switch");
        let info = agent.resident_handle(&sid).expect("resident").info.clone();
        agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.expect("close");
        drop(agent);
        let saved = r138_summary(&info);
        assert_eq!(saved.current_model_id.0.as_ref(), "r138-gone", "precondition: the saved model");
        assert_eq!(saved.context_window.map(std::num::NonZeroU64::get), Some(R127_MILLION), "precondition: 1M saved");
        assert!(!saved.auto_window && !saved.model_pinned, "precondition: no automatic switch, no pin");
        let mut seen: Vec<(&str, u64)> = Vec::new();
        let mut limits = Vec::new();
        for step in ["resume", "resume 2"] {
            // A new process: `r138-gone` left the catalog; the only selectable row is the 1M `flux-fast` row.
            let agent = initialized_agent().await;
            agent.models_manager.mark_real_catalog();
            agent.models_manager.apply_config(r138_config(&agent, &[R132_ROW], &agent_type, Some(&[R132_ROW])));
            let call = agent.load_session(acp::LoadSessionRequest::new(sid.clone(), fx.cwd.clone()));
            tokio::time::timeout(WAIT, call).await.expect("load timed out").expect("cold load");
            assert_eq!(r127_sampling(&agent, &sid).await.model, R132_ROW, "the load fell back to the row");
            let limit = r138_limit(&agent, &sid).await;
            assert!(limit < R127_MILLION, "precondition: the pair's known limit ({limit}) is below the row's 1M");
            limits.push(limit);
            seen.push((step, r127_window(&agent, &sid).await));
            r127_turn(&agent, &sid).await;
            seen.push(("+prompt", r127_window(&agent, &sid).await));
            agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.expect("close");
            drop(agent);
        }
        let limit = limits.first().copied().expect("a limit");
        let expected: Vec<(&str, u64)> =
            vec![("resume", limit), ("+prompt", limit), ("resume 2", limit), ("+prompt", limit)];
        assert_eq!(seen, expected, "a load fallback is capped like an automatic switch");
        assert!(r138_summary(&info).auto_window, "the fallback is saved as an automatic switch");
    });
}

const R138_FORK_TEST: &str = "agent::mvp_agent::tests::u36_launch_policy_tests::r138_a_forked_child_keeps_the_cap";

/// R-138 (4): a `session/fork` child is a copy on disk that the client then loads, so it goes through the same restore;
/// the copy carries the flag (`fork_summary`). Pins today's behaviour (no product change).
#[test]
#[serial_test::serial]
fn r138_a_forked_child_keeps_the_cap() {
    run_with_agent(R138_FORK_TEST, |agent, fx| async move {
        let (sid, agent_type, info) = r138_auto_capped_session(agent, &fx, R132_ROW).await;
        let request = crate::session::fork::ForkSessionRequest {
            source_session_id: sid.0.to_string(),
            source_cwd: info.cwd.clone(),
            new_cwd: info.cwd.clone(),
            ..Default::default()
        };
        let child = acp::SessionId::new(
            crate::session::fork::fork_session(request, "r138-test", None).await.expect("fork").new_session_id,
        );
        let agent = initialized_agent().await;
        r132_add_row(&agent, R132_ROW, &agent_type);
        let call = agent.load_session(acp::LoadSessionRequest::new(child.clone(), fx.cwd.clone()));
        tokio::time::timeout(WAIT, call).await.expect("load timed out").expect("cold load of the child");
        assert_eq!(r127_sampling(&agent, &child).await.model, R132_ROW, "the child runs the row");
        let limit = r138_limit(&agent, &child).await;
        assert!(limit < R127_MILLION, "precondition: the pair's known limit ({limit}) is below the row's 1M");
        let mut seen = vec![("load", r127_window(&agent, &child).await)];
        r127_turn(&agent, &child).await;
        seen.push(("+prompt", r127_window(&agent, &child).await));
        assert_eq!(seen, vec![("load", limit), ("+prompt", limit)], "the forked child keeps the parent's cap");
    });
}

const R143_GONE: &str = "fuigo-build-r143-gone";
const R143_BLOCKED_TEST: &str =
    "agent::mvp_agent::tests::u36_launch_policy_tests::r143_a_blocked_restore_onto_a_fallback_row_is_saved_automatic";

/// R-143 (Fable M1): a saved model that left the catalog with no same-family row restores onto the first available row
/// (prompts are blocked); that is an automatic switch and is saved, so the second cold resume (which finds the row, so
/// is not blocked) keeps the cap instead of applying a saved 1M.
#[test]
#[serial_test::serial]
fn r143_a_blocked_restore_onto_a_fallback_row_is_saved_automatic() {
    run_with_agent(R143_BLOCKED_TEST, |agent, fx| async move {
        let (sid, agent_type) = r127_new_session(&agent, &fx).await;
        r132_add_row(&agent, R143_GONE, &agent_type);
        crate::agent::handlers::model_switch::apply(
            &agent,
            acp::SetSessionModelRequest::new(sid.clone(), acp::ModelId::new(R143_GONE)),
            crate::agent::handlers::model_switch::SwitchEffort::Preserve,
            crate::agent::handlers::model_switch::SwitchContextWindow::Set(std::num::NonZeroU64::new(R127_MILLION)),
            crate::agent::handlers::model_switch::ConfigNotice::Skip,
            None,
        )
        .await
        .expect("the switch");
        let info = agent.resident_handle(&sid).expect("resident").info.clone();
        agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.expect("close");
        drop(agent);
        let saved = r138_summary(&info);
        assert!(!saved.auto_window && !saved.model_pinned, "precondition: no automatic switch, no pin");
        let mut seen: Vec<(&str, u64)> = Vec::new();
        let mut limits = Vec::new();
        for step in ["resume", "resume 2"] {
            // A new process: `fuigo-build-r143-gone` left the catalog; the only selectable row is not a `fuigo-build` row (another family).
            let agent = initialized_agent().await;
            agent.models_manager.mark_real_catalog();
            agent.models_manager.apply_config(r138_config(&agent, &[R132_ROW], &agent_type, Some(&[R132_ROW])));
            let call = agent.load_session(acp::LoadSessionRequest::new(sid.clone(), fx.cwd.clone()));
            tokio::time::timeout(WAIT, call).await.expect("load timed out").expect("cold load");
            assert_eq!(r127_sampling(&agent, &sid).await.model, R132_ROW, "the load restored onto the row");
            let limit = r138_limit(&agent, &sid).await;
            assert!(limit < R127_MILLION, "precondition: the pair's known limit ({limit}) is below the row's 1M");
            limits.push(limit);
            seen.push((step, r127_window(&agent, &sid).await));
            agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.expect("close");
            drop(agent);
        }
        let limit = limits.first().copied().expect("a limit");
        assert_eq!(seen, vec![("resume", limit), ("resume 2", limit)], "a blocked restore is capped like an automatic switch");
        assert!(r138_summary(&info).auto_window, "the fallback is saved as an automatic switch");
    });
}
#[test]
#[serial_test::serial]
fn missing_profile_stays_toolless_on_cold_resume() {
    let test = "agent::mvp_agent::tests::u36_launch_policy_tests::missing_profile_stays_toolless_on_cold_resume";
    run_with_agent(test, |agent, fx| async move {
        let mut ids = Vec::new();
        for profile in [
            json!("missing-r324"),
            json!({"name": "fuigo-build-plan", "description": "Empty", "injectDefaultTools": false, "toolConfig": {"tools": []}}),
        ] {
            let created = agent
                .new_session(acp::NewSessionRequest::new(fx.cwd.clone()).meta(meta(json!({"agentProfile": profile}))))
                .await
                .expect("new session");
            let sid = created.session_id;
            assert!(agent.resident_handle(&sid).unwrap().agent_tools.is_empty());
            agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.expect("close");
            ids.push(sid);
        }
        drop(agent);

        let agent = initialized_agent().await;
        for sid in ids {
            agent.resume_session(acp::ResumeSessionRequest::new(sid.clone(), fx.cwd.clone())).await.expect("cold resume");
            let handle = agent.resident_handle(&sid).unwrap();
            assert!(handle.agent_tools.is_empty(), "resumed with {}", handle.agent_name);
        }
    });
}

async fn closed_inline_session(agent: &super::MvpAgentHandle, fx: &Fixture, read: bool) -> (acp::SessionId, crate::session::info::Info) {
    let profile = if read {
        json!({"name":"fuigo-build-plan", "description":"Read only", "tools":["Read"]})
    } else {
        json!({"name":"fuigo-build-plan", "description":"Empty", "injectDefaultTools":false, "toolConfig":{"tools":[]}})
    };
    let sid = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone()).meta(meta(json!({"agentProfile":profile}))))
        .await.expect("create").session_id;
    let handle = agent.resident_handle(&sid).unwrap();
    if read {
        assert_eq!(&*handle.agent_tools, &["read_file"]);
    } else {
        assert!(handle.agent_tools.is_empty());
    }
    let info = handle.info.clone();
    drop(handle);
    agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.expect("close");
    (sid, info)
}

#[test]
#[serial_test::serial]
fn r330_read_resume() {
    run_with_agent("agent::mvp_agent::tests::u36_launch_policy_tests::r330_read_resume", |agent, fx| async move {
        let (sid, _) = closed_inline_session(&agent, &fx, true).await;
        let agent = initialized_agent().await;
        agent.resume_session(acp::ResumeSessionRequest::new(sid.clone(), fx.cwd)).await.expect("resume");
        assert_eq!(&*agent.resident_handle(&sid).unwrap().agent_tools, &["read_file"]);
    });
}

#[test]
#[serial_test::serial]
fn r330_read_fork() {
    run_with_agent("agent::mvp_agent::tests::u36_launch_policy_tests::r330_read_fork", |agent, fx| async move {
        let (sid, info) = closed_inline_session(&agent, &fx, true).await;
        let request = crate::session::fork::ForkSessionRequest {
            source_session_id: sid.0.to_string(),
            source_cwd: info.cwd.clone(),
            new_cwd: info.cwd.clone(),
            ..Default::default()
        };
        let child = acp::SessionId::new(crate::session::fork::fork_session(request, "r330", None).await.expect("fork").new_session_id);
        let agent = initialized_agent().await;
        agent.load_session(acp::LoadSessionRequest::new(child.clone(), fx.cwd)).await.expect("load fork");
        assert_eq!(&*agent.resident_handle(&child).unwrap().agent_tools, &["read_file"]);
    });
}

async fn empty_stock_attach(agent: super::MvpAgentHandle, fx: Fixture, leader: bool) {
    let (sid, _) = closed_inline_session(&agent, &fx, false).await;
    let agent = initialized_agent_with_leader(leader).await;
    let mut request = json!({"agentProfile":"fuigo-build-plan","session_tool_policy":{"stock":{"denied":[]}}});
    if leader {
        request[crate::leader::protocol::LEADER_CONNECTION_ID_KEY] = json!(7);
        request["fuigo/leaderClientId"] = json!("pager");
    }
    agent.load_session(acp::LoadSessionRequest::new(sid.clone(), fx.cwd).meta(meta(request))).await.expect("attach");
    assert!(agent.resident_handle(&sid).unwrap().agent_tools.is_empty());
}

#[test]
#[serial_test::serial]
fn r330_stock_load() {
    run_with_agent("agent::mvp_agent::tests::u36_launch_policy_tests::r330_stock_load", |agent, fx| empty_stock_attach(agent, fx, false));
}

#[test]
#[serial_test::serial]
fn r330_leader_attach() {
    run_with_agent("agent::mvp_agent::tests::u36_launch_policy_tests::r330_leader_attach", |agent, fx| empty_stock_attach(agent, fx, true));
}

#[test]
#[serial_test::serial]
#[allow(clippy::disallowed_methods, reason = "temporary worktree source")]
fn r330_worktree_fork() {
    run_with_agent("agent::mvp_agent::tests::u36_launch_policy_tests::r330_worktree_fork", |agent, fx| async move {
        crate::test_support::ensure_hermetic_git_on_path();
        fuigo_test_utils::git::init_git_repo(&fx.cwd);
        std::fs::write(fx.cwd.join("file.txt"), "x").unwrap();
        fuigo_test_utils::git::git_commit_all(&fx.cwd, "init");
        let (sid, info) = closed_inline_session(&agent, &fx, true).await;
        let params = json!({"sessionId":sid, "sourceCwd":info.cwd, "restoreCode":false});
        let raw = serde_json::value::to_raw_value(&params).unwrap();
        let response = agent.ext_method(acp::ExtRequest::new("fuigo/git/worktree/resume_session".to_owned(), Arc::from(raw))).await.unwrap();
        let body: serde_json::Value = serde_json::from_str(response.0.get()).unwrap();
        let result = &body["result"];
        let id = acp::SessionId::new(result["sessionId"].as_str().unwrap().to_owned());
        let cwd = std::path::PathBuf::from(result["effectiveCwd"].as_str().unwrap());
        let fresh = initialized_agent().await;
        fresh.load_session(acp::LoadSessionRequest::new(id.clone(), cwd)).await.unwrap();
        assert_eq!(&*fresh.resident_handle(&id).unwrap().agent_tools, &["read_file"]);
    });
}

#[test]
#[serial_test::serial]
fn r330_reconnect_and_foreign_attach() {
    run_with_agent("agent::mvp_agent::tests::u36_launch_policy_tests::r330_reconnect_and_foreign_attach", |agent, fx| async move {
        let (sid, _) = closed_inline_session(&agent, &fx, true).await;
        for foreign in [false, true] {
            let agent = initialized_agent_with_leader(foreign).await;
            let mut args = json!({"cursor":"0", "yoloMode":false, "autoMode":false});
            if foreign {
                args[crate::leader::protocol::LEADER_CONNECTION_ID_KEY] = json!(8);
                args[crate::leader::protocol::LEADER_FOREIGN_DRIVER_KEY] = json!(true);
                args["agentProfile"] = json!("fuigo-build-plan");
            }
            for _ in 0..2 {
                agent.load_session(acp::LoadSessionRequest::new(sid.clone(), fx.cwd.clone()).meta(meta(args.clone()))).await.unwrap();
                assert_eq!(&*agent.resident_handle(&sid).unwrap().agent_tools, &["read_file"]);
            }
            let close = agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await;
            assert_eq!(close.is_err(), foreign, "only the driver can close");
        }
    });
}

#[test]
#[serial_test::serial]
fn r330_reused_id() {
    run_with_agent("agent::mvp_agent::tests::u36_launch_policy_tests::r330_reused_id", |agent, fx| async move {
        let (sid, _) = closed_inline_session(&agent, &fx, true).await;
        let fresh = initialized_agent().await;
        let created = fresh.new_session(acp::NewSessionRequest::new(fx.cwd).meta(meta(json!({
            "sessionId":sid, "agentProfile":"fuigo-build-plan"
        })))).await.unwrap();
        assert_eq!(created.session_id, sid);
        assert_eq!(&*fresh.resident_handle(&sid).unwrap().agent_tools, &["read_file"]);
    });
}

#[test]
#[serial_test::serial]
#[allow(clippy::disallowed_methods, reason = "rewrite closed test summaries")]
fn r330_legacy_and_interrupted() {
    run_with_agent("agent::mvp_agent::tests::u36_launch_policy_tests::r330_legacy_and_interrupted", |agent, fx| async move {
        let (sid, info) = closed_inline_session(&agent, &fx, true).await;
        let path = crate::session::persistence::session_dir(&info).join("summary.json");
        let mut summary = serde_json::to_value(r138_summary(&info)).unwrap();
        for (name, policy, empty) in [
            ("retired-inline-profile", None, false),
            ("empty:fuigo-build-plan", None, false),
            ("fuigo-build-plan", Some(json!("pending")), true),
            ("fuigo-build-plan", Some(json!({"restricted":{}})), true),
        ] {
            summary["agent_name"] = json!(name);
            summary.as_object_mut().unwrap().remove("session_tool_policy");
            if let Some(policy) = policy {
                summary["session_tool_policy"] = policy;
            }
            std::fs::write(&path, serde_json::to_vec(&summary).unwrap()).unwrap();
            for _ in 0..2 {
                let fresh = initialized_agent().await;
                fresh.resume_session(acp::ResumeSessionRequest::new(sid.clone(), fx.cwd.clone())
                    .meta(meta(json!({"agentProfile":"fuigo-build-plan"})))).await.unwrap();
                assert_eq!(fresh.resident_handle(&sid).unwrap().agent_tools.is_empty(), empty, "{name}");
                fresh.close_session(acp::CloseSessionRequest::new(sid.clone())).await.unwrap();
            }
        }
    });
}

#[test]
#[serial_test::serial]
#[allow(clippy::disallowed_methods, reason = "rewrite closed test summary")]
fn r330_legacy_codex_harness() {
    run_with_agent("agent::mvp_agent::tests::u36_launch_policy_tests::r330_legacy_codex_harness", |agent, fx| async move {
        let (sid, _) = r127_new_session(&agent, &fx).await;
        // A pre-turn model switch could otherwise repair the wrong harness after spawn.
        r127_turn(&agent, &sid).await;
        let info = agent.resident_handle(&sid).unwrap().info.clone();
        agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.unwrap();
        let mut summary = r138_summary(&info);
        summary.session_tool_policy = crate::session::tool_policy::ToolPolicy::Legacy;
        summary.agent_name = Some("fuigo-build-plan".into());
        summary.current_model_id = acp::ModelId::new("codex-r330");
        let path = crate::session::persistence::session_dir(&info).join("summary.json");
        std::fs::write(path, serde_json::to_vec(&summary).unwrap()).unwrap();
        let fresh = initialized_agent().await;
        r132_add_row(&fresh, "codex-r330", "codex");
        fresh.resume_session(acp::ResumeSessionRequest::new(sid.clone(), fx.cwd)).await.unwrap();
        assert_eq!(fresh.resident_handle(&sid).unwrap().agent_name, "codex");
    });
}

#[test]
#[serial_test::serial]
#[allow(clippy::disallowed_methods, reason = "temporary user profile")]
fn r330_custom_codex_profile() {
    run_with_agent("agent::mvp_agent::tests::u36_launch_policy_tests::r330_custom_codex_profile", |agent, fx| async move {
        let dir = fuigo_config::user_fuigo_home().unwrap().join("agents");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("custom-r330.md");
        let profile = "---\nname: custom-r330\ndescription: custom\ninjectDefaultTools: false\ntoolConfig:\n  tools:\n    - id: Codex:read_file\n---\n";
        std::fs::write(&path, profile).unwrap();
        let sid = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone()).meta(meta(json!({"agentProfile":"custom-r330"})))).await.unwrap().session_id;
        let info = agent.resident_handle(&sid).unwrap().info.clone();
        agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.unwrap();
        let saved = serde_json::to_value(r138_summary(&info)).unwrap();
        assert_eq!(saved["session_tool_policy"]["restricted"]["grant"]["declared_ids"], json!(["Codex:read_file"]));
        for change in ["same", "pager", "widen", "missing"] {
            match change {
                "widen" => std::fs::write(&path, profile.replace("\n---\n", "\n    - id: Codex:apply_patch\n---\n")).unwrap(),
                "missing" => std::fs::remove_file(&path).unwrap(),
                _ => {}
            }
            let fresh = initialized_agent().await;
            let mut request = acp::ResumeSessionRequest::new(sid.clone(), fx.cwd.clone());
            if change == "pager" {
                request = request.meta(meta(json!({"agentProfile":"fuigo-build-plan"})));
            }
            fresh.resume_session(request).await.unwrap();
            let handle = fresh.resident_handle(&sid).unwrap();
            if change == "missing" {
                assert!(handle.agent_tools.is_empty());
            } else {
                assert_eq!(handle.agent_name, "custom-r330");
                assert_eq!(&*handle.agent_tools, &["read_file"]);
            }
            drop(handle);
            fresh.close_session(acp::CloseSessionRequest::new(sid.clone())).await.unwrap();
        }
    });
}

#[test]
#[serial_test::serial]
fn r330_disabled_bash_survives_resume() {
    run_with_agent("agent::mvp_agent::tests::u36_launch_policy_tests::r330_disabled_bash_survives_resume", |agent, fx| async move {
        agent.cfg.borrow_mut().toolset.disabled = vec!["run_terminal_cmd".into()];
        let sid = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone())).await.unwrap().session_id;
        let bash = |a: &super::MvpAgentHandle, id: &acp::SessionId| a.resident_handle(id).unwrap().agent_tools.iter().any(|name| name == "run_terminal_command");
        assert!(!bash(&agent, &sid));
        agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.unwrap();
        let fresh = initialized_agent().await;
        let control = fresh.new_session(acp::NewSessionRequest::new(fx.cwd.clone())).await.unwrap();
        assert!(bash(&fresh, &control.session_id));
        fresh.resume_session(acp::ResumeSessionRequest::new(sid.clone(), fx.cwd)).await.unwrap();
        assert!(!bash(&fresh, &sid));
    });
}

#[test]
#[serial_test::serial]
fn r330_strict_switch_then_cold_resume() {
    run_with_agent("agent::mvp_agent::tests::u36_launch_policy_tests::r330_strict_switch_then_cold_resume", |agent, fx| async move {
        for restricted in [false, true] {
            let profile = if restricted {
                json!({"name":"fuigo-build-plan", "description":"Read only", "tools":["Read"]})
            } else {
                json!("fuigo-build-plan")
            };
            let sid = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone()).meta(meta(json!({"agentProfile":profile})))).await.unwrap().session_id;
            r132_add_row(&agent, "codex-r330", "codex");
            r114_pick(&agent, &sid, &acp::ModelId::new("codex-r330")).await.unwrap();
            let check = |a: &super::MvpAgentHandle| {
                let handle = a.resident_handle(&sid).unwrap();
                if restricted {
                    assert_eq!(handle.agent_name, "fuigo-build-plan");
                    assert_eq!(&*handle.agent_tools, &["read_file"]);
                } else {
                    assert_eq!(handle.agent_name, "codex");
                    for id in ["read_file", "apply_patch", "list_dir"] {
                        assert!(handle.agent_tools.iter().any(|n| n == id), "{id}");
                    }
                }
            };
            check(&agent);
            let info = agent.resident_handle(&sid).unwrap().info.clone();
            agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.unwrap();
            let fresh = initialized_agent().await;
            r132_add_row(&fresh, "codex-r330", "codex");
            fresh.resume_session(acp::ResumeSessionRequest::new(sid.clone(), fx.cwd.clone())
                .meta(meta(json!({"agentProfile":"fuigo-build-plan"})))).await.unwrap();
            check(&fresh);
            assert_eq!(serde_json::to_value(r138_summary(&info)).unwrap()["session_tool_policy"].get("stock").is_some(), !restricted);
        }
    });
}

#[test]
#[serial_test::serial]
fn r331_client_profile_on_restore() {
    run_with_agent("agent::mvp_agent::tests::u36_launch_policy_tests::r331_client_profile_on_restore", |agent, fx| async move {
        let (inline, _) = closed_inline_session(&agent, &fx, true).await;
        agent.cfg.borrow_mut().toolset.disabled = vec!["grep".into()];
        let stock = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone())).await.unwrap().session_id;
        agent.close_session(acp::CloseSessionRequest::new(stock.clone())).await.unwrap();
        let fresh = initialized_agent().await;
        r132_add_row(&fresh, "model-r331", "fuigo-build-plan");
        let profile = |tools| meta(json!({"agentProfile":{
            "name":"resent", "description":"Resent profile", "model":"model-r331", "tools":tools
        }}));
        fresh.load_session(acp::LoadSessionRequest::new(stock.clone(), fx.cwd.clone())
            .meta(profile(json!(["Read", "Grep"])))).await.unwrap();
        fresh.resume_session(acp::ResumeSessionRequest::new(inline.clone(), fx.cwd)
            .meta(profile(json!(["Read", "Bash"])))).await.unwrap();
        for sid in [stock, inline] {
            let handle = fresh.resident_handle(&sid).unwrap();
            assert_eq!(handle.agent_name, "resent");
            assert_eq!(&*handle.agent_tools, &["read_file"]);
            assert_eq!(r127_sampling(&fresh, &sid).await.model, "model-r331");
        }
    });
}

#[test]
#[serial_test::serial]
fn r331_restricted_no_subagents_on_resume() {
    run_with_agent("agent::mvp_agent::tests::u36_launch_policy_tests::r331_restricted_no_subagents_on_resume", |agent, fx| async move {
        let profile = json!({
            "name":"custom-r331", "description":"Custom", "injectDefaultTools":false,
            "toolConfig":{"tools":[
                {"id":"Codex:read_file"}, {"id":"FuigoBuild:task"},
                {"id":"FuigoBuild:get_task_output"}, {"id":"FuigoBuild:kill_task"}
            ]}
        });
        let sid = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone())
            .meta(meta(json!({"agentProfile":profile})))).await.unwrap().session_id;
        let handle = agent.resident_handle(&sid).unwrap();
        assert!(handle.agent_tools.iter().any(|name| name == "task" || name == "spawn_subagent"));
        let info = handle.info.clone();
        drop(handle);
        agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.unwrap();
        assert!(r138_summary(&info).session_tool_policy.grant().unwrap().allows("FuigoBuild:task"));
        let fresh = initialized_agent().await;
        fresh.resume_session(acp::ResumeSessionRequest::new(sid.clone(), fx.cwd)
            .meta(meta(json!({"agentProfile":"fuigo-build-plan-no-subagents"})))).await.unwrap();
        let handle = fresh.resident_handle(&sid).unwrap();
        assert_eq!(handle.agent_name, "custom-r331");
        assert_eq!(&*handle.agent_tools, &["read_file"]);
    });
}

#[test]
#[serial_test::serial]
fn r331_no_subagents_after_switch() {
    run_with_agent("agent::mvp_agent::tests::u36_launch_policy_tests::r331_no_subagents_after_switch", |agent, fx| async move {
        let sid = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone())
            .meta(meta(json!({"agentProfile":"fuigo-build-plan-no-subagents"})))).await.unwrap().session_id;
        r132_add_row(&agent, "codex-r331", "codex");
        r114_pick(&agent, &sid, &acp::ModelId::new("codex-r331")).await.unwrap();
        agent.close_session(acp::CloseSessionRequest::new(sid.clone())).await.unwrap();
        let fresh = initialized_agent().await;
        r132_add_row(&fresh, "codex-r331", "codex");
        fresh.resume_session(acp::ResumeSessionRequest::new(sid.clone(), fx.cwd)).await.unwrap();
        let handle = fresh.resident_handle(&sid).unwrap();
        assert_eq!(handle.agent_name, "codex");
        assert!(handle.agent_tools.iter().any(|n| n == "apply_patch"));
        assert!(!handle.agent_tools.iter().any(|n| n == "spawn_subagent"));
    });
}

#[test]
#[serial_test::serial]
fn r331_retry_after_auth_required() {
    run_with_agent("agent::mvp_agent::tests::u36_launch_policy_tests::r331_retry_after_auth_required", |agent, fx| async move {
        let id = uuid::Uuid::now_v7().to_string();
        let request = || acp::NewSessionRequest::new(fx.cwd.clone()).meta(meta(json!({"sessionId":id})));
        let method = agent.auth_method_id.swap(None);
        assert_eq!(agent.new_session(request()).await.unwrap_err().code, acp::Error::auth_required().code);
        agent.auth_method_id.store(method);
        let sid = agent.new_session(request()).await.unwrap().session_id;
        assert_eq!(sid.0.as_ref(), id);
        assert!(agent.resident_handle(&sid).unwrap().agent_tools.iter().any(|n| n == "read_file"));
    });
}

#[cfg(unix)]
#[test]
#[serial_test::serial]
fn r336_untrust_stops_the_other_resident_sessions_pid() {
    check_sibling_untrust("agent::mvp_agent::tests::u36_launch_policy_tests::r336_untrust_stops_the_other_resident_sessions_pid", false);
}

#[cfg(unix)]
#[test]
#[serial_test::serial]
fn r339_untrust_preserves_the_siblings_plugin_dirs_pid() {
    check_sibling_untrust("agent::mvp_agent::tests::u36_launch_policy_tests::r339_untrust_preserves_the_siblings_plugin_dirs_pid", true);
}

#[cfg(unix)]
#[allow(clippy::disallowed_methods, reason = "temporary project and plugin MCP fixtures")]
fn check_sibling_untrust(test: &str, with_plugin: bool) {
    run_with_agent(test, |agent, fx| async move {
        let _sim = EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
        let _flag = EnvGuard::unset("FUIGO_FOLDER_TRUST");
        let script = fx.cwd.join("server.sh");
        let marker = fx.cwd.join("starts");
        std::fs::write(&script, r#"echo $$ >> "$1"
while IFS= read -r line; do
  id=${line#*\"id\":}; id=${id%%[,\}]*}
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"f","version":"0"}}}\n' "$id";;
    *'"method":"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[]}}\n' "$id";;
  esac
done"#).unwrap();
        std::fs::create_dir_all(fx.cwd.join(".fuigo")).unwrap();
        std::fs::write(fx.cwd.join(".fuigo/config.toml"),
            format!("[mcp_servers.project]\ncommand = \"/bin/sh\"\nargs = {}\n", json!([script, marker]))).unwrap();
        assert!(fuigo_workspace::folder_trust::grant_folder_trust(&fx.cwd).dismisses_gate());
        let plugin = fx.cwd.join("private-plugin");
        let plugin_marker = plugin.join("starts");
        if with_plugin {
            std::fs::create_dir(&plugin).unwrap();
            std::fs::write(plugin.join("plugin.json"), json!({
                "name": "private-plugin",
                "mcpServers": {"private": {"command": "/bin/sh", "args": [script, plugin_marker]}}
            }).to_string()).unwrap();
        }
        let open = async |load_plugin: bool| {
            let mut request = acp::NewSessionRequest::new(fx.cwd.clone());
            if load_plugin {
                request = request.meta(meta(json!({"pluginDirs": [plugin]})));
            }
            let sid = agent.new_session(request).await.unwrap().session_id;
            let handle = agent.resident_handle(&sid).unwrap();
            let pool = tokio::time::timeout(Duration::from_secs(15), async {
                let mut reloaded = false;
                loop {
                    if let Some(pool) = handle.snapshot_mcp_pool().await
                        && pool.get_client("project").is_some() {
                        if !load_plugin || pool.get_client("private").is_some() {
                            break pool;
                        }
                        if !reloaded && handle.get_mcp_status().await.is_resolved {
                            handle.cmd_tx.send(crate::session::SessionCommand::ReloadPlugins { registry: None }).unwrap();
                            reloaded = true;
                        }
                    }
                    tokio::task::yield_now().await;
                }
            }).await.expect("expected servers never connected");
            (sid, pool)
        };
        let (first, _) = open(false).await;
        let (second, held) = open(with_plugin).await;
        let starts = std::fs::read_to_string(marker).unwrap();
        assert_eq!(starts.lines().count(), 2);
        let pid = starts.lines().nth(1).unwrap();
        let alive = |pid: &str| std::process::Command::new("kill").args(["-0", pid])
            .stderr(std::process::Stdio::null()).status().unwrap().success();
        assert!(alive(pid));
        let plugin_starts = with_plugin.then(|| std::fs::read_to_string(&plugin_marker).unwrap());
        if let Some(starts) = &plugin_starts {
            assert!(alive(starts.trim()));
        }
        let outcome = agent.execute_hooks_action(&first, fuigo_hooks_plugins_types::HooksAction::Untrust).await.unwrap();
        assert!(matches!(outcome.status, fuigo_hooks_plugins_types::OutcomeStatus::Success));
        tokio::time::timeout(Duration::from_secs(5), async {
            while alive(pid) {
                tokio::task::yield_now().await;
            }
        }).await.expect("the sibling's PID survived untrust");
        let pool = agent.resident_handle(&second).unwrap().snapshot_mcp_pool().await;
        if let Some(starts) = plugin_starts {
            assert!(alive(starts.trim()), "untrust killed the sibling's pluginDirs PID");
            assert_eq!(std::fs::read_to_string(plugin_marker).unwrap(), starts);
            let pool = pool.expect("sibling lost its plugin server");
            assert!(pool.get_client("project").is_none());
            assert!(Arc::ptr_eq(pool.get_client("private").unwrap(), held.get_client("private").unwrap()));
        } else {
            assert!(pool.is_none());
        }
        assert!(outcome.message.contains("sessions of this Fuigo process"));
        drop(held);
    });
}

fn check_profile_threshold(test: &'static str, profile: &'static str, slug: &'static str, threshold_on_profile: bool, expected: u8) {
    run_with_agent(test, move |agent, fx| async move {
        let _percent = EnvGuard::unset("FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT");
        let _cap = EnvGuard::unset("FUIGO_AUTO_COMPACT_MAX_TOKENS");
        let initial = "model-r368-initial";
        for (model, wire) in [(initial, initial), (profile, slug)] {
            agent.cfg.borrow_mut().config_models.insert(
                model.to_owned(),
                crate::agent::config::ConfigModelOverride {
                    model: Some(wire.to_owned()),
                    context_window: Some(2_000_000),
                    auto_compact_threshold_percent: ((model == profile) == threshold_on_profile).then_some(95),
                    supported_in_api: Some(true),
                    hidden: Some(false),
                    ..Default::default()
                },
            );
        }
        agent.cfg.borrow_mut().models.default = Some(initial.to_owned());
        agent.models_manager.apply_config(agent.cfg.borrow().clone());
        assert_eq!(agent.models_manager.current_model_id().0.as_ref(), initial);
        let sid = agent.new_session(acp::NewSessionRequest::new(fx.cwd).meta(meta(json!({
            "startupHints": {"nonInteractive": false},
            "agentProfile": {"name":"r368", "description":"Profile model", "model":slug, "tools":["Read"]}
        })))).await.unwrap().session_id;
        assert_eq!(r127_sampling(&agent, &sid).await.model, slug);
        let (responds_to, result) = tokio::sync::oneshot::channel();
        agent.resident_handle(&sid).unwrap().cmd_tx
            .send(crate::session::SessionCommand::GetSessionInfo { responds_to }).unwrap();
        let context = result.await.unwrap().context;
        assert_eq!(context.total, 2_000_000);
        assert_eq!(context.auto_compact_threshold_percent, expected);
    });
}

#[test]
#[serial_test::serial]
fn r368_profile_model_decides_the_compaction_threshold() {
    check_profile_threshold(
        "agent::mvp_agent::tests::u36_launch_policy_tests::r368_profile_model_decides_the_compaction_threshold",
        "model-r368-profile", "model-r368-profile", false, 20,
    );
}

#[test]
#[serial_test::serial]
fn r381_profile_routing_slug_uses_catalog_threshold() {
    check_profile_threshold(
        "agent::mvp_agent::tests::u36_launch_policy_tests::r381_profile_routing_slug_uses_catalog_threshold",
        "model-r381-profile", "model-r381-route", true, 95,
    );
}
