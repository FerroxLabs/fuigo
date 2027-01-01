//! F2-SHARE lane C through the real session code: two top-level sessions with `share = true` on one host use one
//! stdio child (`fuigo-mcp/tests/fixtures/share_stdio.py`); without the opt-in, the pool or an account each session
//! starts its own; a revoked, disabled or untrusted server takes no new call from a session that holds it; a crash
//! retires the generation, fails the calls in flight once and both sessions reserve again without a replay.
//! Every test runs in its own process: it sets the process cwd, the home and the trust overrides.

use super::support::*;
use super::*;
use crate::auth::{AuthManager, AuthMode, FuigoAuth, FuigoComConfig};
use crate::util::config::mcp_approvals as ap;
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

const SERVER: &str = "fx";
const TOOL: &str = "fx__echo";

struct Host {
    _home: fuigo_test_support::FuigoHome,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
    cwd: std::path::PathBuf,
    root: std::path::PathBuf,
    config: std::path::PathBuf,
}

/// A trusted folder as process cwd and one approved user server; `share` is the line added to its table.
fn host(share: &str) -> Host {
    let home = fuigo_test_support::FuigoHome::new();
    let cwd_dir = tempfile::tempdir().unwrap();
    let root_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().canonicalize().unwrap();
    let root = root_dir.path().canonicalize().unwrap();
    git2::Repository::init(&cwd).unwrap();
    crate::agent::folder_trust::record_for_test(&cwd, true);
    std::env::set_current_dir(&cwd).unwrap();
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../fuigo-mcp/tests/fixtures/share_stdio.py"
    );
    let config = home.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[mcp_servers.{SERVER}]\ncommand = '/usr/bin/python3'\nargs = ['-I', '-S', '{script}', '{}']\n{share}\n",
            root.display()
        ),
    )
    .unwrap();
    let held = crate::session::mcp_admission::admit_for_session("share-test", configs(&cwd));
    for definition in &held.held {
        ap::approve_mcp_definition(&definition.key, &definition.digest).unwrap();
    }
    Host {
        _home: home,
        _dirs: (cwd_dir, root_dir),
        cwd,
        root,
        config,
    }
}

fn configs(cwd: &std::path::Path) -> Vec<acp::McpServer> {
    crate::util::config::load_mcp_servers(cwd, &fuigo_tools::types::compat::CompatConfig::default())
}

fn signed_in(host: &Host) -> Arc<AuthManager> {
    let am = Arc::new(AuthManager::new(
        &host.root.join("auth"),
        FuigoComConfig::default(),
    ));
    am.hot_swap(FuigoAuth {
        key: "synthetic-key".into(),
        auth_mode: AuthMode::Oidc,
        user_id: "synthetic-user".into(),
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    am
}

/// A top-level session in `host.cwd` with the host's pool (if any) and an account (if `auth`); MCP init started.
async fn session(
    host: &Host,
    pool: Option<&fuigo_mcp::share_pool::SharePool>,
    auth: bool,
) -> Arc<SessionActor> {
    session_with(host, pool, auth, |_| ()).await
}

/// [`session`] with `setup` applied to the actor before MCP init (a permission manager, for example).
async fn session_with(
    host: &Host,
    pool: Option<&fuigo_mcp::share_pool::SharePool>,
    auth: bool,
    setup: impl FnOnce(&mut SessionActor),
) -> Arc<SessionActor> {
    let actor = session_start(host, pool, auth, setup).await;
    wait_for("the session lists the fixture's tools", || async {
        actor
            .mcp_state
            .lock()
            .await
            .listed_tools
            .contains_key(SERVER)
    })
    .await;
    actor
}

async fn wait_for<F, Fut>(what: &str, mut ready: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::time::timeout(Duration::from_secs(20), async {
        while !ready().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting: {what}"));
}

fn trace(host: &Host) -> Vec<serde_json::Value> {
    std::fs::read_to_string(host.root.join("trace.jsonl"))
        .unwrap_or_default()
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n')) // the child may be writing the last one
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn count(host: &Host, key: &str, value: &str) -> usize {
    trace(host).iter().filter(|row| row[key] == value).count()
}

async fn call(actor: &SessionActor, label: &str) -> Result<String, String> {
    actor
        .tool_bridge_handle()
        .call(TOOL, serde_json::json!({ "label": label }), label)
        .await
        .map(|result| format!("{result:?}"))
        .map_err(|error| error.to_string())
}

async fn shared(actor: &SessionActor) -> bool {
    let st = actor.mcp_state.lock().await;
    st.shared_lease(SERVER).is_some() && st.owned_clients.get(SERVER).is_none()
}

async fn generation(actor: &SessionActor) -> Option<u64> {
    let st = actor.mcp_state.lock().await;
    let changes = st.shared_lease(SERVER)?.changes();
    let generation = changes.borrow().generation;
    Some(generation)
}

async fn status(actor: &SessionActor) -> crate::extensions::mcp::McpStatusSnapshot {
    let bridge = actor.agent.borrow().tool_bridge().clone();
    crate::extensions::mcp::build_mcp_status(&actor.mcp_state, &bridge, None).await
}

/// The fixture server is listed ready with its tool, and the share text `/mcps` shows for it.
async fn listed(actor: &SessionActor) -> (bool, Option<String>) {
    let status = status(actor).await;
    let ready = status.clients.iter().any(|client| {
        client.name == SERVER
            && client.status == crate::extensions::mcp::McpSessionStatus::Ready
            && client.tools.iter().any(|tool| tool.name == "echo")
    });
    (ready, status.share_notes.get(SERVER).cloned())
}

fn run(body: impl std::future::Future<Output = ()>) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(tokio::task::LocalSet::new().run_until(body));
}

/// Design 7 cases 3 and 6 (one child, one initialize, private-equivalent tools and replies per caller).
#[test]
fn two_opted_in_sessions_share_one_child_and_each_gets_its_own_reply() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        let b = session(&host, Some(&pool), true).await;
        assert!(
            shared(&a).await && shared(&b).await,
            "both sessions hold a lease"
        );
        assert_eq!(
            count(&host, "event", "start"),
            1,
            "one child for both sessions"
        );
        assert_eq!(count(&host, "method", "initialize"), 1, "one handshake");
        let reply_a = call(&a, "alpha-label").await.unwrap();
        let reply_b = call(&b, "beta-label").await.unwrap();
        assert!(reply_a.contains("alpha-label") && !reply_a.contains("beta-label"));
        assert!(reply_b.contains("beta-label") && !reply_b.contains("alpha-label"));
        assert_eq!(count(&host, "event", "effect"), 2, "each call ran once");
        assert_eq!(count(&host, "event", "start"), 1, "no extra start");
        drop((a, b));
        share.close().await;
    });
}

/// Without `share = true` nothing reaches the pool: each session starts its own child as today.
#[test]
fn without_the_opt_in_each_session_starts_its_own_child() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        let b = session(&host, Some(&pool), true).await;
        assert!(!shared(&a).await && !shared(&b).await);
        assert!(
            call(&a, "alpha-label")
                .await
                .unwrap()
                .contains("alpha-label")
        );
        assert!(call(&b, "beta-label").await.unwrap().contains("beta-label"));
        // The second session may list from the private tool cache and start its child on first use, as today.
        assert_eq!(count(&host, "event", "start"), 2);
        let (ready, note) = listed(&a).await;
        assert!(ready, "the private server is listed as today");
        assert_eq!(note, None, "no share text without the opt-in");
        assert!(status(&b).await.share_notes.is_empty());
        drop((a, b));
        share.close().await;
    });
}

/// A host without a pool and a session without an account run the opted-in server privately.
#[test]
fn without_a_pool_or_an_account_an_opted_in_server_runs_privately() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let no_pool = session(&host, None, true).await;
        let no_account = session(&host, Some(&pool), false).await;
        assert!(!shared(&no_pool).await && !shared(&no_account).await);
        assert!(
            call(&no_pool, "alpha-label")
                .await
                .unwrap()
                .contains("alpha-label")
        );
        assert!(
            call(&no_account, "beta-label")
                .await
                .unwrap()
                .contains("beta-label")
        );
        assert_eq!(count(&host, "event", "start"), 2, "each runs its own child");
        drop((no_pool, no_account));
        share.close().await;
    });
}

/// Slice 4: `/mcps` lists a pooled server as ready with its tools and says it is shared; an opted-in server that runs
/// privately says why. The wire field is left out for a server without a share text.
#[test]
fn status_lists_the_shared_server_and_says_why_an_opted_in_one_is_private() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        assert!(shared(&a).await);
        assert_eq!(
            listed(&a).await,
            (true, Some(super::mcp_share::SHARED_IN_AGENT.to_string())),
            "a pooled server is listed ready with its tools"
        );
        let no_account = session(&host, Some(&pool), false).await;
        assert_eq!(
            listed(&no_account).await,
            (true, Some("Private — Unknown account".to_string()))
        );
        let no_pool = session(&host, None, true).await;
        // A second private session may list from the tool cache and start its child on first use, as today.
        assert!(call(&no_pool, "start-private").await.is_ok());
        assert_eq!(
            listed(&no_pool).await,
            (true, Some(super::mcp_share::PRIVATE_NO_POOL.to_string()))
        );
        let wire = |share: Option<String>| {
            serde_json::to_value(crate::extensions::mcp::McpServerSessionState {
                enabled: true,
                deferred: false,
                status: None,
                tools: Vec::new(),
                auth_required: false,
                setup_required: false,
                blocked_reason: None,
                unavailable_reason: None,
                share,
            })
            .unwrap()
        };
        assert_eq!(wire(None), serde_json::json!({ "enabled": true }));
        assert_eq!(
            wire(Some("Shared on this host".into()))["share"],
            "Shared on this host"
        );
        drop((a, no_account, no_pool));
        share.close().await;
    });
}

