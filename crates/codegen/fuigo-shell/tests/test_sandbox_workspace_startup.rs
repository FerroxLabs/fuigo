//! A launch-folder write boundary must never take the optional bwrap fallback.
#![cfg(target_os = "linux")]
#![allow(clippy::print_stdout, clippy::print_stderr)] // the child-process test protocol is this harness's own stdout/stderr
#![allow(
    clippy::disallowed_methods,
    reason = "test fixture files in a tempdir, never inside a session folder"
)]

use std::{fs, path::Path, process::Command};

const CHILD: &str = "FUIGO_TEST_BOUNDARY_STARTUP";

#[test]
fn sandbox_workspace_startup_child() {
    let Ok(profile) = std::env::var(CHILD) else {
        return;
    };
    let workspace = std::env::current_dir().unwrap();
    assert!(!Path::new("/data").exists(), "fixture must exclude /data");
    let name = profile.parse().unwrap();
    if profile == "devreview" {
        assert!(!fuigo_sandbox::requires_read_deny(&name, &workspace));
        assert!(!fuigo_sandbox::requires_hook_write_deny(&name, &workspace));
        assert!(!fuigo_sandbox::requires_data_write_deny(&name, &workspace));
    }
    fuigo_shell::config::apply_sandbox(Some(&Default::default()), Some(&profile), Some(&workspace));
    panic!("startup continued without the required bubblewrap boundary");
}

fn unavailable_bwrap_refuses(profile: &str) {
    if !Command::new("bwrap")
        .args(["--bind", "/", "/", "--", "true"])
        .status()
        .is_ok_and(|status| status.success())
    {
        assert!(
            std::env::var_os("SANDBOX_E2E_REQUIRE_ENFORCEMENT").is_none(),
            "bubblewrap required to construct the no-/data test namespace"
        );
        eprintln!("SKIP: bubblewrap unavailable for startup fixture");
        return;
    }
    let base = Path::new(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(base).unwrap();
    let root = tempfile::tempdir_in(base).unwrap();
    let workspace = root.path().join("workspace");
    let state = root.path().join("fuigo");
    let empty_bin = root.path().join("empty-bin");
    for dir in [&workspace, &state, &empty_bin] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(
        state.join("sandbox.toml"),
        "[profiles.devreview]\nextends = \"devbox\"\nworkspace_write = false\n",
    )
    .unwrap();
    // Reproduce hosts without /data even when the test host has that directory.
    // The outer namespace is only a fixture; the empty PATH and the empty bwrap directory list (the system one holds a real bwrap) prevent re-exec.
    let mut command = Command::new("bwrap");
    command.args(["--die-with-parent", "--tmpfs", "/"]);
    for entry in fs::read_dir("/").unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path == Path::new("/data") {
            continue;
        }
        if entry.file_type().unwrap().is_symlink() {
            command
                .arg("--symlink")
                .arg(fs::read_link(&path).unwrap())
                .arg(&path);
        } else {
            command.arg("--dev-bind").arg(&path).arg(&path);
        }
    }
    let output = command
        .arg("--setenv")
        .arg("PATH")
        .arg(&empty_bin)
        .arg("--chdir")
        .arg(&workspace)
        .arg("--")
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "sandbox_workspace_startup_child", "--nocapture"])
        .env_clear()
        .env("HOME", root.path())
        .env("FUIGO_HOME", &state)
        .env(CHILD, profile)
        .env(fuigo_sandbox::TEST_BWRAP_DIRS_ENV, &empty_bin)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    eprintln!("{profile}: {stderr}");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(stderr.contains("bwrap exec failed"), "{output:?}");
    assert!(stderr.contains("Refusing to start"), "{output:?}");
    assert!(!stderr.contains("Falling back to Landlock"), "{output:?}");
}

#[test]
fn minimal_requires_bwrap_when_unavailable() {
    unavailable_bwrap_refuses("minimal");
}

#[test]
fn devbox_workspace_readonly_requires_bwrap_when_unavailable() {
    unavailable_bwrap_refuses("devreview");
}

const SWITCH_CHILD: &str = "FUIGO_TEST_SWITCH_PREFLIGHT";

#[test]
fn switch_preflight_child() {
    if std::env::var_os(SWITCH_CHILD).is_none() {
        return;
    }
    let workspace = std::env::current_dir().unwrap();
    fuigo_shell::config::apply_sandbox(Some(&Default::default()), None, Some(&workspace));
    println!("STARTED-AFTER-SWITCH");
}

/// R-100 (1): with the block-outside switch engaged, a bwrap that is installed but cannot set up its namespaces (an
/// unprivileged container, AppArmor's userns rule) never quits Fuigo: the preflight probe fails, Fuigo warns and
/// keeps running.
#[test]
fn switch_engaged_bwrap_that_cannot_start_warns_and_keeps_running() {
    use std::os::unix::fs::PermissionsExt;
    let base = Path::new(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(base).unwrap();
    let root = tempfile::tempdir_in(base).unwrap();
    let workspace = root.path().join("workspace");
    let state = root.path().join("fuigo");
    let fake_bin = root.path().join("fake-bin");
    for dir in [&workspace, &state, &fake_bin] {
        fs::create_dir(dir).unwrap();
    }
    fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();
    let bwrap = fake_bin.join("bwrap");
    fs::write(
        &bwrap,
        "#!/bin/sh\necho 'bwrap: setting up uid map: Permission denied' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&bwrap, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        state.join("config.toml"),
        "[permission]\nblock_writes_outside_working_directories = true\n",
    )
    .unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "switch_preflight_child", "--nocapture"])
        .current_dir(&workspace)
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", fake_bin.display()))
        .env("HOME", root.path())
        .env("FUIGO_HOME", &state)
        .env(SWITCH_CHILD, "1")
        .env(fuigo_sandbox::TEST_BWRAP_DIRS_ENV, &fake_bin)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{output:?}");
    assert!(stdout.contains("STARTED-AFTER-SWITCH"), "{output:?}");
    assert!(stderr.contains("is not fully in effect"), "{output:?}");
    assert!(stderr.contains("setting up uid map"), "{output:?}");
}

/// R-100 (1), the other side: where bwrap can set up its namespaces, the preflight probe passes and the switch-engaged
/// profile re-execs under bwrap as before, with no "not fully in effect" warning.
#[test]
fn switch_engaged_working_bwrap_reexecs_without_a_warning() {
    if !Command::new("bwrap")
        .args(["--bind", "/", "/", "--", "true"])
        .status()
        .is_ok_and(|status| status.success())
    {
        assert!(
            std::env::var_os("SANDBOX_E2E_REQUIRE_ENFORCEMENT").is_none(),
            "bubblewrap required for the switch re-exec"
        );
        eprintln!("SKIP: bubblewrap unavailable");
        return;
    }
    let base = Path::new(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(base).unwrap();
    let root = tempfile::tempdir_in(base).unwrap();
    let workspace = root.path().join("workspace");
    let state = root.path().join("fuigo");
    for dir in [&workspace, &state] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(
        state.join("config.toml"),
        "[permission]\nblock_writes_outside_working_directories = true\n",
    )
    .unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "switch_preflight_child", "--nocapture"])
        .current_dir(&workspace)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.path())
        .env("FUIGO_HOME", &state)
        .env(SWITCH_CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{output:?}");
    assert!(stdout.contains("STARTED-AFTER-SWITCH"), "{output:?}");
    assert!(!stderr.contains("is not fully in effect"), "{output:?}");
}
