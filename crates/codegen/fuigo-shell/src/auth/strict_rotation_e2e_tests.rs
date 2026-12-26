//! E2E (Linux, kernel-enforced): a strict session keeps its login while another, unsandboxed window rotates the token.
//! The child (this test binary re-run for `subprocess_entry`, under bwrap + Landlock with the strict profile, which
//! grants the login store and its lock file and nothing else in the fuigo home) holds an expired login. The parent,
//! outside any sandbox, saves a rotated one. The child's refresh re-reads the store and adopts it (no sign-out).
//! Saved by this version's writer, which sees the child's pin, the store keeps its inode and the child's next refresh is
//! persisted into it. Renamed over the store, as every older version does it, the child's grant is bound to the replaced
//! file: its next refresh stays in its memory and leaves the store whole.
//! Runs only in a build with `fuigo-sandbox/enforce`; skipped otherwise unless enforcement is required.
#![allow(clippy::print_stderr, reason = "test harness output, never a user")]
#![allow(
    clippy::disallowed_methods,
    reason = "test-owned fixture under the cargo target dir, no session folder"
)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;

use chrono::{Duration, Utc};

use super::model::{AuthMode, AuthStore, FuigoAuth};
use super::refresh::{RefreshOutcome, RefreshReason, TokenRefresher};
use super::storage::write_auth_json;
use super::token_type::TokenType;
use super::{AuthManager, FuigoComConfig};

const ROOT_ENV: &str = "STRICT_ROTATION_E2E_ROOT";
const REQUIRE_ENV: &str = "SANDBOX_E2E_REQUIRE_ENFORCEMENT";

fn fail(msg: String) -> ! {
    eprintln!("FAIL: {msg}");
    std::process::exit(1);
}

fn skip(msg: &str) -> ! {
    eprintln!("SKIP: {msg}");
    std::process::exit(0);
}

fn login(key: &str, refresh_token: &str, expires_in: Duration) -> FuigoAuth {
    FuigoAuth {
        key: key.into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some(refresh_token.into()),
        expires_at: Some(Utc::now() + expires_in),
        ..FuigoAuth::test_default()
    }
}

fn store_with(auth: FuigoAuth) -> AuthStore {
    let mut store = AuthStore::new();
    store.insert(FuigoComConfig::default().auth_scope(), auth);
    store
}

/// The identity provider: every exchange returns the next rotation.
struct Rotate;

#[async_trait::async_trait]
impl TokenRefresher for Rotate {
    async fn refresh(&self, _reason: RefreshReason) -> RefreshOutcome {
        RefreshOutcome::Success(Box::new(login("k3", "rt-3", Duration::hours(1))))
    }
}

#[test]
fn strict_session_saves_its_login_after_another_window_rotates_it() {
    rotate(false);
}

#[test]
fn strict_session_keeps_its_login_when_an_older_window_replaces_the_store() {
    rotate(true);
}