/// An opted-in server that cannot be shared tells the user so in one line, once, and keeps working privately; a shared
/// one says nothing.
#[test]
fn an_opted_in_server_that_runs_privately_says_so_once() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let notices = |actor: &SessionActor| -> Vec<String> {
            actor
                .mcp_merge
                .told
                .borrow()
                .iter()
                .filter(|notice| notice.contains("runs privately"))
                .cloned()
                .collect()
        };
        let a = session(&host, Some(&pool), true).await;
        assert!(shared(&a).await);
        assert!(notices(&a).is_empty(), "a shared server says nothing");
        let no_account = session(&host, Some(&pool), false).await;
        let told = notices(&no_account);
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].contains(SERVER) && told[0].contains("Unknown account"));
        let no_pool = session(&host, None, true).await;
        let told = notices(&no_pool);
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].contains("sharing is not available here"));
        assert!(call(&no_account, "still-works").await.is_ok());
        drop((a, no_account, no_pool));
        share.close().await;
    });
}

/// A disabled server or a withdrawn approval refuses every new call from a session that already holds the server;
/// nothing reaches the child. Restoring it lets calls through again (a live check, not a latch). `/untrust` leaves the
/// user's own server running, as it does a private one.
#[test]
fn a_revocation_refuses_new_calls_from_a_session_that_holds_the_server() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        let b = session(&host, Some(&pool), true).await;
        assert!(shared(&a).await && shared(&b).await);
        call(&a, "before").await.unwrap();
        let effects = count(&host, "event", "effect");

        // `/untrust` leaves the user's own server running, shared as private.
        crate::agent::folder_trust::record_for_test(&host.cwd, false);
        assert!(call(&a, "untrusted").await.unwrap().contains("untrusted"));
        crate::agent::folder_trust::record_for_test(&host.cwd, true);
        call(&a, "trusted-again").await.unwrap();

        let text = std::fs::read_to_string(&host.config).unwrap();
        std::fs::write(&host.config, format!("{text}enabled = false\n")).unwrap();
        let refused = call(&a, "disabled").await.unwrap_err();
        assert!(refused.starts_with("MCP call was not sent: "), "{refused}");
        assert!(refused.contains("disabled"), "{refused}");
        std::fs::write(&host.config, &text).unwrap();
        call(&b, "enabled-again").await.unwrap();

        std::fs::remove_file(ap::store_path()).unwrap();
        let refused = call(&b, "revoked").await.unwrap_err();
        assert!(refused.starts_with("MCP call was not sent: "), "{refused}");
        assert!(refused.contains("revoked"), "{refused}");

        assert_eq!(
            count(&host, "event", "effect"),
            effects + 3,
            "only the allowed calls ran"
        );
        for label in ["disabled", "revoked"] {
            assert_eq!(count(&host, "label", label), 0, "{label} reached the child");
        }
        assert!(
            shared(&a).await && shared(&b).await,
            "the refusal itself drops nothing"
        );
        drop((a, b));
        share.close().await;
    });
}

/// Crash gate: the child dies after one recorded effect while A and B are mid-call. Both calls fail once and are never
/// sent again; both sessions reserve a fresh generation (one new child), relist and make fresh calls.
#[test]
fn a_crash_fails_both_calls_once_and_both_sessions_reserve_again() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        let b = session(&host, Some(&pool), true).await;
        let first = generation(&a).await.unwrap();
        assert_eq!(generation(&b).await, Some(first));

        // B waits for a reply that never comes; A's call makes the child exit after its effect.
        let pending = tokio::task::spawn_local({
            let b = Arc::clone(&b);
            async move { call(&b, "wait").await }
        });
        wait_for("B's call reached the child", || async {
            count(&host, "label", "wait") == 1
        })
        .await;
        std::fs::write(host.root.join("exit-after-effect"), "").unwrap();
        assert!(call(&a, "crash").await.is_err(), "A's call fails");
        let b_result = tokio::time::timeout(Duration::from_secs(20), pending)
            .await
            .expect("B's call ends with the generation")
            .unwrap();
        assert!(b_result.is_err(), "B's call fails: {b_result:?}");
        std::fs::remove_file(host.root.join("exit-after-effect")).unwrap();

        for actor in [&a, &b] {
            wait_for("a fresh generation with listed tools", || async {
                generation(actor).await.is_some_and(|g| g != first)
                    && actor
                        .mcp_state
                        .lock()
                        .await
                        .listed_tools
                        .contains_key(SERVER)
            })
            .await;
        }
        assert_eq!(
            generation(&a).await,
            generation(&b).await,
            "both joined one fresh generation"
        );
        assert_eq!(count(&host, "event", "start"), 2, "one replacement child");
        assert!(call(&a, "after-a").await.unwrap().contains("after-a"));
        assert!(call(&b, "after-b").await.unwrap().contains("after-b"));
        for label in ["wait", "crash", "after-a", "after-b"] {
            assert_eq!(
                count(&host, "label", label),
                1,
                "{label} was sent exactly once"
            );
        }
        drop((a, b));
        share.close().await;
    });
}

/// A session that ends gives up its membership: the other keeps calling the same child, and the child sees EOF once
/// the last session is gone.
#[test]
fn the_last_session_to_end_lets_the_child_exit() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        let b = session(&host, Some(&pool), true).await;
        drop(a);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            call(&b, "after-a-ended")
                .await
                .unwrap()
                .contains("after-a-ended")
        );
        assert_eq!(count(&host, "event", "eof"), 0);
        drop(b);
        wait_for("the child sees EOF", || async {
            count(&host, "event", "eof") == 1
        })
        .await;
        assert_eq!(count(&host, "event", "start"), 1);
        share.close().await;
    });
}

/// A subagent of `pool`'s parent in another folder, without a pool or an account of its own.
async fn subagent(
    host: &Host,
    pool: &crate::session::mcp_servers::SharedMcpPool,
) -> Arc<SessionActor> {
    let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
    let (persistence_tx, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    std::mem::forget((gateway_rx, persistence_rx));
    let mut actor = create_test_actor(0, 100_000, 85, gateway_tx, persistence_tx).await;
    let elsewhere = host.root.join("child-folder");
    std::fs::create_dir_all(&elsewhere).unwrap();
    actor.session_info.cwd = elsewhere.to_string_lossy().into_owned();
    actor.startup_hints.is_subagent = true;
    let actor = Arc::new_cyclic(|me| {
        actor.me = me.clone();
        actor
    });
    actor.mcp_state.lock().await.import_shared_clients(pool);
    actor.ensure_mcp_tools_initialized().await;
    wait_for("the subagent lists the inherited tools", || async {
        actor
            .mcp_state
            .lock()
            .await
            .listed_tools
            .contains_key(SERVER)
    })
    .await;
    actor
}

/// Design 2 and design 7 case 2: a subagent in another folder calls the parent's shared child with no launch, key or
/// consent of its own, follows the parent's replacement, honours the inheritance filter and its own configured name,
/// and loses the server together with the parent.
#[test]
fn a_subagent_uses_the_parents_shared_child_and_loses_it_with_the_parent() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let parent = session(&host, Some(&pool), true).await;
        let first = generation(&parent).await.unwrap();
        let snapshot = crate::session::mcp_servers::SharedMcpPool::snapshot(&parent.mcp_state)
            .await
            .expect("the parent's pooled server is inheritable");
        let mut filtered = snapshot.clone();
        filtered.retain_clients(|name| name != SERVER);
        assert!(filtered.is_empty(), "an inheritance filter drops it");
        let mut own = crate::session::mcp_servers::McpState::new(configs(&host.cwd));
        own.import_shared_clients(&snapshot);
        assert!(
            own.inherited_lease_names().is_empty(),
            "a child's own server of that name wins"
        );

        let child = subagent(&host, &snapshot).await;
        assert!(
            call(&child, "child-label")
                .await
                .unwrap()
                .contains("child-label")
        );
        assert_eq!(
            count(&host, "event", "start"),
            1,
            "the child used the parent's process"
        );
        assert_eq!(count(&host, "method", "initialize"), 1);
        assert_eq!(
            listed(&child).await,
            (
                true,
                Some(crate::extensions::mcp::SHARED_FROM_PARENT.to_string())
            ),
            "the child's status lists the inherited server"
        );

        std::fs::write(host.root.join("exit-after-effect"), "").unwrap();
        assert!(call(&parent, "crash").await.is_err());
        std::fs::remove_file(host.root.join("exit-after-effect")).unwrap();
        wait_for("the parent's fresh generation", || async {
            generation(&parent).await.is_some_and(|g| g != first)
                && parent
                    .mcp_state
                    .lock()
                    .await
                    .listed_tools
                    .contains_key(SERVER)
        })
        .await;
        assert!(
            call(&child, "after-replacement")
                .await
                .unwrap()
                .contains("after-replacement")
        );
        assert_eq!(
            count(&host, "event", "start"),
            2,
            "no launch of the child's own"
        );

        drop(parent);
        wait_for("the released child sees EOF", || async {
            count(&host, "event", "eof") == 1
        })
        .await;
        assert!(
            call(&child, "after-parent").await.is_err(),
            "the parent's release ends the child's access"
        );
        assert_eq!(count(&host, "label", "after-parent"), 0);
        for label in ["child-label", "crash", "after-replacement"] {
            assert_eq!(
                count(&host, "label", label),
                1,
                "{label} was sent exactly once"
            );
        }
        drop(child);
        share.close().await;
    });
}

/// A permission manager for `actor` whose user answers every prompt with the option of kind `answer` and counts the
/// prompts. Each session gets its own: nothing about a decision is shared through the pool.
fn answering_user(
    actor: &mut SessionActor,
    yolo: bool,
    answer: Rc<Cell<acp::PermissionOptionKind>>,
    asked: Rc<Cell<usize>>,
) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
    install_permission_manager(actor, yolo, fuigo_acp_lib::AcpAgentGatewaySender::new(tx));
    tokio::task::spawn_local(async move {
        while let Some(message) = rx.recv().await {
            match message {
                fuigo_acp_lib::AcpClientMessage::RequestPermission(args) => {
                    asked.set(asked.get() + 1);
                    let option = args
                        .request
                        .options
                        .iter()
                        .find(|option| option.kind == answer.get())
                        .map(|option| option.option_id.clone())
                        .expect("the prompt offers the chosen kind");
                    let _ = args
                        .response_tx
                        .send(Ok(acp::RequestPermissionResponse::new(
                            acp::RequestPermissionOutcome::Selected(
                                acp::SelectedPermissionOutcome::new(option),
                            ),
                        )));
                }
                fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                    let _ = args.response_tx.send(Ok(()));
                }
                _ => {}
            }
        }
    });
}

