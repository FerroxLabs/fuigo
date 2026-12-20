//! A build without the version stamp says so in `--version`, and the release trust check (scripts/release/trust-probe.py)
//! fails it: this test binary is such a build, so the check must refuse it. The release workflow runs the same script on
//! the stamped binaries and needs it to pass there.
#![cfg(unix)]

use std::process::Command;

fn pager_binary() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("PAGER_BINARY") {
        return std::path::absolute(&p).unwrap();
    }
    option_env!("CARGO_BIN_EXE_fuigo-pager")
        .map(std::path::PathBuf::from)
        .expect("PAGER_BINARY is unset and this build is not `cargo test`")
}

#[test]
fn unstamped_build_says_so_and_fails_the_trust_probe() {
    if std::env::var_os("FUIGO_TEST_VERSION").is_some() {
        return; // a pinned test version makes this binary behave like a release; nothing to prove
    }
    let version = Command::new(pager_binary())
        .arg("--version")
        .env_remove("FUIGO_TEST_VERSION")
        .output()
        .unwrap();
    let text = String::from_utf8(version.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("fuigo "), "{text:?}");
    assert_eq!(lines[1..], ["dev build: trusts every folder"], "{text:?}");

    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../scripts/release/trust-probe.py");
    let probe = Command::new("python3")
        .arg(script)
        .arg(pager_binary())
        .output()
        .expect("python3 is needed");
    let out = String::from_utf8_lossy(&probe.stdout);
    assert!(
        !probe.status.success(),
        "the probe passed an unstamped build:\n{out}"
    );
    assert!(out.contains("no folder-trust question was asked"), "{out}");
}
