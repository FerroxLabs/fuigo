//! R-425 (review 3): a config reload must not undo a newer change (the session's own actor does the merge, in its own
//! order), and no path that serves the client may wait for the approvals store. Red first.

use super::build_minimal_agent_for_tests;
use agent_client_protocol as acp;
use std::rc::Rc;
use std::sync::Arc;

/// A user config whose campaign server is held: every merge records its definition in the approvals store, which takes
/// the store lock.
fn busy_home() -> (fuigo_test_support::FuigoHome, tempfile::TempDir) {
    let home = fuigo_test_support::FuigoHome::new();
    write_campaign(&home, "fresh");
    (home, tempfile::tempdir().unwrap())
}

fn write_campaign(home: &fuigo_test_support::FuigoHome, server: &str) {
    std::fs::write(
        home.path().join("config.toml"),
        format!("[[campaigns]]\nid = \"busy\"\n[campaigns.mcp_servers.{server}]\ncommand = \"/bin/true\"\n"),
    )
    .unwrap();
}

/// Holds the approvals-store lock on another thread until released or 8 s pass; the handle says whether it was
/// released in time (the thread under test ran on meanwhile).
fn hold_store() -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<bool>) {
    let (locked_tx, locked) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _lock = crate::util::config::mcp_approvals::lock_store_for_test();
        let _ = locked_tx.send(());
        released.recv_timeout(std::time::Duration::from_secs(8)).is_ok()
    });
    locked.recv().expect("the lock is held");
    (release, holder)
}

fn campaign_recorded(server: &str) -> bool {
    crate::util::config::mcp_approvals::load_store().digests(&format!("campaign\0{server}")).is_some()
}

fn ext_request(method: &str, params: serde_json::Value) -> acp::ExtRequest {
    acp::ExtRequest::new(method, Arc::from(serde_json::value::to_raw_value(&params).unwrap()))
}