fn echo_call(label: &str) -> ToolCallResponse {
    ToolCallResponse {
        id: label.to_string(),
        kind: "function".to_string(),
        function: crate::sampling::types::ToolCallFunction::new(
            TOOL,
            serde_json::json!({ "label": label }).to_string(),
        ),
    }
}

/// Design 7 case 4 and the safety bar: on one shared child, A's yolo mode, A's one-time approval and A's "always allow"
/// leave B asking for its own decision; B's denial sends nothing to the child, and A's calls still run. Session
/// persistence is off so an "always allow" stays in its session (with persistence on, a remembered grant applies to
/// every session of that folder as today, shared or not).
#[test]
fn one_sessions_decisions_never_count_for_another() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    fuigo_config::disable_session_persistence();
    run(async {
        use acp::PermissionOptionKind as Kind;
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let answer_a = Rc::new(Cell::new(Kind::AllowOnce));
        let answer_b = Rc::new(Cell::new(Kind::RejectOnce));
        let (asked_a, asked_b) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let yolo = session_with(&host, Some(&pool), true, |actor| {
            answering_user(actor, true, answer_a.clone(), Rc::new(Cell::new(0)))
        })
        .await;
        let a = session_with(&host, Some(&pool), true, |actor| {
            answering_user(actor, false, answer_a.clone(), asked_a.clone())
        })
        .await;
        let b = session_with(&host, Some(&pool), true, |actor| {
            answering_user(actor, false, answer_b.clone(), asked_b.clone())
        })
        .await;
        assert!(shared(&yolo).await && shared(&a).await && shared(&b).await);
        assert_eq!(count(&host, "event", "start"), 1, "one child for all three");
        let allowed = |result: Result<PreparedToolCall, ToolLoop>| result.is_ok();
        let denied = |result: Result<PreparedToolCall, ToolLoop>| {
            matches!(result, Err(ToolLoop::PermissionReject { .. }))
        };

        // A session in yolo mode runs without a prompt; B, on the same child, is still asked and its denial holds.
        assert!(allowed(prepare_call(&yolo, echo_call("yolo-1")).await));
        assert!(denied(prepare_call(&b, echo_call("b-after-yolo")).await));
        assert_eq!(
            asked_b.get(),
            1,
            "B was asked although another session is in yolo mode"
        );

        // A's one-time approval is A's alone.
        assert!(allowed(prepare_call(&a, echo_call("a-once")).await));
        assert_eq!(asked_a.get(), 1);
        assert!(denied(prepare_call(&b, echo_call("b-after-once")).await));
        assert_eq!(asked_b.get(), 2, "B was asked although A approved");

        // A's "always allow" covers A's next call only.
        answer_a.set(Kind::AllowAlways);
        assert!(allowed(prepare_call(&a, echo_call("a-always")).await));
        assert!(allowed(prepare_call(&a, echo_call("a-again")).await));
        assert_eq!(asked_a.get(), 2, "A is not asked again after its own grant");
        assert!(denied(prepare_call(&b, echo_call("b-after-always")).await));
        assert_eq!(asked_b.get(), 3, "B was asked although A always allows");

        // Only allowed calls reach the shared child; a denied one sends nothing.
        assert!(call(&a, "a-always").await.unwrap().contains("a-always"));
        let routed: Vec<String> = trace(&host)
            .iter()
            .filter(|row| row["event"] == "route")
            .map(|row| row["label"].as_str().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(
            routed,
            vec!["a-always".to_string()],
            "B's denied calls sent nothing"
        );

        // B's own approval lets B's call through on the same child.
        answer_b.set(Kind::AllowOnce);
        assert!(allowed(prepare_call(&b, echo_call("b-allowed")).await));
        assert!(call(&b, "b-allowed").await.unwrap().contains("b-allowed"));
        assert_eq!(count(&host, "event", "start"), 1);
        drop((yolo, a, b));
        share.close().await;
    });
}

/// Isolation gate: replies that come back in reverse order and progress notices each reach only the session whose call
/// they belong to, with distinct wire ids on the one shared connection.
#[test]
fn reversed_replies_and_progress_reach_only_the_session_that_asked() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    std::fs::write(host.root.join("progress"), "").unwrap();
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        let b = session(&host, Some(&pool), true).await;
        assert!(shared(&a).await && shared(&b).await);
        let sink = |actor: &SessionActor| {
            let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
            let into = seen.clone();
            let sink: fuigo_mcp::progress::McpProgressSink = Arc::new(move |progress| {
                into.lock().unwrap().push(progress.tool_call_id);
            });
            (seen, sink)
        };
        let (seen_a, sink_a) = sink(&a);
        let (seen_b, sink_b) = sink(&b);
        a.mcp_state.lock().await.set_progress_sink(Some(sink_a));
        b.mcp_state.lock().await.set_progress_sink(Some(sink_b));

        // The fixture holds the reply to "first" until it has answered the next call.
        let held = {
            let a = a.clone();
            tokio::task::spawn_local(async move { call(&a, "first").await })
        };
        wait_for("A's call reached the child", || async {
            trace(&host).iter().any(|row| row["label"] == "first")
        })
        .await;
        let reply_b = call(&b, "b-progress").await.unwrap();
        let reply_a = held.await.unwrap().unwrap();
        assert!(
            reply_b.contains("b-progress") && !reply_b.contains("first"),
            "{reply_b}"
        );
        assert!(
            reply_a.contains("first") && !reply_a.contains("b-progress"),
            "{reply_a}"
        );
        let reply_a2 = call(&a, "a-progress").await.unwrap();
        assert!(reply_a2.contains("a-progress"));
        let wires: Vec<serde_json::Value> = trace(&host)
            .iter()
            .filter(|row| row["event"] == "route")
            .map(|row| row["wire"].clone())
            .collect();
        assert_eq!(wires.len(), 3);
        assert!(
            wires[0] != wires[1] && wires[1] != wires[2] && wires[0] != wires[2],
            "one wire id per call on the shared connection: {wires:?}"
        );
        wait_for("each session saw its own progress", || async {
            !seen_a.lock().unwrap().is_empty() && !seen_b.lock().unwrap().is_empty()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let seen_a = seen_a.lock().unwrap().clone();
        let seen_b = seen_b.lock().unwrap().clone();
        assert!(
            seen_a.iter().all(|id| id == "a-progress"),
            "A saw {seen_a:?}"
        );
        assert!(
            seen_b.iter().all(|id| id == "b-progress"),
            "B saw {seen_b:?}"
        );
        drop((a, b));
        share.close().await;
    });
}

/// Design 7 case 1: while A's call is held in the child, A's token is refreshed and both sessions' modes change. The
/// call ends with its normal reply and one effect, on the same child and handshake, and the generation is kept.
#[test]
fn a_token_refresh_or_mode_change_during_a_held_call_keeps_the_child() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        use acp::PermissionOptionKind as Kind;
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let answer = Rc::new(Cell::new(Kind::AllowOnce));
        let a = session_with(&host, Some(&pool), true, |actor| {
            answering_user(actor, false, answer.clone(), Rc::new(Cell::new(0)))
        })
        .await;
        let b = session_with(&host, Some(&pool), true, |actor| {
            answering_user(actor, false, answer.clone(), Rc::new(Cell::new(0)))
        })
        .await;
        let before = generation(&a).await;
        assert!(before.is_some() && before == generation(&b).await);
        std::fs::write(host.root.join("hold-reply"), "").unwrap();
        let held = {
            let a = a.clone();
            tokio::task::spawn_local(async move { call(&a, "held-write").await })
        };
        wait_for("the effect ran", || async {
            count(&host, "event", "effect") == 1
        })
        .await;
        a.auth_manager.as_ref().unwrap().hot_swap(FuigoAuth {
            key: "synthetic-key-refreshed".into(),
            auth_mode: AuthMode::Oidc,
            user_id: "synthetic-user".into(),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(2)),
            ..FuigoAuth::test_default()
        });
        a.permissions.set_yolo_mode(true);
        b.permissions.set_auto_mode(true);
        b.permissions.set_yolo_mode(true);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!held.is_finished(), "the call is still held");
        std::fs::remove_file(host.root.join("hold-reply")).unwrap();
        let reply = held.await.unwrap().unwrap();
        assert!(reply.contains("held-write"), "{reply}");
        assert_eq!(count(&host, "event", "effect"), 1, "one effect");
        assert_eq!(count(&host, "event", "start"), 1, "same child");
        assert_eq!(count(&host, "method", "initialize"), 1, "same handshake");
        assert_eq!(generation(&a).await, before, "the generation is kept");
        assert_eq!(generation(&b).await, before);
        assert!(call(&b, "after").await.unwrap().contains("after"));
        assert_eq!(count(&host, "event", "start"), 1);
        drop((a, b));
        share.close().await;
    });
}

