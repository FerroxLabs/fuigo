//! E2E: the login store's real writer (lock, then write) renews a token under the strict profile, which grants the
//! store and its lock file and nothing else in the fuigo home. Subprocess; kernel-enforced (Linux bwrap + Landlock),
//! so it runs only in a build with `fuigo-sandbox/enforce`, and is skipped otherwise unless enforcement is required.
// Test code: its prints reach a harness, never a user, so the workspace print deny is waived.
#![allow(clippy::print_stdout, clippy::print_stderr)]
#![allow(
    clippy::disallowed_methods,
    reason = "test-owned fixture under the cargo target dir, no session folder"
)]
#![cfg(target_os = "linux")]
use std::fs;
use std::path::PathBuf;
use std::process::Command;

const ROOT_ENV: &str = "RENEWAL_E2E_ROOT";
const REQUIRE_ENV: &str = "SANDBOX_E2E_REQUIRE_ENFORCEMENT";

fn fail(msg: String) -> ! {
    eprintln!("FAIL: {msg}");
    std::process::exit(1);
}

fn skip(msg: &str) -> ! {
    eprintln!("SKIP: {msg}");
    std::process::exit(0);
}

#[test]
fn renewal_rewrites_the_login_store_under_strict() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("renewal-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    for dir in ["ws", "home", "fh"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let root = dunce::canonicalize(&root).unwrap();
    let fh = root.join("fh");
    fs::write(fh.join("auth.json"), "{}\n").unwrap();
    // A signed-in host has the lock file already: the first sign-in made it outside any sandbox
    fs::write(fh.join("auth.json.lock"), "").unwrap();
    fs::write(fh.join("config.toml"), "\n").unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .env(ROOT_ENV, &root)
        .env("HOME", root.join("home"))
        .env("FUIGO_HOME", &fh)
        .env_remove("FUIGO_AUTH_PATH")
        .args(["--ignored", "--exact", "--nocapture", "subprocess_entry"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let _ = fs::remove_dir_all(&root);
    if stderr.contains("SKIP:") && std::env::var(REQUIRE_ENV).is_err() {
        return;
    }
    assert!(
        output.status.success() && stderr.contains("OK: renewal passed"),
        "renewal under strict failed\nstderr: {stderr}"
    );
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
    if let Err(e) = fuigo_shell::auth::store_api_key(&fh, "renewed-key") {
        fail(format!("the renewal write failed: {e}"));
    }
    let store = fs::read_to_string(fh.join("auth.json")).unwrap_or_default();
    if !store.contains("renewed-key") {
        fail(format!("the store was not rewritten: {store}"));
    }
    for (label, result) in [
        (
            "create a file beside the store",
            fs::write(fh.join("auth.json.tmp"), "x"),
        ),
        ("write the config", fs::write(fh.join("config.toml"), "x")),
    ] {
        match result {
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                eprintln!("OK: {label} denied")
            }
            Err(e) => fail(format!("{label}: unexpected error {e}")),
            Ok(()) => fail(format!("{label} was permitted")),
        }
    }
    eprintln!("OK: renewal passed");
}

const ROLE_ENV: &str = "RENEWAL_E2E_ROLE";
const PROFILE_ENV: &str = "RENEWAL_E2E_PROFILE";

fn wait_for(path: &std::path::Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !path.exists() {
        assert!(std::time::Instant::now() < deadline, "no {path:?}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn inode(path: &std::path::Path) -> u64 {
    std::os::unix::fs::MetadataExt::ino(&fs::metadata(path).unwrap())
}

/// A signed-in home, and this binary started in it as `role`.
fn start(role: &str, profile: &str) -> (PathBuf, std::process::Child) {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "nested-renewal-{role}-{profile}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    for dir in ["ws", "home/.fuigo"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let root = dunce::canonicalize(&root).unwrap();
    let fh = root.join("home/.fuigo");
    fuigo_shell::auth::store_api_key(&fh, "first").unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .env(ROOT_ENV, &root)
        .env(ROLE_ENV, role)
        .env(PROFILE_ENV, profile)
        .env("HOME", root.join("home"))
        .env("FUIGO_HOME", &fh)
        .env_remove("FUIGO_AUTH_PATH")
        .current_dir(root.join("ws"))
        .args(["--ignored", "--exact", "--nocapture", "nested_entry"])
        .spawn()
        .unwrap();
    (root, child)
}

/// A Fuigo started by a sandboxed session may rewrite the login store but not replace it. A window outside that saves
/// a login meanwhile must not end the nested one's saves: a renewal it cannot save leaves a spent token on disk.
#[test]
fn a_nested_renewal_is_saved_after_an_outside_save() {
    for profile in ["off", "workspace"] {
        let (root, mut session) = start("session", profile);
        let (ws, store) = (root.join("ws"), root.join("home/.fuigo/auth.json"));
        let save = |key: &str| fuigo_shell::auth::store_api_key(store.parent().unwrap(), key);
        wait_for(&ws.join("up"));
        // The session itself takes no pin: saves around it stay renames
        let before = inode(&store);
        save("beside-the-session").unwrap();
        assert_ne!(inode(&store), before, "{profile}");
        for round in ["0", "1"] {
            // As an older version saves, before the nested one starts
            fs::copy(&store, ws.join("saved")).unwrap();
            fs::rename(ws.join("saved"), &store).unwrap();
            fs::write(ws.join(format!("start-{round}")), "").unwrap();
            wait_for(&ws.join(format!("ready-{round}")));
            save("outside").unwrap();
            fs::write(ws.join(format!("go-{round}")), "").unwrap();
            wait_for(&ws.join(format!("done-{round}")));
            let text = fs::read_to_string(&store).unwrap();
            assert!(
                text.contains(&format!("nested-{round}")),
                "{profile}: the nested renewal is not on disk: {text}"
            );
            serde_json::from_str::<serde_json::Value>(&text).unwrap();
        }
        assert!(session.wait().unwrap().success());
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn an_unsandboxed_fuigo_takes_no_pin() {
    let (root, mut plain) = start("nested", "off");
    let store = root.join("home/.fuigo/auth.json");
    wait_for(&root.join("ws/ready-0"));
    let before = inode(&store);
    fuigo_shell::auth::store_api_key(store.parent().unwrap(), "outside").unwrap();
    assert_ne!(inode(&store), before);
    fs::write(root.join("ws/go-0"), "").unwrap();
    assert!(plain.wait().unwrap().success());
    fs::remove_dir_all(root).unwrap();
}

/// Either the sandboxed session, which starts two nested ones, or a nested one.
#[test]
#[ignore = "started by the other tests"]
fn nested_entry() {
    let Ok(role) = std::env::var(ROLE_ENV) else {
        return;
    };
    let ws = std::env::current_dir().unwrap();
    if role != "session" {
        let round = std::env::var("RENEWAL_E2E_ROUND").unwrap_or_else(|_| "0".to_owned());
        let profile = std::env::var(PROFILE_ENV).unwrap();
        fuigo_shell::config::apply_sandbox(Some(&Default::default()), Some(&profile), Some(&ws));
        fs::write(ws.join(format!("ready-{round}")), "").unwrap();
        wait_for(&ws.join(format!("go-{round}")));
        let home = PathBuf::from(std::env::var_os("FUIGO_HOME").unwrap());
        let saved = fuigo_shell::auth::store_api_key(&home, &format!("nested-{round}"));
        fs::write(ws.join(format!("done-{round}")), "").unwrap();
        return saved.unwrap();
    }
    let profile = fuigo_sandbox::ProfileName::Workspace;
    if !fuigo_sandbox::is_inside_bwrap() {
        let mut bwrap = fuigo_sandbox::bwrap_reexec_for_profile(&profile, &ws).unwrap();
        panic!("{}", std::os::unix::process::CommandExt::exec(&mut bwrap));
    }
    let mut sandbox = fuigo_sandbox::SandboxManager::new(profile, &ws);
    sandbox.apply(&ws).unwrap();
    assert!(sandbox.is_applied(), "the sandbox is not enforced here");
    fs::write(ws.join("up"), "").unwrap();
    for round in ["0", "1"] {
        wait_for(&ws.join(format!("start-{round}")));
        let mut nested = Command::new(std::env::current_exe().unwrap());
        nested
            .env(ROLE_ENV, "nested")
            .env("RENEWAL_E2E_ROUND", round)
            .args(["--ignored", "--exact", "--nocapture", "nested_entry"]);
        fuigo_sandbox::child_net::restrict_child_network_std(&mut nested);
        assert!(nested.status().unwrap().success());
    }
}