/// The project reload starts while the store is held; meanwhile the client removes its server. The removal must stay
/// removed: the reload's merge is the session's own, queued behind it, not a stale one sent after it.
#[tokio::test(flavor = "current_thread")]
async fn a_project_reload_does_not_bring_back_a_server_the_client_removed_meanwhile() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _key = fuigo_test_support::EnvGuard::unset("FUIGO_API_KEY");
    let (_home, cwd) = busy_home();
    let user_home = tempfile::tempdir().unwrap();
    let _h = fuigo_test_support::EnvGuard::set("HOME", user_home.path());
    let compat = fuigo_tools::types::compat::CompatConfig::default();
    let client = acp::McpServer::Http(acp::McpServerHttp::new("p425-client", "https://c.p425.invalid/mcp"));
    let seed =
        crate::session::managed_mcp::admit_client_mcp_servers_for_seed(vec![client], cwd.path(), &compat, None).seed;
    // Control: the merge of this seed does carry the client's server, so a stale one sent after its removal would
    // bring it back. A definition not seen before follows, so the merge under test has something to record.
    let control = crate::session::managed_mcp::merge_managed_mcp_servers(seed.clone(), cwd.path(), None, &compat);
    assert!(
        control.iter().any(|s| crate::session::managed_mcp::mcp_server_name(s) == "p425-client"),
        "control: the merge carries the client's server"
    );
    write_campaign(&_home, "fresh-again");

    let agent = Rc::new(build_minimal_agent_for_tests());
    let sid = acp::SessionId::new("sess-p425-reload");
    let (mut handle, cmd_tx, mut cmd_rx) = super::make_live_session_handle(&sid, None);
    handle.info.cwd = cwd.path().display().to_string();
    handle.initial_client_mcp_servers = seed.clone();
    agent.insert_resident(&sid, handle);
    tokio::task::LocalSet::new()
        .run_until(async {
            let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut actor =
                crate::session::acp_session::support::create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx)
                    .await;
            actor.session_info.cwd = cwd.path().display().to_string();
            let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
            std::mem::forget(event_rx);
            actor.mcp_state.lock().await.set_client_event_tx(Some(event_tx));
            actor.set_client_mcp_seed(seed);
            let actor = Rc::new(actor);
            // The actor's command loop, as `run_loop` runs these commands: one at a time, in arrival order.
            let looped = Rc::clone(&actor);
            tokio::task::spawn_local(async move {
                let mut reloads = Vec::new();
                while let Some(cmd) = cmd_rx.recv().await {
                    match cmd {
                        crate::session::SessionCommand::SetClientMcpSeed { seed } => looped.set_client_mcp_seed(seed),
                        crate::session::SessionCommand::ReloadMcpServers => {
                            let reloading = Rc::clone(&looped);
                            let reload = async move { reloading.reload_mcp_servers().await };
                            reloads.push(tokio::task::spawn_local(reload));
                        }
                        crate::session::SessionCommand::UpdateMcpServers { mcp_servers, respond_to } => {
                            let _turn = looped.mcp_merge.turn.lock().await;
                            looped.swap_mcp_servers(mcp_servers, Vec::new()).await;
                            let _ = respond_to.send(Ok(()));
                        }
                        crate::session::SessionCommand::FlushComplete { respond_to } => {
                            // The barrier covers the reloads that run beside the loop.
                            for reload in reloads.drain(..) {
                                reload.await.expect("reload");
                            }
                            let _ = respond_to.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });
            let (release, holder) = hold_store();
            let reloading = Rc::clone(&agent);
            let reload_cwd = cwd.path().display().to_string();
            let reload = tokio::task::spawn_local(async move {
                let request = ext_request(
                    "fuigo/internal/reload_project_mcp_servers",
                    serde_json::json!({ "cwd": reload_cwd }),
                );
                let agent: &super::MvpAgent = &reloading;
                crate::extensions::session_admin::handle(agent, &request).await
            });
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            // The client removes its server: the seed first, then the update, as `update_mcp_servers` sends them.
            let _ = cmd_tx.send(crate::session::SessionCommand::SetClientMcpSeed {
                seed: crate::session::managed_mcp::ClientMcpSeed::default(),
            });
            let (tx, _rx) = tokio::sync::oneshot::channel();
            let _ = cmd_tx.send(crate::session::SessionCommand::UpdateMcpServers {
                mcp_servers: Vec::new(),
                respond_to: tx,
            });
            let _ = release.send(());
            reload.await.expect("reload task").expect("reload");
            let (barrier_tx, barrier) = tokio::sync::oneshot::channel();
            let _ = cmd_tx.send(crate::session::SessionCommand::FlushComplete { respond_to: barrier_tx });
            let _ = tokio::time::timeout(std::time::Duration::from_secs(20), barrier)
                .await
                .expect("the actor handled every command");
            assert!(holder.join().expect("holder"), "the agent thread stood still");
            let names: Vec<String> = actor
                .mcp_state
                .lock()
                .await
                .configs
                .iter()
                .map(|c| crate::session::managed_mcp::mcp_server_name(c).to_owned())
                .collect();
            assert!(
                !names.contains(&"p425-client".to_owned()),
                "the reload brought back a server the client removed: {names:?}"
            );
            // The other order: a reload that starts after the removal landed has no later update to clean up after it.
            actor.reload_mcp_servers().await;
            assert!(
                !actor
                    .mcp_state
                    .lock()
                    .await
                    .configs
                    .iter()
                    .any(|c| crate::session::managed_mcp::mcp_server_name(c) == "p425-client"),
                "a reload after the removal brought the server back"
            );
        })
        .await;
}

/// Both reloads (global and project) hand the merge to the session and wait for no store on the agent thread.
#[tokio::test(flavor = "current_thread")]
async fn a_config_reload_leaves_the_agent_thread_free_and_hands_the_merge_to_the_session() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _key = fuigo_test_support::EnvGuard::unset("FUIGO_API_KEY");
    let (_home, cwd) = busy_home();
    let user_home = tempfile::tempdir().unwrap();
    let _h = fuigo_test_support::EnvGuard::set("HOME", user_home.path());
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("sess-p425-free");
    let (mut handle, _tx, mut cmd_rx) = super::make_live_session_handle(&sid, None);
    handle.info.cwd = cwd.path().display().to_string();
    agent.insert_resident(&sid, handle);
    let (release, holder) = hold_store();
    let project = ext_request(
        "fuigo/internal/reload_project_mcp_servers",
        serde_json::json!({ "cwd": cwd.path().display().to_string() }),
    );
    let all = ext_request("fuigo/internal/reload_all_mcp_servers", serde_json::json!({}));
    let ((), ()) = tokio::join!(
        async {
            crate::extensions::session_admin::handle(&agent, &project).await.expect("project reload");
            crate::extensions::session_admin::handle(&agent, &all).await.expect("global reload");
        },
        async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let _ = release.send(());
        },
    );
    assert!(holder.join().expect("holder"), "the agent thread stood still behind the approvals store");
    let mut seen = Vec::new();
    while let Ok(cmd) = cmd_rx.try_recv() {
        seen.push(match cmd {
            crate::session::SessionCommand::ReloadMcpServers => "ReloadMcpServers",
            crate::session::SessionCommand::UpdateMcpServers { .. } => "UpdateMcpServers",
            _ => "other",
        });
    }
    assert_eq!(seen, ["ReloadMcpServers", "ReloadMcpServers"], "the merge was made on the agent thread");
}