/// Design 7 case 5: two agents without a leader each start their own child and say so; one leader starts one child for
/// both pagers' sessions, keeps it while one of them remains and lets it exit after the last.
#[test]
fn separate_agents_start_twice_and_one_leader_starts_once() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let (first, second) = (
            crate::agent::share_host::HostShare::new(),
            crate::agent::share_host::HostShare::new(),
        );
        let a = session(&host, Some(&first.pool()), true).await;
        let b = session(&host, Some(&second.pool()), true).await;
        assert_eq!(count(&host, "event", "start"), 2, "one child per agent");
        for actor in [&a, &b] {
            assert_eq!(
                listed(actor).await,
                (true, Some(super::mcp_share::SHARED_IN_AGENT.to_string()))
            );
        }
        drop((a, b));
        first.close().await;
        second.close().await;
        wait_for("both children see EOF", || async {
            count(&host, "event", "eof") == 2
        })
        .await;

        let leader = crate::agent::share_host::HostShare::new();
        let pool = leader.pool();
        let host_wide = |actor: &mut SessionActor| actor.tool_context.share_host_wide = true;
        let a = session_with(&host, Some(&pool), true, host_wide).await;
        let b = session_with(&host, Some(&pool), true, host_wide).await;
        assert_eq!(
            count(&host, "event", "start"),
            3,
            "one child for the leader"
        );
        assert_eq!(
            listed(&b).await,
            (true, Some(super::mcp_share::SHARED_ON_HOST.to_string()))
        );
        drop(a);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(call(&b, "after-a").await.unwrap().contains("after-a"));
        assert_eq!(count(&host, "event", "eof"), 2, "the child outlives A");
        drop(b);
        wait_for("the leader's child sees EOF", || async {
            count(&host, "event", "eof") == 3
        })
        .await;
        assert_eq!(count(&host, "event", "start"), 3);
        leader.close().await;
    });
}

/// Isolation gate, cancel: A's call is cancelled (twice) while B's call is answered on the same child. The child gets
/// one cancel, for A's wire id only; B's call and a later one of B's are answered normally.
#[test]
fn a_cancel_reaches_the_child_for_the_cancelled_call_only() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        let b = session(&host, Some(&pool), true).await;
        assert!(shared(&a).await && shared(&b).await);
        let waiting = {
            let a = a.clone();
            tokio::task::spawn_local(async move { call(&a, "wait").await })
        };
        let wire_of = |label: &str| {
            trace(&host)
                .iter()
                .find(|row| row["event"] == "route" && row["label"] == label)
                .map(|row| row["wire"].clone())
        };
        wait_for("A's call reached the child", || async {
            wire_of("wait").is_some()
        })
        .await;
        assert!(call(&b, "b-during").await.unwrap().contains("b-during"));
        waiting.abort();
        waiting.abort();
        assert!(waiting.await.unwrap_err().is_cancelled());
        wait_for("the child got a cancel", || async {
            count(&host, "event", "cancel") >= 1
        })
        .await;
        assert!(call(&b, "b-after").await.unwrap().contains("b-after"));
        let cancels: Vec<serde_json::Value> = trace(&host)
            .iter()
            .filter(|row| row["event"] == "cancel")
            .map(|row| row["wire"].clone())
            .collect();
        assert_eq!(
            cancels,
            vec![wire_of("wait").unwrap()],
            "one cancel, for A's call"
        );
        assert_ne!(wire_of("wait"), wire_of("b-during"));
        assert_eq!(count(&host, "event", "start"), 1);
        drop((a, b));
        share.close().await;
    });
}

/// [`session_with`] without waiting for the server's tools: MCP init started and a reservation, if any, made.
async fn session_start(
    host: &Host,
    pool: Option<&fuigo_mcp::share_pool::SharePool>,
    auth: bool,
    setup: impl FnOnce(&mut SessionActor),
) -> Arc<SessionActor> {
    let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
    let (persistence_tx, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    std::mem::forget((gateway_rx, persistence_rx));
    let mut actor = create_test_actor(0, 100_000, 85, gateway_tx, persistence_tx).await;
    actor.session_info.cwd = host.cwd.to_string_lossy().into_owned();
    setup(&mut actor);
    actor.tool_context.share_pool = pool.cloned();
    actor.auth_manager = auth.then(|| signed_in(host));
    let actor = Arc::new_cyclic(|me| {
        actor.me = me.clone();
        actor
    });
    {
        let mut st = actor.mcp_state.lock().await;
        st.configs = configs(&host.cwd);
        assert!(
            st.configs
                .iter()
                .any(|c| crate::session::mcp_servers::mcp_server_name(c) == SERVER),
            "the fixture server is configured"
        );
    }
    actor.ensure_mcp_tools_initialized().await;
    actor
}

async fn lists(actor: &SessionActor) -> bool {
    actor
        .mcp_state
        .lock()
        .await
        .listed_tools
        .contains_key(SERVER)
}

/// A rebuild of the agent's harness before the first prompt (agent or model switch) installs a new tool
/// bridge; the shared server's tools come back on it through the lease and a call still runs on the shared child.
#[test]
fn a_rebuilt_harness_keeps_the_shared_tools() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let cwd = host.cwd.clone();
        let a = session_with(&host, Some(&pool), true, |actor| {
            let mut spec =
                Arc::try_unwrap(crate::session::agent_rebuild::test_rebuild_spec_default())
                    .unwrap_or_else(|_| panic!("fresh spec"));
            spec.working_directory = cwd;
            actor.rebuild_spec = Arc::new(spec);
        })
        .await;
        assert!(shared(&a).await);
        let before = Arc::as_ptr(&a.tool_bridge_handle());
        let definition = a.agent.borrow().definition().clone();
        a.handle_rebuild_agent_for_definition(definition)
            .await
            .expect("rebuild before the first prompt");
        assert_ne!(
            Arc::as_ptr(&a.tool_bridge_handle()),
            before,
            "premise: a new bridge"
        );
        assert!(shared(&a).await, "the lease stays");
        assert!(
            call(&a, "after-rebuild")
                .await
                .unwrap()
                .contains("after-rebuild"),
            "the shared tool is on the new bridge"
        );
        assert_eq!(count(&host, "event", "start"), 1, "the same shared child");
        drop(a);
        share.close().await;
    });
}

/// What a private server gives a session, a shared one gives too: its resources (listed and read, by the
/// model's tools and the client's read), its instructions in the tool snapshot, and direct calls from the client and
/// from an `mcp_tool` hook. Each request goes through the gate and a counted call on the shared child.
#[test]
fn a_shared_servers_resources_instructions_and_direct_calls_reach_the_session() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    std::fs::write(host.root.join("resources"), "").unwrap();
    run(async {
        use fuigo_tools::types::resources::McpResourceProvider;
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        assert!(shared(&a).await);
        wait_for("the instructions are in the tool snapshot", || async {
            a.tool_metadata_snapshot
                .lock()
                .unwrap()
                .servers
                .iter()
                .any(|server| {
                    server.name == SERVER
                        && server.description.as_deref() == Some("fixture instructions")
                })
        })
        .await;

        let provider = crate::extensions::mcp::McpStateResourceProvider(a.mcp_state.clone());
        for scope in [None, Some(SERVER.to_string())] {
            let listed = provider.list_resources(scope).await.unwrap();
            assert!(
                listed
                    .iter()
                    .any(|r| r.uri == "fixture://note" && r.server == SERVER),
                "{listed:?}"
            );
        }
        let read = provider
            .read_resource(SERVER.into(), "fixture://note".into())
            .await
            .unwrap();
        assert_eq!(read.uri, "fixture://note");
        let read =
            crate::extensions::mcp::read_mcp_resource(&a.mcp_state, SERVER, "fixture://note")
                .await
                .unwrap();
        assert_eq!(read.contents[0].text.as_deref(), Some("note-text"));

        let direct = crate::extensions::mcp::call_mcp_tool(
            &a.mcp_state,
            SERVER,
            None,
            "echo",
            serde_json::json!({ "label": "direct-call" }),
        )
        .await
        .unwrap();
        assert!(direct.content[0].text.contains("direct-call"));
        let hooked = crate::extensions::mcp::call_mcp_tool_typed(
            &a.mcp_state,
            SERVER,
            None,
            "echo",
            serde_json::json!({ "label": "hook-call" }),
        )
        .await
        .unwrap();
        assert!(hooked.content[0].text.contains("hook-call"));

        let text = std::fs::read_to_string(&host.config).unwrap();
        std::fs::write(&host.config, format!("{text}enabled = false\n")).unwrap();
        assert!(
            crate::extensions::mcp::call_mcp_tool(
                &a.mcp_state,
                SERVER,
                None,
                "echo",
                serde_json::json!({ "label": "disabled-direct" }),
            )
            .await
            .is_err(),
            "the gate refuses a direct call"
        );
        assert!(
            crate::extensions::mcp::read_mcp_resource(&a.mcp_state, SERVER, "fixture://note")
                .await
                .is_err()
        );
        std::fs::write(&host.config, &text).unwrap();

        assert_eq!(count(&host, "label", "disabled-direct"), 0);
        for label in ["direct-call", "hook-call"] {
            assert_eq!(count(&host, "label", label), 1, "{label} was sent once");
        }
        assert_eq!(count(&host, "method", "resources/read"), 2);
        assert_eq!(count(&host, "event", "start"), 1, "all on the shared child");
        drop(a);
        share.close().await;
    });
}

/// The descriptor mirror refresh for `actor` into `root`, as an external harness's refresh runs it (this build passes no
/// root, so only a test reaches it).
async fn mirror(actor: &SessionActor, root: &std::path::Path) {
    super::mcp_snapshot::refresh_mcp_snapshot_and_schedule_reminder_with(
        actor.tool_bridge_handle(),
        actor.mcp_state.clone(),
        actor.managed_mcp_handle.clone(),
        actor.tool_metadata_snapshot.clone(),
        actor.mcp_reminder_dirty.clone(),
        true,
        &Default::default(),
        Some(root.to_path_buf()),
    )
    .await;
}

/// REVIEW-2 item 5: the on-disk descriptor mirror covers a shared server as it does a private one, listed within a
/// gated call of the session's: a disabled server sends nothing for it.
#[test]
fn the_descriptor_mirror_covers_a_shared_server_through_its_gate() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        assert!(shared(&a).await);
        let root = host.root.join("mcps");
        let dir = crate::session::mcp_descriptors::server_descriptor_dir(&root, SERVER);
        let lists = count(&host, "method", "tools/list");
        mirror(&a, &root).await;
        let written: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("no descriptors for the shared server: {e}"))
            .collect();
        assert!(!written.is_empty());
        assert_eq!(count(&host, "method", "tools/list"), lists + 1);

        std::fs::remove_dir_all(&dir).unwrap();
        let text = std::fs::read_to_string(&host.config).unwrap();
        std::fs::write(&host.config, format!("{text}enabled = false\n")).unwrap();
        mirror(&a, &root).await;
        assert!(!dir.exists(), "a disabled server is not listed");
        assert_eq!(count(&host, "method", "tools/list"), lists + 1);
        std::fs::write(&host.config, &text).unwrap();
        drop(a);
        share.close().await;
    });
}