fn rotate(older_window: bool) {
    let exe = std::env::current_exe().unwrap();
    let root = exe
        .parent()
        .and_then(|deps| deps.parent())
        .unwrap()
        .join(format!(
            "strict-rotation-e2e-{older_window}-{}",
            std::process::id()
        ));
    let _ = fs::remove_dir_all(&root);
    for dir in ["ws", "home", "fh"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let root = dunce::canonicalize(&root).unwrap();
    let fh = root.join("fh");
    let store = fh.join("auth.json");
    write_auth_json(
        &store,
        &store_with(login("k1", "rt-1", -Duration::hours(1))),
    )
    .unwrap();
    // A signed-in host has the lock file already: the first sign-in made it outside any sandbox
    fs::write(fh.join("auth.json.lock"), "").unwrap();
    fs::write(fh.join("config.toml"), "\n").unwrap();
    let ino = fs::metadata(&store).unwrap().ino();
    let mut child = Command::new(&exe)
        .env(ROOT_ENV, &root)
        .env("HOME", root.join("home"))
        .env("FUIGO_HOME", &fh)
        .env_remove("FUIGO_AUTH_PATH")
        .env_remove("FUIGO_AUTH")
        .args([
            "--ignored",
            "--exact",
            "--nocapture",
            "auth::strict_rotation_e2e_tests::subprocess_entry",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut log = String::new();
    for line in lines.by_ref() {
        let line = line.unwrap();
        log.push_str(&line);
        log.push('\n');
        if line == "READY" {
            // Another, unsandboxed window renews: it saves the rotated login (rt-1 is now spent)
            let rotated = store_with(login("k2", "rt-2", Duration::hours(1)));
            if older_window {
                let tmp = fh.join("auth.json.other-window.tmp");
                write_auth_json(&tmp, &rotated).unwrap();
                fs::rename(&tmp, &store).unwrap();
            } else {
                write_auth_json(&store, &rotated).unwrap();
            }
            writeln!(child.stdin.take().unwrap(), "go").unwrap();
        }
    }
    drop(child.stdin.take());
    let status = child.wait().unwrap();
    let after = fs::metadata(&store).map(|meta| meta.ino());
    let disk = fs::read_to_string(&store).unwrap_or_default();
    let _ = fs::remove_dir_all(&root);
    if log.contains("SKIP:") && std::env::var(REQUIRE_ENV).is_err() {
        return;
    }
    assert!(
        status.success() && log.contains("OK: rotation passed"),
        "strict session lost the rotation\n{log}"
    );
    assert!(log.contains(&format!("saved: {}", !older_window)), "{log}");
    let disk: AuthStore = serde_json::from_str(&disk).expect("plain JSON");
    let keys: Vec<_> = disk.into_values().map(|auth| auth.key).collect();
    if older_window {
        assert_eq!(keys, ["k2"], "the other window's login stays");
    } else {
        assert_eq!(keys, ["k3"], "the strict session's renewal is on disk");
        assert_eq!(after.unwrap(), ino, "the store keeps its inode");
    }
}

#[test]
#[ignore]
fn subprocess_entry() {
    let Ok(root) = std::env::var(ROOT_ENV).map(PathBuf::from) else {
        return;
    };
    let ws = root.join("ws");
    let fh = root.join("fh");
    let profile = fuigo_sandbox::ProfileName::Strict;
    if !fuigo_sandbox::is_inside_bwrap() {
        match fuigo_sandbox::bwrap_reexec_for_profile(&profile, &ws) {
            Some(mut cmd) => {
                use std::os::unix::process::CommandExt;
                fail(format!("bwrap re-exec failed: {}", cmd.exec()));
            }
            None => skip("no bwrap re-exec in this build"),
        }
    }
    let mut sandbox = fuigo_sandbox::SandboxManager::new(profile, &ws);
    if let Err(e) = sandbox.apply(&ws) {
        fail(format!("sandbox apply failed: {e}"));
    }
    if !sandbox.is_applied() {
        skip("the sandbox is not enforced in this build");
    }
    let manager = Arc::new(AuthManager::new(&fh, FuigoComConfig::default()));
    manager.set_refresher(Arc::new(Rotate));
    eprintln!("READY");
    let mut go = String::new();
    if std::io::stdin().read_line(&mut go).is_err() || go.trim() != "go" {
        fail(format!("no go from the parent: {go:?}"));
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // The session's login expired: its refresh re-reads the store and adopts the other window's rotation
    match runtime.block_on(manager.refresh_chain(TokenType::OidcSession, RefreshReason::PreRequest))
    {
        Ok(auth) if auth.key == "k2" => eprintln!("OK: adopted the rotated login"),
        other => fail(format!(
            "the rotated login was not adopted: {:?}",
            other.map(|auth| auth.key)
        )),
    }
    // The next refresh spends rt-2; it is saved while the store is the file the sandbox granted. One that cannot be is
    // reported as a failed write and used from memory
    let saved = runtime
        .block_on(manager.refresh_chain(TokenType::OidcSession, RefreshReason::ServerRejected))
        .is_ok();
    match manager.current() {
        Some(auth) if auth.key == "k3" => eprintln!("OK: renewed, saved: {saved}"),
        other => fail(format!(
            "the refresh after the rotation failed: {:?}",
            other.map(|auth| auth.key)
        )),
    }
    eprintln!("OK: rotation passed");
}