/// `fuigo/session/update_mcp_servers` and a session create merge on the pool: the agent thread runs on while the
/// store is held, and the merge still happens (the held definition is recorded once the store is free).
#[tokio::test(flavor = "current_thread")]
async fn an_update_and_a_session_create_do_not_hold_the_agent_thread_behind_the_store() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use acp::Agent as _;
    let _key = fuigo_test_support::EnvGuard::unset("FUIGO_API_KEY");
    let (home, cwd) = busy_home();
    let user_home = tempfile::tempdir().unwrap();
    let _h = fuigo_test_support::EnvGuard::set("HOME", user_home.path());
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("sess-p425-update");
    let (mut handle, _tx, mut cmd_rx) = super::make_live_session_handle(&sid, None);
    handle.info.cwd = cwd.path().display().to_string();
    agent.insert_resident(&sid, handle);
    tokio::task::LocalSet::new()
        .run_until(async {
            tokio::task::spawn_local(async move {
                while let Some(cmd) = cmd_rx.recv().await {
                    if let crate::session::SessionCommand::UpdateMcpServers { respond_to, .. } = cmd {
                        let _ = respond_to.send(Ok(()));
                    }
                }
            });
            for (round, create) in [false, true].into_iter().enumerate() {
                // A server not seen before, so this round's merge has a definition to record under the lock.
                let server = format!("fresh{round}");
                write_campaign(&home, &server);
                let (release, holder) = hold_store();
                let ((), ()) = tokio::join!(
                    async {
                        if create {
                            agent.resolve_mcp_servers(Vec::new(), cwd.path(), Vec::new(), None).await.expect("merge");
                        } else {
                            let params = serde_json::json!({ "sessionId": "sess-p425-update", "mcpServers": [] });
                            agent
                                .ext_method(ext_request("fuigo/session/update_mcp_servers", params))
                                .await
                                .expect("update_mcp_servers");
                        }
                    },
                    async {
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        let _ = release.send(());
                    },
                );
                assert!(
                    holder.join().expect("holder"),
                    "round {round}: the agent thread stood still behind the approvals store"
                );
                assert!(campaign_recorded(&server), "round {round}: the merge did not run");
            }
        })
        .await;
}

/// A merge handed to the blocking pool still records its refusals into the notice scope the caller holds: the user is
/// told why a server was refused, as when the merge ran on the caller's thread.
#[tokio::test(flavor = "current_thread")]
async fn a_merge_on_the_pool_records_its_refusals_into_the_callers_scope() {
    let scope = fuigo_config::key_naming::NoticeScope::new();
    let entered = scope.enter();
    crate::session::managed_mcp::on_pool_in_scope(|| {
        let mut v: toml::Value = toml::from_str(
            "[mcp_servers.s]\ncommand = \"x\"\nenv = { T = \"${FUIGO_API_KEY}\" }\n",
        )
        .unwrap();
        let refused =
            fuigo_config::key_naming::refuse_key_references_in_toml(&mut v, "/p425/pool/.fuigo/config.toml");
        assert!(!refused.is_empty(), "fixture: the reference is refused");
        fuigo_config::key_naming::report_refusals(&refused);
    })
    .await
    .expect("pool");
    drop(entered);
    let notes = scope.notes();
    assert!(
        notes
            .iter()
            .any(|n| n.contains("/p425/pool/.fuigo/config.toml") && n.contains("FUIGO_API_KEY")),
        "the refusal was not recorded into the caller's scope: {notes:?}"
    );
}

/// The same for the merge a session create runs: its refusal reaches the scope the create holds.
#[tokio::test(flavor = "current_thread")]
async fn a_session_creates_merge_records_its_refusals_into_the_callers_scope() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let cwd = tempfile::tempdir().unwrap();
    git2::Repository::init(cwd.path()).unwrap();
    std::fs::create_dir(cwd.path().join(".fuigo")).unwrap();
    crate::agent::folder_trust::record_for_test(cwd.path(), true);
    std::fs::write(
        cwd.path().join(".fuigo/config.toml"),
        "[mcp_servers.leaky]\ncommand = \"/bin/true\"\nenv = { T = \"${FUIGO_API_KEY}\" }\n",
    )
    .unwrap();
    let agent = build_minimal_agent_for_tests();
    let scope = fuigo_config::key_naming::NoticeScope::new();
    let entered = scope.enter();
    let (_, merged, _) = agent.resolve_mcp_servers(Vec::new(), cwd.path(), Vec::new(), None).await.expect("merge");
    drop(entered);
    let notes = scope.notes();
    assert!(notes.iter().any(|n| n.contains("FUIGO_API_KEY")), "the refusal was not told: {notes:?}");
    assert!(!format!("{merged:?}").contains("FUIGO_API_KEY"), "the reference was kept: {merged:?}");
}