/// The session thread's stack is 8 MB and the turn awaits MCP init inline on its tool path (`prepare_tool_call` ->
/// `wait_for_mcp_initialized`); a pooled request held inline there doubled every turn frame above it and overflowed
/// the stack in a hook agent's turn (session 8). Bound: r51/main's sizes (26 248 and 24 608 bytes in a debug build).
#[test]
fn the_share_path_does_not_grow_the_futures_the_turn_awaits_inline() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        const BOUND: usize = 32 * 1024;
        let init = std::mem::size_of_val(&a.ensure_mcp_tools_initialized());
        assert!(init < BOUND, "ensure_mcp_tools_initialized is {init} bytes");
        let rebuilt = std::mem::size_of_val(&a.re_register_mcp_tools_on_rebuilt_bridge());
        assert!(
            rebuilt < BOUND,
            "re_register_mcp_tools_on_rebuilt_bridge is {rebuilt} bytes"
        );
        drop(a);
        share.close().await;
    });
}

/// A subagent whose only inherited server is pooled waits for its listing before its first request, as it
/// does for an inherited private one.
#[test]
fn a_subagent_waits_for_its_inherited_shared_tools_before_its_first_request() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let parent = session(&host, Some(&pool), true).await;
        let snapshot = crate::session::mcp_servers::SharedMcpPool::snapshot(&parent.mcp_state)
            .await
            .expect("the parent's pooled server is inheritable");
        let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
        let (persistence_tx, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
        std::mem::forget((gateway_rx, persistence_rx));
        let mut child = create_test_actor(0, 100_000, 85, gateway_tx, persistence_tx).await;
        child.session_info.cwd = host.cwd.to_string_lossy().into_owned();
        child.startup_hints.is_subagent = true;
        let child = Arc::new_cyclic(|me| {
            child.me = me.clone();
            child
        });
        child
            .mcp_state
            .lock()
            .await
            .import_shared_clients(&snapshot);
        // The child's listing waits in the shared child until released; its init runs as the startup task does.
        let hold = host.root.join("hold-tools-list");
        std::fs::write(&hold, "").unwrap();
        let init = {
            let child = child.clone();
            tokio::task::spawn_local(async move { child.ensure_mcp_tools_initialized().await })
        };
        tokio::task::spawn_local({
            let hold = hold.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(500)).await;
                std::fs::remove_file(hold).unwrap();
            }
        });
        tokio::task::yield_now().await;
        child.await_inherited_mcp_registration().await;
        assert!(
            lists(&child).await,
            "the first request carries the inherited shared tools"
        );
        init.await.unwrap();
        assert!(
            call(&child, "child-first")
                .await
                .unwrap()
                .contains("child-first")
        );
        drop((child, parent));
        share.close().await;
    });
}

/// REVIEW-2 item 4: a subagent with a server of its own (here one still held for approval) lists the servers it
/// inherited through the parent's pooled membership after its own; its first request still waits for that listing.
#[test]
fn a_subagent_with_its_own_server_waits_for_its_inherited_shared_tools() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let parent = session(&host, Some(&pool), true).await;
        let snapshot = crate::session::mcp_servers::SharedMcpPool::snapshot(&parent.mcp_state)
            .await
            .expect("the parent's pooled server is inheritable");
        // The child's own definition, read as the config gives it; it is not approved, so it never starts.
        let text = std::fs::read_to_string(&host.config).unwrap();
        std::fs::write(
            &host.config,
            format!("{text}[mcp_servers.own]\ncommand = '/nonexistent/own-fixture'\n"),
        )
        .unwrap();
        let own: Vec<acp::McpServer> = configs(&host.cwd)
            .into_iter()
            .filter(|c| crate::session::mcp_servers::mcp_server_name(c) == "own")
            .collect();
        std::fs::write(&host.config, &text).unwrap();
        assert_eq!(own.len(), 1);
        let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
        let (persistence_tx, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
        std::mem::forget((gateway_rx, persistence_rx));
        let mut child = create_test_actor(0, 100_000, 85, gateway_tx, persistence_tx).await;
        child.session_info.cwd = host.cwd.to_string_lossy().into_owned();
        child.startup_hints.is_subagent = true;
        let child = Arc::new_cyclic(|me| {
            child.me = me.clone();
            child
        });
        {
            let mut st = child.mcp_state.lock().await;
            st.update_configs(own);
            st.import_shared_clients(&snapshot);
            assert!(!st.configs.is_empty(), "the child has a server of its own");
        }
        let hold = host.root.join("hold-tools-list");
        std::fs::write(&hold, "").unwrap();
        let init = {
            let child = child.clone();
            tokio::task::spawn_local(async move { child.ensure_mcp_tools_initialized().await })
        };
        tokio::task::spawn_local({
            let hold = hold.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(500)).await;
                std::fs::remove_file(hold).unwrap();
            }
        });
        tokio::task::yield_now().await;
        child.await_inherited_mcp_registration().await;
        assert!(
            lists(&child).await,
            "the first request carries the inherited shared tools"
        );
        init.await.unwrap();
        assert!(
            call(&child, "child-own")
                .await
                .unwrap()
                .contains("child-own")
        );
        assert_eq!(count(&host, "event", "start"), 1);
        drop((child, parent));
        share.close().await;
    });
}

/// Write `file` as the config and reload the session's MCP servers from it, as a config change does. A new definition
/// in it is approved first, so it is part of the session's list.
async fn reload(host: &Host, actor: &SessionActor, file: String) {
    std::fs::write(&host.config, file).unwrap();
    let desired = configs(&host.cwd);
    let held = crate::session::mcp_admission::admit_for_session("share-test", desired.clone());
    for definition in &held.held {
        ap::approve_mcp_definition(&definition.key, &definition.digest).unwrap();
    }
    let turn = actor.mcp_merge.turn.lock().await;
    let changed = actor.swap_mcp_servers(desired, Vec::new(), false).await;
    drop(turn);
    assert!(changed, "the list changed");
    actor.ensure_mcp_tools_initialized().await;
}

/// R-442 (2), BLOCK 1: a config change (another server added, then removed) while the shared server is still in its
/// handshake: the shared tools arrive and no private copy runs beside the lease. After a further change that keeps the
/// shared server, a crash of its child is followed: the session reserves a fresh generation and calls again.
#[test]
fn a_config_change_keeps_following_the_shared_server() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let text = std::fs::read_to_string(&host.config).unwrap();
        // Another server in the file (its command does not exist) changes the session's server list; `fx` is unchanged.
        let other = "[mcp_servers.other]\ncommand = '/nonexistent/other-fixture'\n";

        let hold = host.root.join("hold-initialize");
        std::fs::write(&hold, "").unwrap();
        let a = session_start(&host, Some(&pool), true, |_| ()).await;
        wait_for("the child is in its handshake", || async {
            count(&host, "method", "initialize") == 1
        })
        .await;
        reload(&host, &a, format!("{text}{other}")).await;
        std::fs::remove_file(&hold).unwrap();
        wait_for("the shared tools arrive after the change", || async {
            shared(&a).await && lists(&a).await
        })
        .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(shared(&a).await, "no private copy replaced the lease");
        assert_eq!(
            count(&host, "event", "start"),
            1,
            "no private copy beside the lease"
        );
        assert!(call(&a, "after-join").await.unwrap().contains("after-join"));

        let first = generation(&a).await.unwrap();
        reload(&host, &a, text.clone()).await;
        assert_eq!(
            generation(&a).await,
            Some(first),
            "a kept server keeps its lease"
        );
        std::fs::write(host.root.join("exit-after-effect"), "").unwrap();
        assert!(call(&a, "crash").await.is_err());
        std::fs::remove_file(host.root.join("exit-after-effect")).unwrap();
        wait_for("the crash after the change is followed", || async {
            generation(&a).await.is_some_and(|g| g != first) && lists(&a).await
        })
        .await;
        assert!(
            call(&a, "after-crash")
                .await
                .unwrap()
                .contains("after-crash")
        );
        assert_eq!(count(&host, "event", "start"), 2, "one replacement child");
        for label in ["after-join", "crash", "after-crash"] {
            assert_eq!(count(&host, "label", label), 1, "{label} was sent once");
        }
        drop(a);
        share.close().await;
    });
}

#[test]
fn a_queued_private_relist_cannot_erase_shared_tools() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = false");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let actor = session(&host, Some(&pool), true).await;
        let (tx, mut queued) = tokio::sync::mpsc::unbounded_channel();
        tx.send(actor.mcp_state.lock().await.relist_request(SERVER))
            .unwrap();
        let config = std::fs::read_to_string(&host.config).unwrap();
        reload(
            &host,
            &actor,
            config.replace("share = false", "share = true"),
        )
        .await;
        wait_for("the replacement lease lists its tools", || async {
            shared(&actor).await && lists(&actor).await
        })
        .await;
        actor.relist_mcp_request(queued.recv().await.unwrap()).await;

        assert!(
            call(&actor, "after-queued-list")
                .await
                .unwrap()
                .contains("after-queued-list")
        );
        assert_eq!(count(&host, "event", "start"), 2);
        drop(actor);
        share.close().await;
    });
}

