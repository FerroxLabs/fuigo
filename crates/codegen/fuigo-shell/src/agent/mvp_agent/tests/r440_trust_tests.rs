//! R-440: every resident session follows a trust change, each from its own plugin set.

use super::u36_launch_policy_tests::run_with_agent;
use agent_client_protocol as acp;
use fuigo_hooks_plugins_types::HooksAction;
use fuigo_workspace::folder_trust::{grant_folder_trust, revoke_folder_trust_store};
use std::path::{Path, PathBuf};

const MODULE: &str = "agent::mvp_agent::tests::r440_trust_tests";

/// A release build's folder trust, a repository at `dir` with a plugin of the name `server` that declares the MCP server
/// `server`, and every plugin of these tests enabled by the user.
fn repo(dir: &Path, server: &str) {
    std::fs::create_dir_all(dir).unwrap();
    git2::Repository::init(dir).unwrap();
    let plugin = dir.join(".fuigo/plugins").join(server);
    std::fs::create_dir_all(&plugin).unwrap();
    let manifest = serde_json::json!({
        "name": server, "version": "0.1.0", "mcpServers": { server: { "command": "/bin/cat" } },
    });
    std::fs::write(plugin.join("plugin.json"), manifest.to_string()).unwrap();
}

fn enable(servers: &[&str]) {
    let config = fuigo_dirs::fuigo_home().join("config.toml");
    let before = std::fs::read_to_string(&config).unwrap_or_default();
    std::fs::write(&config, format!("{before}\n[plugins]\nenabled = {servers:?}\n")).unwrap();
}

/// The process-wide plugin set, as a launch in `cwd` builds it.
fn launched_in(agent: &super::MvpAgent, cwd: &Path) {
    agent.plugin_registry_initialized.set(true);
    let config = crate::config::resolve_effective_plugins_config(cwd).to_discovery_config();
    agent.plugin_registry_handle.reload(Some(cwd), &config, true, false);
    assert!(agent.plugin_registry_handle.snapshot().is_some(), "premise: the launch folder has a plugin");
}

async fn session(agent: &super::MvpAgent, cwd: &Path) -> crate::session::SessionHandle {
    use acp::Agent as _;
    let created = agent.new_session(acp::NewSessionRequest::new(PathBuf::from(cwd))).await.expect("session");
    agent.resident_handle(&created.session_id).expect("resident")
}

async fn servers(handle: &crate::session::SessionHandle) -> Vec<String> {
    let configs = handle.get_mcp_status().await.configs;
    let names = configs.iter().map(|s| crate::session::managed_mcp::mcp_server_name(s).to_owned());
    let mut names: Vec<String> = names.collect();
    names.sort();
    names
}