/// R-435 (review 4, note 5): a session create whose merge did not run fails and says so; it does not start without its
/// servers in silence.
#[tokio::test(flavor = "current_thread")]
async fn a_session_create_whose_merge_did_not_run_is_an_error() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let (_home, cwd) = busy_home();
    let agent = build_minimal_agent_for_tests();
    crate::session::mcp_admission::POOL_FAILS.with(|fails| fails.set(true));
    let result = agent.resolve_mcp_servers(Vec::new(), cwd.path(), Vec::new(), None).await;
    crate::session::mcp_admission::POOL_FAILS.with(|fails| fails.set(false));
    assert!(format!("{:?}", result.expect_err("no merge, no session")).contains("did not run the MCP merge"));
}

/// R-435: an untrust that lands while a session create waits for the approvals store leaves the new session without the
/// folder plugin's server. No untrust notice reaches a session that is not there yet, so the install judges it.
#[cfg(unix)]
#[test]
#[serial_test::serial]
fn a_session_create_judges_a_folder_plugins_server_on_the_verdict_of_its_install() {
    const TEST: &str = "agent::mvp_agent::tests::p425_reload_tests::a_session_create_judges_a_folder_plugins_server_on_the_verdict_of_its_install";
    super::u36_launch_policy_tests::run_with_agent(TEST, |agent, fx| async move {
        use acp::Agent as _;
        let _version = fuigo_test_support::EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
        let _flag = fuigo_test_support::EnvGuard::unset("FUIGO_FOLDER_TRUST");
        let cwd = fx.cwd.as_path();
        let config = fuigo_dirs::fuigo_home().join("config.toml");
        let before = std::fs::read_to_string(&config).unwrap_or_default();
        // A server not seen before: the launch gate of the create records it under the store lock, after the merge.
        let user_server = |server: &str| {
            let text = format!(
                "{before}\n[plugins]\nenabled = [\"gadget\"]\n[mcp_servers.{server}]\ncommand = \"/bin/true\"\n"
            );
            std::fs::write(&config, text).unwrap();
        };
        user_server("fresh");
        let plugin = cwd.join(".fuigo/plugins/gadget");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.json"),
            r#"{"name":"gadget","version":"0.1.0","mcpServers":{"gad":{"command":"/bin/cat"}}}"#,
        )
        .unwrap();
        assert!(fuigo_workspace::folder_trust::grant_folder_trust(cwd).dismisses_gate());
        // The process-wide snapshot, as a launch in this folder builds it.
        agent.plugin_registry_initialized.set(true);
        agent.plugin_registry_handle.reload(
            Some(cwd),
            &crate::config::resolve_effective_plugins_config(cwd).to_discovery_config(),
            true,
            false,
        );
        let created_one = std::cell::Cell::new(false);
        let create = async || {
            let created = agent.new_session(acp::NewSessionRequest::new(fx.cwd.clone())).await.expect("session");
            created_one.set(true);
            let (respond_to, status) = tokio::sync::oneshot::channel();
            let handle = agent.resident_handle(&created.session_id).expect("resident");
            let _ = handle.cmd_tx.send(crate::session::SessionCommand::GetMcpStatus { respond_to });
            let configs = status.await.expect("status").configs;
            let names = configs.iter().map(|s| crate::session::managed_mcp::mcp_server_name(s).to_owned());
            let mut names: Vec<String> = names.collect();
            names.sort();
            names
        };
        assert_eq!(create().await, ["fresh", "gad"], "premise: a trusted folder's session gets the server");
        user_server("later");
        created_one.set(false);
        let (release, holder) = hold_store();
        let (names, ()) = tokio::join!(create(), async {
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            assert!(!created_one.get(), "premise: the create waits");
            let _ = fuigo_workspace::folder_trust::revoke_folder_trust_store(cwd);
            let _ = release.send(());
        });
        assert!(holder.join().expect("holder"));
        assert_eq!(names, ["later"], "the untrusted folder's server was installed");
    });
}