/// REVIEW-2 item 3 (scenario 1b): the lease is published and its first listing is under way when the config changes
/// (another server added). The old init's batch is discarded with its listing; the new init keeps the lease and lists
/// again through it. The shared tools arrive, and the one child is all that ever started.
#[test]
fn a_config_change_after_the_lease_is_published_keeps_the_shared_tools() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let text = std::fs::read_to_string(&host.config).unwrap();
        let other = "[mcp_servers.other]\ncommand = '/nonexistent/other-fixture'\n";
        let hold = host.root.join("hold-tools-list");
        std::fs::write(&hold, "").unwrap();
        let a = session_start(&host, Some(&pool), true, |_| ()).await;
        // The listing runs only after the lease is published in the session's map.
        wait_for("the shared server's first listing is under way", || async {
            count(&host, "method", "tools/list") == 1 && shared(&a).await
        })
        .await;
        reload(&host, &a, format!("{text}{other}")).await;
        std::fs::remove_file(&hold).unwrap();
        wait_for("the shared tools arrive after the change", || async {
            shared(&a).await && lists(&a).await
        })
        .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(shared(&a).await && lists(&a).await, "the tools stay");
        assert_eq!(
            count(&host, "event", "start"),
            1,
            "one child, no private copy"
        );
        assert!(
            call(&a, "after-change")
                .await
                .unwrap()
                .contains("after-change")
        );
        drop(a);
        share.close().await;
    });
}

/// REVIEW-2 item 6: as in item 3, but the child dies during that first listing, so the old init's listing fails after
/// the config kept the lease. The server is not lost until the next change: the current config replaces it with a
/// fresh child and its tools arrive.
#[test]
fn a_failed_listing_of_an_outdated_init_does_not_lose_the_shared_server() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let text = std::fs::read_to_string(&host.config).unwrap();
        let other = "[mcp_servers.other]\ncommand = '/nonexistent/other-fixture'\n";
        let hold = host.root.join("hold-tools-list");
        std::fs::write(&hold, "").unwrap();
        std::fs::write(host.root.join("exit-in-list"), "").unwrap();
        let a = session_start(&host, Some(&pool), true, |_| ()).await;
        wait_for("the shared server's first listing is under way", || async {
            count(&host, "method", "tools/list") == 1 && shared(&a).await
        })
        .await;
        reload(&host, &a, format!("{text}{other}")).await;
        std::fs::remove_file(&hold).unwrap();
        wait_for("the child died in its listing", || async {
            count(&host, "event", "died") == 1
        })
        .await;
        wait_long(
            "the server comes back without another config change",
            || async { lists(&a).await && count(&host, "event", "start") == 2 },
        )
        .await;
        assert!(call(&a, "after-loss").await.unwrap().contains("after-loss"));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(count(&host, "event", "start"), 2, "one replacement child");
        assert_eq!(count(&host, "label", "after-loss"), 1);
        drop(a);
        share.close().await;
    });
}

/// REVIEW-2 item 7: a watch and an init can both reserve under one generation; the loser's private
/// fallback then runs while the session already holds the server through the winner's lease. That fallback takes the
/// lease's listing and starts no private copy; a restart (`respawn_stdio`) beside the lease spawns nothing either.
#[test]
fn a_private_start_beside_a_held_lease_spawns_nothing_and_keeps_the_tools() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        assert!(shared(&a).await);
        let id = a
            .mcp_state
            .lock()
            .await
            .server_id(SERVER)
            .expect("configured");

        let (tools, _) = a
            .start_shared_privately(SERVER, id)
            .await
            .expect("the loser of the race takes the lease's listing");
        assert!(tools.iter().any(|tool| tool.name == "echo"), "{tools:?}");
        assert!(a.respawn_stdio(SERVER, None).await.is_err());
        assert_eq!(
            count(&host, "event", "start"),
            1,
            "no private child was spawned beside the lease"
        );
        assert!(shared(&a).await && lists(&a).await);
        assert!(call(&a, "after-race").await.unwrap().contains("after-race"));
        drop(a);
        share.close().await;
    });
}

fn wire_of(host: &Host, label: &str) -> Option<serde_json::Value> {
    trace(host)
        .iter()
        .find(|row| row["event"] == "route" && row["label"] == label)
        .map(|row| row["wire"].clone())
}

/// R-442 (3) and the isolation gate, timeout: the config says `tool_timeout_sec = 2`; B's client gave the server 30 s
/// in its own `_meta` (one definition, so one child). A's call runs into A's timeout and fails once with one cancel for
/// its call; B's call on the same child goes on under B's own timeout; nothing is sent twice and the generation stays.
#[test]
fn each_session_keeps_its_own_tool_timeout_on_a_shared_child() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true\ntool_timeout_sec = 2");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        let b = session_with(&host, Some(&pool), true, |actor| {
            actor.mcp_state.try_lock().unwrap().meta_config_map.insert(
                SERVER.into(),
                crate::session::mcp_servers::McpServerMetaConfig {
                    tool_timeout_ms: Some(30_000),
                    ..Default::default()
                },
            );
        })
        .await;
        let first = generation(&a).await.unwrap();
        assert_eq!(generation(&b).await, Some(first), "one shared child");
        let spawn_call = |actor: &Arc<SessionActor>, label: &'static str| {
            let actor = actor.clone();
            tokio::task::spawn_local(async move { call(&actor, label).await })
        };
        let wait_a = spawn_call(&a, "wait");
        // The fixture holds B's `first` until it answers another call.
        let wait_b = spawn_call(&b, "first");
        wait_for("both calls reached the child", || async {
            wire_of(&host, "wait").is_some() && wire_of(&host, "first").is_some()
        })
        .await;
        let refused = tokio::time::timeout(Duration::from_secs(15), wait_a)
            .await
            .expect("A's own tool timeout ends A's call")
            .unwrap()
            .unwrap_err();
        assert!(refused.contains("timed out"), "{refused}");
        wait_for("the child got A's cancel", || async {
            count(&host, "event", "cancel") >= 1
        })
        .await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!wait_b.is_finished(), "B's call runs under B's own timeout");
        assert!(call(&b, "b-after").await.unwrap().contains("b-after"));
        let cancels: Vec<serde_json::Value> = trace(&host)
            .iter()
            .filter(|row| row["event"] == "cancel")
            .map(|row| row["wire"].clone())
            .collect();
        assert_eq!(
            cancels,
            vec![wire_of(&host, "wait").unwrap()],
            "one cancel, for A's call"
        );
        let b_reply = tokio::time::timeout(Duration::from_secs(10), wait_b)
            .await
            .expect("B's call is answered after the next reply")
            .unwrap()
            .unwrap();
        assert!(b_reply.contains("first"), "{b_reply}");
        for label in ["wait", "first", "b-after"] {
            assert_eq!(count(&host, "label", label), 1, "{label} was sent once");
        }
        assert_eq!(count(&host, "event", "start"), 1);
        assert_eq!(generation(&a).await, Some(first), "the generation stays");
        drop((a, b));
        share.close().await;
    });
}

/// B's client gave the server 2 s in its own `_meta`; A started the child under the config's default.
async fn two_second_session(
    host: &Host,
    pool: &fuigo_mcp::share_pool::SharePool,
) -> Arc<SessionActor> {
    session_with(host, Some(pool), true, |actor| {
        actor.mcp_state.try_lock().unwrap().meta_config_map.insert(
            SERVER.into(),
            crate::session::mcp_servers::McpServerMetaConfig {
                tool_timeout_ms: Some(2_000),
                ..Default::default()
            },
        );
    })
    .await
}

/// `request` ends (in error) well inside the bound, as B's own 2 s timeout ends it; the starter's default would not.
async fn ends_on_own_timeout<T: std::fmt::Debug>(
    what: &str,
    request: impl std::future::Future<Output = Result<T, String>>,
) {
    let ended = tokio::time::timeout(Duration::from_secs(15), request)
        .await
        .unwrap_or_else(|_| panic!("{what} still runs on the starter's timeout"));
    assert!(ended.is_err(), "{what}: {ended:?}");
}

/// REVIEW-2 item 1: every path outside the model's tool call uses the calling session's own timeout on a shared child:
/// B's direct call, hook call and resource read, and the model and direct calls of B's subagent (its parent's settings),
/// all end on B's 2 s while the child (started by A under the default) never answers them.
#[test]
fn direct_hook_resource_and_subagent_calls_use_the_callers_own_timeout() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    std::fs::write(host.root.join("resources"), "").unwrap();
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        let b = two_second_session(&host, &pool).await;
        assert_eq!(
            generation(&b).await,
            generation(&a).await,
            "one shared child"
        );
        let wait = || serde_json::json!({ "label": "wait" });

        ends_on_own_timeout(
            "B's direct call",
            crate::extensions::mcp::call_mcp_tool(&b.mcp_state, SERVER, None, "echo", wait()),
        )
        .await;
        ends_on_own_timeout("B's hook call", async {
            crate::extensions::mcp::call_mcp_tool_typed(&b.mcp_state, SERVER, None, "echo", wait())
                .await
                .map_err(|e| e.to_string())
        })
        .await;

        let snapshot = crate::session::mcp_servers::SharedMcpPool::snapshot(&b.mcp_state)
            .await
            .unwrap();
        let child = subagent(&host, &snapshot).await;
        ends_on_own_timeout("the subagent's model call", call(&child, "wait")).await;
        ends_on_own_timeout(
            "the subagent's direct call",
            crate::extensions::mcp::call_mcp_tool(&child.mcp_state, SERVER, None, "echo", wait()),
        )
        .await;

        // The child holds the read (and everything after it) until the hold goes.
        let hold = host.root.join("hold-resources");
        std::fs::write(&hold, "").unwrap();
        ends_on_own_timeout(
            "B's resource read",
            crate::extensions::mcp::read_mcp_resource(&b.mcp_state, SERVER, "fixture://note"),
        )
        .await;
        std::fs::remove_file(&hold).unwrap();

        assert_eq!(count(&host, "label", "wait"), 4, "each call was sent once");
        assert_eq!(count(&host, "event", "start"), 1);
        assert!(call(&a, "a-after").await.unwrap().contains("a-after"));
        drop((child, a, b));
        share.close().await;
    });
}