async fn until(handle: &crate::session::SessionHandle, expected: &[&str], when: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let now = servers(handle).await;
        if now == expected {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "{when}: {now:?}, not {expected:?}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// R-440 (2) (3): an untrust in one session stops the folder's servers in every session it covers, one in a subfolder
/// included; a session of an unrelated folder keeps its own. Trusted again, the servers are back in all of them, with no
/// client that reloads sessions.
#[test]
#[serial_test::serial]
fn an_untrust_and_a_trust_reach_every_resident_session() {
    run_with_agent(&format!("{MODULE}::an_untrust_and_a_trust_reach_every_resident_session"), |agent, fx| async move {
        let _version = fuigo_test_support::EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
        let _flag = fuigo_test_support::EnvGuard::unset("FUIGO_FOLDER_TRUST");
        let folder = dunce::canonicalize(&fx.cwd).unwrap();
        let below = folder.join("below");
        let elsewhere = tempfile::tempdir().unwrap();
        repo(&folder, "gad");
        std::fs::create_dir_all(&below).unwrap();
        repo(elsewhere.path(), "far");
        enable(&["gad", "far"]);
        assert!(grant_folder_trust(&folder).dismisses_gate());
        assert!(grant_folder_trust(elsewhere.path()).dismisses_gate());
        launched_in(&agent, &folder);
        let first = session(&agent, &folder).await;
        let second = session(&agent, &folder).await;
        let nested = session(&agent, &below).await;
        let far = session(&agent, elsewhere.path()).await;
        until(&first, &["gad"], "start").await;
        until(&second, &["gad"], "start").await;
        until(&nested, &["gad"], "start").await;
        until(&far, &["far"], "start").await;
        let far_set = far.plugin_registry.get();
        // What a session of the unrelated folder is sent.
        let observer = acp::SessionId::new("r440-observer");
        let (mut handle, _tx, mut sent) = super::make_live_session_handle(&observer, None);
        handle.info.cwd = elsewhere.path().display().to_string();
        agent.insert_resident(&observer, handle);
        let mut told = || {
            std::iter::from_fn(|| sent.try_recv().ok())
                .filter(|cmd| matches!(cmd, crate::session::SessionCommand::FolderTrustChanged))
                .count()
        };

        for round in ["first", "second"] {
            first.execute_hooks_action(HooksAction::Untrust).await.expect("untrust");
            for handle in [&first, &second, &nested] {
                until(handle, &[], round).await;
            }
            assert_eq!(servers(&far).await, ["far"], "{round}: an unrelated folder");
            assert_eq!(told(), 1, "{round}: an untrust is told to every session");
            first.execute_hooks_action(HooksAction::Trust).await.expect("trust");
            until(&first, &["gad"], round).await;
            until(&second, &["gad"], round).await;
            until(&nested, &["gad"], round).await;
            assert_eq!(told(), 1, "{round}: a trust is told to every session");
            assert_eq!(servers(&far).await, ["far"], "{round}: an unrelated folder");
        }
        assert!(
            std::sync::Arc::ptr_eq(&far_set.unwrap(), &far.plugin_registry.get().unwrap()),
            "a session whose folder's verdict did not change keeps its plugin set"
        );

        // The trust question's grant tells the sessions its own reload does not reach.
        first.execute_hooks_action(HooksAction::Untrust).await.expect("untrust");
        until(&nested, &[], "before the question").await;
        assert!(grant_folder_trust(&folder).dismisses_gate());
        let granted = crate::session::notifications::SessionTrustChange::GrantedByPrompt { reloaded: Vec::new() };
        assert!(agent.folder_trust_grant_tx.send(granted).is_ok());
        until(&second, &["gad"], "the question's grant").await;
        until(&nested, &["gad"], "the question's grant").await;
    });
}

/// R-440 (2) (3): a session that started in the untrusted folder has its hooks and servers after a trust in another session.
#[test]
#[serial_test::serial]
fn a_trust_in_one_session_reaches_one_that_started_untrusted() {
    run_with_agent(
        &format!("{MODULE}::a_trust_in_one_session_reaches_one_that_started_untrusted"),
        |agent, fx| async move {
            let _version = fuigo_test_support::EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
            let _flag = fuigo_test_support::EnvGuard::unset("FUIGO_FOLDER_TRUST");
            let folder = dunce::canonicalize(&fx.cwd).unwrap();
            repo(&folder, "gad");
            enable(&["gad"]);
            std::fs::create_dir_all(folder.join(".fuigo/hooks")).unwrap();
            std::fs::write(
                folder.join(".fuigo/hooks/h.json"),
                r#"{"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":"true"}]}]}}"#,
            )
            .unwrap();
            let _ = revoke_folder_trust_store(&folder);
            let first = session(&agent, &folder).await;
            let second = session(&agent, &folder).await;
            let hooks = || second.hook_registry.get().map_or(0, |registry| registry.len());
            assert_eq!(hooks(), 0, "premise: started untrusted");
            assert!(servers(&second).await.is_empty(), "premise: started untrusted");
            first.execute_hooks_action(HooksAction::Trust).await.expect("trust");
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
            while hooks() == 0 && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            assert_eq!(hooks(), 1, "the folder's hook");
            until(&second, &["gad"], "the folder's server").await;
        },
    );
}

/// R-440 (3) (4): a new session of a folder other than the launch folder starts with its own plugins' servers, and its
/// first reload, a client update and `/hooks reload` change nothing about them.
#[test]
#[serial_test::serial]
fn a_new_session_starts_with_the_servers_its_first_reload_gives() {
    run_with_agent(
        &format!("{MODULE}::a_new_session_starts_with_the_servers_its_first_reload_gives"),
        |agent, fx| async move {
            let _version = fuigo_test_support::EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
            let _flag = fuigo_test_support::EnvGuard::unset("FUIGO_FOLDER_TRUST");
            let launch = dunce::canonicalize(&fx.cwd).unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            repo(&launch, "gad");
            repo(elsewhere.path(), "far");
            enable(&["gad", "far", "late"]);
            for folder in [launch.as_path(), elsewhere.path()] {
                assert!(grant_folder_trust(folder).dismisses_gate());
            }
            launched_in(&agent, &launch);
            let handle = session(&agent, elsewhere.path()).await;
            assert_eq!(servers(&handle).await, ["far"], "at the start");
            let settled = async || {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                servers(&handle).await
            };
            let _ = handle.cmd_tx.send(crate::session::SessionCommand::ReloadMcpServers);
            assert_eq!(settled().await, ["far"], "the first reload");
            let params = serde_json::json!({ "sessionId": handle.info.id.0.as_ref(), "mcpServers": [] });
            let update = acp::ExtRequest::new(
                "fuigo/session/update_mcp_servers",
                std::sync::Arc::from(serde_json::value::to_raw_value(&params).unwrap()),
            );
            crate::extensions::session_admin::handle(&agent, &update).await.expect("update");
            assert_eq!(settled().await, ["far"], "a client update");

            // A plugin added meanwhile is not taken in by a hook reload in a trusted folder.
            repo(elsewhere.path(), "late");
            let set = handle.plugin_registry.get().expect("the session's set");
            handle.execute_hooks_action(HooksAction::Reload).await.expect("reload");
            let _ = handle.cmd_tx.send(crate::session::SessionCommand::ReloadMcpServers);
            assert_eq!(settled().await, ["far"], "/hooks reload");
            assert!(
                std::sync::Arc::ptr_eq(&set, &handle.plugin_registry.get().expect("the session's set")),
                "/hooks reload replaced the session's plugin set"
            );
        },
    );
}

/// An untrust in one session stops the user's own hooks in a sibling session of the same folder, not only its servers.
#[test]
#[serial_test::serial]
fn an_untrust_stops_user_hooks_in_a_sibling_session() {
    run_with_agent(&format!("{MODULE}::an_untrust_stops_user_hooks_in_a_sibling_session"), |agent, fx| async move {
        let _version = fuigo_test_support::EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
        let _flag = fuigo_test_support::EnvGuard::unset("FUIGO_FOLDER_TRUST");
        let folder = dunce::canonicalize(&fx.cwd).unwrap();
        git2::Repository::init(&folder).unwrap();
        let hooks_dir = fuigo_dirs::fuigo_home().join("hooks");
        std::fs::create_dir_all(&hooks_dir).unwrap();
        std::fs::write(
            hooks_dir.join("u.json"),
            r#"{"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":"true"}]}]}}"#,
        )
        .unwrap();
        assert!(grant_folder_trust(&folder).dismisses_gate());
        let first = session(&agent, &folder).await;
        let second = session(&agent, &folder).await;
        let hooks = || second.hook_registry.get().map_or(0, |registry| registry.len());
        assert_eq!(hooks(), 1, "premise: the user's hook runs in the trusted folder");
        first.execute_hooks_action(HooksAction::Untrust).await.expect("untrust");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        while hooks() != 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(hooks(), 0, "the sibling kept the user's hook after the untrust");
    });
}
