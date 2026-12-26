//! A pnpm/yarn/bun/volta global install: the launcher sets `FUIGO_NPM_LOCAL=1` and `FUIGO_GLOBAL_MANAGER=<name>`.
//! `fuigo update` then names that manager's own command, never npm's and never the project/npx message, and a stale
//! `installer = "npm"` in config.toml does not matter. For a global npm install the installer is recorded in config.toml
//! from the launcher's environment, only when it differs.

#![cfg(unix)]

mod common;

use serial_test::serial;

use common::{make_update_config, reset_home, test_home};
use fuigo_update::auto_update::{
    CliUpdateTrigger, UpdateRunMode, auto_update_target, check_update_background,
    check_update_status, ensure_latest_on_disk, get_installer, other_manager_update_message,
    persist_env_installer, run_update, run_update_if_available, update_status_hint,
};

const VARS: [&str; 5] = [
    "FUIGO_NPM_LOCAL",
    "FUIGO_GLOBAL_MANAGER",
    "FUIGO_MANAGED_BY_NPM",
    "FUIGO_NPM_REGISTRY",
    "npm_config_user_agent",
];

fn clear_env() {
    let _ = test_home();
    reset_home();
    // SAFETY: tests here are #[serial].
    unsafe {
        for v in VARS {
            std::env::remove_var(v);
        }
    }
}

fn set(k: &str, v: &str) {
    // SAFETY: tests here are #[serial].
    unsafe { std::env::set_var(k, v) };
}

/// An `npm` on PATH that leaves a marker when run, and fails.
struct FakeNpm {
    _dir: tempfile::TempDir,
    marker: std::path::PathBuf,
    prev_path: Option<std::ffi::OsString>,
}

impl FakeNpm {
    fn install() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("npm-ran");
        let npm = dir.path().join("npm");
        std::fs::write(
            &npm,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&npm, std::fs::Permissions::from_mode(0o755)).unwrap();
        let prev_path = std::env::var_os("PATH");
        // SAFETY: tests here are #[serial].
        unsafe { std::env::set_var("PATH", dir.path()) };
        Self {
            _dir: dir,
            marker,
            prev_path,
        }
    }
}