/// With `mcp_auto_restart = false` a shared server whose child crashed stays down for the session, as a
/// private one does: no fresh generation, no private copy.
#[test]
fn with_auto_restart_off_a_crashed_shared_server_stays_down() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    let text = std::fs::read_to_string(&host.config).unwrap();
    std::fs::write(
        &host.config,
        format!("[features]\nmcp_auto_restart = false\n\n{text}"),
    )
    .unwrap();
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        assert!(shared(&a).await);
        std::fs::write(host.root.join("exit-after-effect"), "").unwrap();
        assert!(call(&a, "crash").await.is_err());
        std::fs::remove_file(host.root.join("exit-after-effect")).unwrap();
        wait_for("the session let the dead lease go", || async {
            a.mcp_state.lock().await.shared_lease(SERVER).is_none()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        {
            let st = a.mcp_state.lock().await;
            assert!(st.shared_lease(SERVER).is_none() && !st.owned_clients.contains_key(SERVER));
        }
        assert_eq!(count(&host, "event", "start"), 1, "nothing started again");
        assert!(call(&a, "after-crash").await.is_err());
        assert_eq!(count(&host, "label", "after-crash"), 0);
        drop(a);
        share.close().await;
    });
}

/// REVIEW-1 item 9: A's call passes its gate, then waits for the session's MCP lock; meanwhile the user disables the
/// server. The call checks again before anything is sent: it is refused and nothing reaches the child. (The approvals
/// file is a pipe here, so the gate's read holds until the test has taken the lock.)
#[test]
fn a_call_that_waited_after_its_gate_checks_again_before_it_is_sent() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        assert!(call(&a, "before").await.is_ok());
        let store = ap::store_path();
        let approvals = std::fs::read(&store).unwrap();
        std::fs::remove_file(&store).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&store)
                .status()
                .unwrap()
                .success()
        );
        let waiting = {
            let a = a.clone();
            tokio::task::spawn_local(async move { call(&a, "waited").await })
        };
        // The gate reads the pipe now; the test takes the lock before feeding it.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let guard = a.mcp_state.lock().await;
        let feed = {
            let (store, approvals) = (store.clone(), approvals.clone());
            tokio::task::spawn_blocking(move || std::fs::write(store, approvals))
        };
        feed.await.unwrap().unwrap();
        // The gate passed; the call waits for the lock while the user disables the server.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let text = std::fs::read_to_string(&host.config).unwrap();
        std::fs::write(&host.config, format!("{text}enabled = false\n")).unwrap();
        drop(guard);
        let refused = tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .expect("the call ends")
            .unwrap()
            .unwrap_err();
        assert!(refused.contains("disabled"), "{refused}");
        assert_eq!(
            count(&host, "label", "waited"),
            0,
            "nothing reached the child"
        );
        std::fs::remove_file(&store).unwrap();
        std::fs::write(&store, &approvals).unwrap();
        std::fs::write(&host.config, &text).unwrap();
        assert!(call(&a, "after").await.unwrap().contains("after"));
        drop(a);
        share.close().await;
    });
}

/// REVIEW-2 item 2 driver: `request` passes its gate, then waits for `actor`'s MCP lock (held here) while the user
/// disables the server. Returns its refusal. The approvals file is a pipe meanwhile, so the gate's read holds until the
/// test holds the lock; both files are restored afterwards.
async fn disabled_while_it_waits_for_the_lock(
    host: &Host,
    actor: &SessionActor,
    request: impl std::future::Future<Output = Result<(), String>> + 'static,
) -> String {
    let store = ap::store_path();
    let approvals = std::fs::read(&store).unwrap();
    std::fs::remove_file(&store).unwrap();
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&store)
            .status()
            .unwrap()
            .success()
    );
    let waiting = tokio::task::spawn_local(request);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let guard = actor.mcp_state.lock().await;
    let feed = {
        let (store, approvals) = (store.clone(), approvals.clone());
        tokio::task::spawn_blocking(move || std::fs::write(store, approvals))
    };
    feed.await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let text = std::fs::read_to_string(&host.config).unwrap();
    std::fs::write(&host.config, format!("{text}enabled = false\n")).unwrap();
    drop(guard);
    let refused = tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .expect("the request ends")
        .unwrap()
        .expect_err("a request that waited after its gate is refused");
    std::fs::remove_file(&store).unwrap();
    std::fs::write(&store, &approvals).unwrap();
    std::fs::write(&host.config, &text).unwrap();
    refused
}

/// REVIEW-2 item 2: the second gate of item 9 on every path outside the model's tool call. A direct call, a hook call
/// and a resource read of the session, and a direct call of its subagent, each pass the gate, wait for the session lock
/// while the server is disabled, and are refused when they get it; nothing reaches the child.
#[test]
fn direct_hook_resource_and_subagent_calls_check_again_after_waiting_for_the_lock() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    std::fs::write(host.root.join("resources"), "").unwrap();
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        let snapshot = crate::session::mcp_servers::SharedMcpPool::snapshot(&a.mcp_state)
            .await
            .unwrap();
        let child = subagent(&host, &snapshot).await;
        let reads = count(&host, "method", "resources/read");
        let direct = |actor: &SessionActor, label: &'static str| {
            let state = actor.mcp_state.clone();
            async move {
                crate::extensions::mcp::call_mcp_tool(
                    &state,
                    SERVER,
                    None,
                    "echo",
                    serde_json::json!({ "label": label }),
                )
                .await
                .map(drop)
            }
        };
        let hook = {
            let state = a.mcp_state.clone();
            async move {
                crate::extensions::mcp::call_mcp_tool_typed(
                    &state,
                    SERVER,
                    None,
                    "echo",
                    serde_json::json!({ "label": "waited-hook" }),
                )
                .await
                .map(drop)
                .map_err(|e| e.to_string())
            }
        };
        let read = {
            let state = a.mcp_state.clone();
            async move {
                crate::extensions::mcp::read_mcp_resource(&state, SERVER, "fixture://note")
                    .await
                    .map(drop)
            }
        };
        for (what, refused) in [
            (
                "direct",
                disabled_while_it_waits_for_the_lock(&host, &a, direct(&a, "waited-direct")).await,
            ),
            (
                "hook",
                disabled_while_it_waits_for_the_lock(&host, &a, hook).await,
            ),
            (
                "resource",
                disabled_while_it_waits_for_the_lock(&host, &a, read).await,
            ),
            (
                "subagent",
                disabled_while_it_waits_for_the_lock(&host, &child, direct(&child, "waited-child"))
                    .await,
            ),
        ] {
            assert!(refused.contains("disabled"), "{what}: {refused}");
        }
        for label in ["waited-direct", "waited-hook", "waited-child"] {
            assert_eq!(count(&host, "label", label), 0, "{label} reached the child");
        }
        assert_eq!(count(&host, "method", "resources/read"), reads);
        assert!(call(&a, "after").await.unwrap().contains("after"));
        drop((child, a));
        share.close().await;
    });
}

/// [`wait_for`] with a longer bound, for the pool's restart backoff.
async fn wait_long<F, Fut>(what: &str, mut ready: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::time::timeout(Duration::from_secs(90), async {
        while !ready().await {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting: {what}"));
}

/// The session runs the fixture server privately: its own client, no lease.
async fn private(actor: &SessionActor) -> bool {
    let st = actor.mcp_state.lock().await;
    st.shared_lease(SERVER).is_none() && st.owned_clients.contains_key(SERVER)
}

/// The session holds the fixture server in no way: no lease, no client of its own, no tools.
async fn holds_nothing(actor: &SessionActor) -> bool {
    let st = actor.mcp_state.lock().await;
    st.shared_lease(SERVER).is_none()
        && !st.owned_clients.contains_key(SERVER)
        && !st.listed_tools.contains_key(SERVER)
}

/// The tool names the session has listed for the fixture server.
async fn tool_names(actor: &SessionActor) -> Vec<String> {
    actor
        .mcp_state
        .lock()
        .await
        .listed_tools
        .get(SERVER)
        .map(|tools| tools.iter().map(|tool| tool.name.to_string()).collect())
        .unwrap_or_default()
}

/// Two sessions reserve while the child of their generation waits in its handshake; `change` runs while both wait,
/// then the handshake goes on. `round` counts the children started so far, this one included.
async fn join_held(
    host: &Host,
    pool: &fuigo_mcp::share_pool::SharePool,
    round: usize,
    change: impl FnOnce(&SessionActor, &SessionActor),
) -> (Arc<SessionActor>, Arc<SessionActor>) {
    let hold = host.root.join("hold-initialize");
    std::fs::write(&hold, "").unwrap();
    let a = session_start(host, Some(pool), true, |_| ()).await;
    let b = session_start(host, Some(pool), true, |_| ()).await;
    wait_for("the joined child is in its handshake", || async {
        count(host, "method", "initialize") == round
    })
    .await;
    assert_eq!(count(host, "event", "start"), round, "one child for both");
    change(&a, &b);
    std::fs::remove_file(&hold).unwrap();
    (a, b)
}

/// Isolation and crash gates, races with a join: a disable that arrives while two sessions wait for the handshake of
/// the child they reserved publishes nothing, starts nothing privately, sends nothing, and the joined child ends. An
/// `/untrust` or an account switch in the same window leaves the user's own server running for both sessions, as it
/// leaves a private one ((5)).
#[test]
fn a_disable_during_a_join_ends_the_child_and_an_untrust_or_account_switch_does_not() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let text = std::fs::read_to_string(&host.config).unwrap();

        let (a, b) = join_held(&host, &pool, 1, |_, _| {
            std::fs::write(&host.config, format!("{text}enabled = false\n")).unwrap();
        })
        .await;
        wait_for("the joined child sees EOF once disabled", || async {
            count(&host, "event", "eof") == 1
        })
        .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        for actor in [&a, &b] {
            assert!(
                holds_nothing(actor).await,
                "a disabled server is held by nobody"
            );
            assert!(call(actor, "after-disable").await.is_err());
        }
        assert_eq!(
            count(&host, "event", "start"),
            1,
            "nothing started privately"
        );
        assert_eq!(count(&host, "event", "effect"), 0);
        std::fs::write(&host.config, &text).unwrap();
        drop((a, b));

        let (a, b) = join_held(&host, &pool, 2, |a, _| {
            crate::agent::folder_trust::record_for_test(&host.cwd, false);
            a.auth_manager.as_ref().unwrap().hot_swap(FuigoAuth {
                key: "synthetic-key-other".into(),
                auth_mode: AuthMode::Oidc,
                user_id: "synthetic-user-other".into(),
                expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
                ..FuigoAuth::test_default()
            });
        })
        .await;
        for actor in [&a, &b] {
            wait_for("the session shares the joined child", || async {
                shared(actor).await && lists(actor).await
            })
            .await;
        }
        assert!(call(&a, "a-after").await.unwrap().contains("a-after"));
        assert!(call(&b, "b-after").await.unwrap().contains("b-after"));
        assert_eq!(count(&host, "event", "start"), 2, "one child for the round");
        assert_eq!(count(&host, "label", "after-disable"), 0);
        crate::agent::folder_trust::record_for_test(&host.cwd, true);
        drop((a, b));
        share.close().await;
    });
}

