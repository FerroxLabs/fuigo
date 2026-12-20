#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "isolated CLI and session fixture"
)]
fn r333_delete_with_closed_stdin_fails_without_deleting() {
    let sandbox = fuigo_test_support::TestSandbox::new();
    let cwd = sandbox.workspace().to_string_lossy();
    let id = "unconfirmed";
    let dir = fuigo_config::sessions_cwd_dir_in(sandbox.fuigo_home(), &cwd).join(id);
    std::fs::create_dir_all(dir.join("session_writer.lock")).unwrap();
    let summary = dir.join("summary.json");
    let data = serde_json::json!({
        "info": { "id": id, "cwd": cwd },
        "session_summary": "keep me",
        "created_at": "2026-07-01T00:00:00Z",
        "updated_at": "2026-07-01T00:00:00Z",
        "num_messages": 1,
        "current_model_id": "fuigo-build",
    });
    std::fs::write(&summary, data.to_string()).unwrap();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_fuigo-pager"));
    sandbox.apply_to_std_command(&mut cmd);
    let output = cmd
        .args(["sessions", "delete", id])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&output.stdout).contains("[y/N]"));
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Nothing was deleted"));
    assert_eq!(std::fs::read_to_string(summary).unwrap(), data.to_string());
}