impl Drop for FakeNpm {
    fn drop(&mut self) {
        // SAFETY: tests here are #[serial].
        unsafe {
            match &self.prev_path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
    }
}

/// A pnpm/yarn/bun/volta global (or one the launcher names with a manager this build does not know) never has npm run
/// for it: not by `fuigo update` (pinned or not), `--check`, the startup checks or the leader. `fuigo update` names that
/// manager's command instead and succeeds; nothing is reported as a failed update.
#[tokio::test]
#[serial]
async fn other_manager_global_never_starts_npm() {
    if !common::can_exec_shell_scripts() {
        return;
    }
    for (i, manager) in ["pnpm", "yarn", "bun", "volta", "some-new-manager"]
        .into_iter()
        .enumerate()
    {
        clear_env();
        // The launcher marks the install either way, depending on its version.
        set(
            if i % 2 == 0 {
                "FUIGO_NPM_LOCAL"
            } else {
                "FUIGO_MANAGED_BY_NPM"
            },
            "1",
        );
        set("FUIGO_GLOBAL_MANAGER", manager);
        // A stale record from an earlier npm install.
        let _ = fuigo_shell::util::config::update_config(|st| {
            st.cli.installer = Some("npm".to_string());
        })
        .await;
        let npm = FakeNpm::install();
        let mut cfg = make_update_config("stable");
        // Nothing answers here: the registry lookup fails fast and offline.
        cfg.npm_registry = Some("http://127.0.0.1:9".to_string());

        assert_eq!(get_installer().await, None, "{manager}");
        for pinned in [None, Some("1.2.3")] {
            let out = run_update(false, pinned, None, &mut cfg, CliUpdateTrigger::UserCommand)
                .await
                .unwrap_or_else(|e| panic!("{manager} {pinned:?}: {e:#}"));
            assert_eq!(out, None, "{manager}");
        }
        let status = check_update_status(&cfg).await;
        assert!(
            !status.update_available && status.installer.is_none(),
            "{manager}: {status:?}"
        );
        let outcome = ensure_latest_on_disk(&cfg).await.expect(manager);
        assert!(
            outcome.installed.is_none() && !outcome.relaunch_needed,
            "{manager}"
        );
        assert!(auto_update_target(&cfg).await.is_none(), "{manager}");
        let bg = check_update_background(&cfg).await;
        assert!(bg.update.is_none() && bg.download.is_none(), "{manager}");
        assert!(
            !run_update_if_available(
                UpdateRunMode::NonBlocking,
                false,
                CliUpdateTrigger::AutoBackground,
                &cfg
            )
            .await
            .expect(manager),
            "{manager}"
        );
        assert!(!npm.marker.exists(), "{manager}: npm was run");
    }
    clear_env();
}

#[tokio::test]
#[serial]
async fn a_local_copy_still_gets_the_project_message() {
    clear_env();
    set("FUIGO_NPM_LOCAL", "1");
    assert_eq!(get_installer().await, None);
    clear_env();
}

#[tokio::test]
#[serial]
async fn global_npm_install_is_recorded_once_from_the_launcher_env() {
    clear_env();
    set("FUIGO_MANAGED_BY_NPM", "1");
    set("FUIGO_NPM_REGISTRY", "https://registry.example/");
    persist_env_installer().await;
    let cfg = fuigo_shell::util::config::load_config().await;
    assert_eq!(cfg.cli.installer.as_deref(), Some("npm"));
    assert_eq!(
        cfg.cli.npm_registry.as_deref(),
        Some("https://registry.example/")
    );

    let file = test_home().join("config.toml");
    let before = std::fs::metadata(&file).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    persist_env_installer().await;
    assert_eq!(
        std::fs::metadata(&file).unwrap().modified().unwrap(),
        before,
        "unchanged value, no write"
    );
    clear_env();
}

/// A pnpm global still hears about a new release: read from the registry over HTTP (never npm), shown with pnpm's
/// command by `fuigo update`, `fuigo update --check` and the startup check, and never installed.
#[tokio::test]
#[serial]
async fn other_manager_global_gets_the_update_notice_from_the_registry() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    if !common::can_exec_shell_scripts() {
        return;
    }
    clear_env();
    common::set_test_version("1.0.0");
    set("FUIGO_NPM_LOCAL", "1");
    set("FUIGO_GLOBAL_MANAGER", "pnpm");
    let npm = FakeNpm::install();
    let registry = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/-/package/fuigo/dist-tags"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"latest": "99.0.0", "alpha": "99.1.0-a"})),
        )
        .mount(&registry)
        .await;
    let mut cfg = make_update_config("stable");
    cfg.npm_registry = Some(registry.uri());

    let message = other_manager_update_message(None, &cfg).await.unwrap();
    assert!(
        message.contains("1.0.0 -> 99.0.0") && message.contains("pnpm add -g fuigo@99.0.0"),
        "{message}"
    );
    assert!(!message.contains("npm i -g"), "{message}");
    let pinned = other_manager_update_message(Some("1.2.3"), &cfg)
        .await
        .unwrap();
    assert!(pinned.contains("pnpm add -g fuigo@1.2.3"), "{pinned}");

    let status = check_update_status(&cfg).await;
    assert!(
        status.update_available
            && status.latest_version.as_deref() == Some("99.0.0")
            && status.installer.is_none()
            && status.error.is_none(),
        "{status:?}"
    );
    let hint = update_status_hint(&status).unwrap();
    assert!(hint.contains("pnpm add -g fuigo@99.0.0"), "{hint}");

    // The startup check shows the notice once per cache window and installs nothing.
    let _ = std::fs::remove_file(test_home().join("version.json"));
    assert!(
        !run_update_if_available(
            UpdateRunMode::NonBlocking,
            false,
            CliUpdateTrigger::AutoBackground,
            &cfg
        )
        .await
        .unwrap()
    );
    assert!(test_home().join("version.json").exists());
    assert_eq!(
        run_update(false, None, None, &mut cfg, CliUpdateTrigger::UserCommand)
            .await
            .unwrap(),
        None
    );

    common::set_test_version("99.0.0");
    let current = other_manager_update_message(None, &cfg).await.unwrap();
    assert!(current.contains("Already up to date"), "{current}");
    assert!(!npm.marker.exists(), "npm was run");
    drop(npm);
    clear_env();
}