/// Isolation gate, tools change during a call: while B's call is in flight, A's call makes the child rename its tool
/// and announce it. B's call completes; both sessions list again; the old name sends nothing and the new one works.
#[test]
fn a_tool_list_change_during_a_call_leaves_no_stale_tool() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        let b = session(&host, Some(&pool), true).await;
        let held = {
            let b = b.clone();
            tokio::task::spawn_local(async move { call(&b, "first").await })
        };
        wait_for("B's call reached the child", || async {
            count(&host, "label", "first") == 1
        })
        .await;
        assert!(
            call(&a, "change-tools")
                .await
                .unwrap()
                .contains("change-tools")
        );
        let reply = tokio::time::timeout(Duration::from_secs(20), held)
            .await
            .expect("B's call completes")
            .unwrap()
            .unwrap();
        assert!(reply.contains("first"), "{reply}");
        for actor in [&a, &b] {
            wait_for("the session listed the renamed tool", || async {
                tool_names(actor).await == ["echo2"]
            })
            .await;
        }
        assert!(call(&b, "stale").await.is_err(), "the old name is gone");
        let fresh = b
            .tool_bridge_handle()
            .call(
                "fx__echo2",
                serde_json::json!({ "label": "fresh" }),
                "fresh",
            )
            .await
            .map(|result| format!("{result:?}"))
            .unwrap();
        assert!(fresh.contains("fresh"), "{fresh}");
        assert_eq!(
            count(&host, "label", "stale"),
            0,
            "nothing sent under the old name"
        );
        for label in ["first", "change-tools", "fresh"] {
            assert_eq!(count(&host, "label", label), 1, "{label} was sent once");
        }
        assert_eq!(count(&host, "event", "start"), 1);
        drop((a, b));
        share.close().await;
    });
}

/// A server that announces new tools while it answers the session's first listing: the session ends up with the new
/// tools, not the listing it was answering when the announcement came.
#[test]
fn a_tool_list_change_announced_during_the_first_listing_is_not_missed() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    std::fs::write(host.root.join("change-in-list"), "").unwrap();
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        wait_for("the session listed the renamed tool", || async {
            tool_names(&a).await == ["echo2"]
        })
        .await;
        drop(a);
        share.close().await;
    });
}

/// A session whose start still waits for another server when its shared server announces new tools: the listing its
/// start installs later must not replace the newer tools.
#[test]
fn a_tool_change_while_the_session_start_waits_for_another_server_is_kept() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        // A second, private server whose handshake holds the next session's start.
        let slow_root = host.root.join("slow");
        std::fs::create_dir(&slow_root).unwrap();
        std::fs::write(slow_root.join("hold-initialize"), "").unwrap();
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fuigo-mcp/tests/fixtures/share_stdio.py"
        );
        let mut config = std::fs::read_to_string(&host.config).unwrap();
        config.push_str(&format!(
            "[mcp_servers.slow]\ncommand = '/usr/bin/python3'\nargs = ['-I', '-S', '{script}', '{}']\n",
            slow_root.display()
        ));
        std::fs::write(&host.config, config).unwrap();
        let held =
            crate::session::mcp_admission::admit_for_session("share-test", configs(&host.cwd));
        for definition in &held.held {
            ap::approve_mcp_definition(&definition.key, &definition.digest).unwrap();
        }
        let listings = count(&host, "method", "tools/list");
        let b = session_start(&host, Some(&pool), true, |_| ()).await;
        wait_for("B listed the shared server", || async {
            count(&host, "method", "tools/list") > listings
        })
        .await;
        assert!(
            call(&a, "change-tools")
                .await
                .unwrap()
                .contains("change-tools")
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        std::fs::remove_file(slow_root.join("hold-initialize")).unwrap();
        wait_for("B's start settled", || async {
            b.mcp_state.lock().await.listed_tools.contains_key("slow")
        })
        .await;
        wait_for("B lists the renamed tool", || async {
            tool_names(&b).await == ["echo2"]
        })
        .await;
        drop((a, b));
        share.close().await;
    });
}

/// Crash gate, a server that keeps dying: each of the first four children exits once the session has listed its
/// tools (an exit that overtakes the listing sends the session to its private server at once). The session follows
/// each death into a fresh generation after the pool's backoff (1, 4 and 16 seconds); after the fourth the pool
/// refuses the source and the session runs the server privately as today. Nothing restarts after.
#[test]
fn a_server_that_keeps_dying_stops_restarting_and_runs_privately() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    std::fs::write(host.root.join("die-through"), "4").unwrap();
    let hold = |child: usize| host.root.join(format!("hold-exit-{child}"));
    (1..=4).for_each(|child| std::fs::write(hold(child), "").unwrap());
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session_start(&host, Some(&pool), true, |_| ()).await;
        for child in 1..=4 {
            wait_long("the session lists the next shared child", || async {
                count(&host, "event", "start") == child && shared(&a).await && lists(&a).await
            })
            .await;
            std::fs::remove_file(hold(child)).unwrap();
        }
        wait_long("the session runs the server privately", || async {
            private(&a).await && lists(&a).await
        })
        .await;
        assert_eq!(count(&host, "event", "died"), 4);
        assert_eq!(
            count(&host, "event", "start"),
            5,
            "four shared children, then the session's own"
        );
        let (_, note) = listed(&a).await;
        assert!(note.is_some_and(|note| note.starts_with("Private")));
        assert!(call(&a, "private").await.unwrap().contains("private"));
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(count(&host, "event", "start"), 5, "nothing restarts after");
        assert_eq!(count(&host, "label", "private"), 1);
        drop(a);
        share.close().await;
    });
}

async fn call_with_final_reply_parked(host: &Host, actor: &SessionActor) -> String {
    let (client, member) = {
        let state = actor.mcp_state.lock().await;
        (
            state.get_client(SERVER).cloned(),
            state.pooled_membership(SERVER),
        )
    };
    let gate = host.root.join("hold-reply");
    std::fs::write(&gate, "").unwrap();
    std::fs::write(host.root.join("exit-after-reply"), "").unwrap();
    let request = call(actor, "final");
    tokio::pin!(request);
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            result = &mut request => panic!("the reply is still held: {result:?}"),
            _ = async {
                while count(host, "label", "final") == 0 {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        std::fs::remove_file(gate).unwrap();
        if let Some(client) = client {
            while client.is_healthy().await {
                tokio::task::yield_now().await;
            }
            actor
                .mcp_state
                .lock()
                .await
                .update_configs_diff(vec![])
                .unwrap();
        } else {
            assert!(member.is_some());
            while actor.mcp_state.lock().await.pooled_membership(SERVER) == member {
                tokio::task::yield_now().await;
            }
        }
        let reply = request.await.expect("the buffered reply survives cleanup");
        assert_eq!(count(host, "label", "final"), 1);
        reply
    })
    .await
    .expect("the transport exited with the caller parked")
}

#[test]
fn a_buffered_private_reply_survives_removal() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = false");
    run(async {
        let actor = session(&host, None, false).await;
        assert!(
            call_with_final_reply_parked(&host, &actor)
                .await
                .contains("final")
        );
    });
}

#[test]
fn a_buffered_shared_reply_survives_the_session_watcher() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let actor = session(&host, Some(&share.pool()), true).await;
        assert!(shared(&actor).await);
        assert!(
            call_with_final_reply_parked(&host, &actor)
                .await
                .contains("final")
        );
        drop(actor);
        share.close().await;
    });
}

/// Crash gate, the host ends: the agent or leader reached the end of its input and closes its pool (`agent/app.rs`
/// stdio and leader exits, `agent/server.rs`) while both sessions hold the shared child and A's call is in flight.
/// A's call fails once, nothing is sent again and no child is left when the close returns.
#[test]
fn the_host_ending_mid_call_leaves_no_shared_child() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let host = host("share = true");
    std::fs::write(host.root.join("record-pid"), "").unwrap();
    run(async {
        let share = crate::agent::share_host::HostShare::new();
        let pool = share.pool();
        let a = session(&host, Some(&pool), true).await;
        let b = session(&host, Some(&pool), true).await;
        assert!(shared(&a).await && shared(&b).await);
        let pids: Vec<i64> = trace(&host)
            .iter()
            .filter(|row| row["event"] == "pid")
            .map(|row| row["pid"].as_i64().unwrap())
            .collect();
        assert_eq!(pids.len(), 1, "one child");
        let waiting = {
            let a = a.clone();
            tokio::task::spawn_local(async move { call(&a, "wait").await })
        };
        wait_for("A's call reached the child", || async {
            count(&host, "label", "wait") == 1
        })
        .await;
        share.close().await;
        assert!(
            !std::path::Path::new(&format!("/proc/{}", pids[0])).exists(),
            "no shared child is left once the host closed"
        );
        let result = tokio::time::timeout(Duration::from_secs(20), waiting)
            .await
            .expect("A's call ends with the host")
            .unwrap();
        assert!(result.is_err(), "{result:?}");
        assert_eq!(count(&host, "label", "wait"), 1, "never sent again");
        drop((a, b));
    });
}