/// A registry URL carrying credentials is never written to config.toml; the installer still is.
#[tokio::test]
#[serial]
async fn a_registry_with_credentials_is_not_recorded() {
    clear_env();
    set("FUIGO_MANAGED_BY_NPM", "1");
    set(
        "FUIGO_NPM_REGISTRY",
        "https://user:s3cret@npm.corp.example/",
    );
    persist_env_installer().await;
    let cfg = fuigo_shell::util::config::load_config().await;
    assert_eq!(cfg.cli.installer.as_deref(), Some("npm"));
    assert_eq!(cfg.cli.npm_registry, None);
    let text = std::fs::read_to_string(test_home().join("config.toml")).unwrap();
    assert!(!text.contains("s3cret"), "{text}");
    clear_env();
}

#[tokio::test]
#[serial]
async fn other_manager_and_local_copies_record_nothing() {
    for manager in [Some("pnpm"), None] {
        clear_env();
        set("FUIGO_MANAGED_BY_NPM", "1");
        set("FUIGO_NPM_LOCAL", "1");
        if let Some(m) = manager {
            set("FUIGO_GLOBAL_MANAGER", m);
        }
        persist_env_installer().await;
        assert!(!test_home().join("config.toml").exists(), "{manager:?}");
    }
    clear_env();
}

async fn startup(cfg: &fuigo_update::UpdateConfig) {
    run_update_if_available(
        UpdateRunMode::NonBlocking,
        false,
        CliUpdateTrigger::AutoBackground,
        cfg,
    )
    .await
    .unwrap();
}

/// `auto_update = false` silences the CLI startup check of a manager-owned install (no request at all), and a failed
/// check is not retried for an hour; `--check` on such a failure is not fatal.
#[tokio::test]
#[serial]
async fn other_manager_startup_check_honours_auto_update_false_and_backs_off_on_failure() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    if !common::can_exec_shell_scripts() {
        return;
    }
    clear_env();
    common::set_test_version("1.0.0");
    set("FUIGO_NPM_LOCAL", "1");
    set("FUIGO_GLOBAL_MANAGER", "pnpm");
    let registry = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/-/package/fuigo/dist-tags"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&registry)
        .await;
    let mut cfg = make_update_config("stable");
    cfg.npm_registry = Some(registry.uri());

    std::fs::write(
        test_home().join("config.toml"),
        "[cli]\nauto_update = false\n",
    )
    .unwrap();
    startup(&cfg).await;
    assert!(registry.received_requests().await.unwrap().is_empty());

    std::fs::write(test_home().join("config.toml"), "").unwrap();
    startup(&cfg).await;
    startup(&cfg).await;
    assert_eq!(registry.received_requests().await.unwrap().len(), 1);

    let status = check_update_status(&cfg).await;
    assert!(status.error.is_some());
    assert!(!fuigo_update::auto_update::update_check_failed_fatally(
        &status
    ));
    clear_env();
}

/// The full-screen TUI's startup check returns the manager's command (shown by the pager); nothing is installed.
#[tokio::test]
#[serial]
async fn other_manager_global_startup_check_hands_the_tui_the_command() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    if !common::can_exec_shell_scripts() {
        return;
    }
    clear_env();
    common::set_test_version("1.0.0");
    set("FUIGO_NPM_LOCAL", "1");
    set("FUIGO_GLOBAL_MANAGER", "pnpm");
    let npm = FakeNpm::install();
    let registry = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/-/package/fuigo/dist-tags"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"latest": "99.0.0"})),
        )
        .mount(&registry)
        .await;
    let mut cfg = make_update_config("stable");
    cfg.npm_registry = Some(registry.uri());
    let _ = std::fs::remove_file(test_home().join("version.json"));

    let bg = check_update_background(&cfg).await;
    let update = bg.update.expect("update notice");
    assert_eq!(update.latest_version, "99.0.0");
    assert_eq!(
        update.manual_command.as_deref(),
        Some("pnpm add -g fuigo@99.0.0")
    );
    assert!(
        bg.download.is_none() && !npm.marker.exists(),
        "nothing installed"
    );
    drop(npm);
    clear_env();
}
