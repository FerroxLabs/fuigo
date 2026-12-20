use std::process::{Command, Stdio};

#[test]
fn remote_status_and_devices_do_not_open_a_session_or_create_a_store() {
    let home = tempfile::tempdir().unwrap();
    let binary = std::env::var("PAGER_BINARY")
        .ok()
        .or_else(|| option_env!("CARGO_BIN_EXE_fuigo-pager").map(str::to_owned))
        .expect("pager test binary");
    for (command, expected) in [
        ("status", "Remote control: disabled"),
        ("devices", "No paired devices."),
    ] {
        let output = Command::new(&binary)
            .args(["remote", command])
            .env("FUIGO_HOME", home.path())
            .env("FUIGO_REMOTE", "0")
            .env_remove("FUIGO_CONFIG")
            .env_remove("FUIGO_CONFIG_PATH")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains(expected));
        assert!(!home.path().join("remote").exists());
        assert!(!home.path().join("auth-remote").exists());
    }
}

/// Fable N9(e), R-396(5): logout when never signed in says so and creates nothing.
#[test]
fn remote_logout_when_never_signed_in_creates_nothing() {
    let home = tempfile::tempdir().unwrap();
    let binary = std::env::var("PAGER_BINARY")
        .ok()
        .or_else(|| option_env!("CARGO_BIN_EXE_fuigo-pager").map(str::to_owned))
        .expect("pager test binary");
    let output = Command::new(binary)
        .args(["remote", "logout"])
        .env("FUIGO_HOME", home.path())
        .env("FUIGO_REMOTE", "0")
        .env_remove("FUIGO_CONFIG")
        .env_remove("FUIGO_CONFIG_PATH")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Not signed in"));
    assert!(!home.path().join("auth-remote").exists());
}

/// R-396(2): a row planted in devices.json without this machine's confirmation is neither counted nor listed.
#[cfg(unix)]
#[test]
fn remote_status_and_devices_ignore_a_planted_row() {
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    let home = tempfile::tempdir().unwrap();
    let remote = home.path().join("remote");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&remote)
        .unwrap();
    let planted_key = vec![9u8; 32];
    let row = serde_json::json!([{
        "sub": "00000000-0000-0000-0000-00000000002a",
        "device_id": "planted",
        "name": "Planted phone",
        "x25519_pub": planted_key,
        "pairing_counter": "7",
        "paired_unix": 1,
        "last_seen_unix": 1,
        "push": null,
        "confirmation": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    }]);
    for (name, bytes) in [
        ("host_key", vec![7; 32]),
        ("devices.json", serde_json::to_vec(&row).unwrap()),
    ] {
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(remote.join(name))
            .unwrap()
            .write_all(&bytes)
            .unwrap();
    }
    for (command, expected) in [
        ("status", "Paired devices: 0"),
        ("devices", "No paired devices."),
    ] {
        let output = Command::new(binary())
            .args(["remote", command])
            .env("FUIGO_HOME", home.path())
            .env("FUIGO_REMOTE", "0")
            .env_remove("FUIGO_CONFIG")
            .env_remove("FUIGO_CONFIG_PATH")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(expected), "{command}:\n{stdout}");
        assert!(!stdout.contains("planted"), "{command}:\n{stdout}");
    }
}

fn binary() -> String {
    std::env::var("PAGER_BINARY")
        .ok()
        .or_else(|| option_env!("CARGO_BIN_EXE_fuigo-pager").map(str::to_owned))
        .expect("pager test binary")
}

#[test]
fn remote_login_requires_a_terminal() {
    let home = tempfile::tempdir().unwrap();
    let binary = std::env::var("PAGER_BINARY")
        .ok()
        .or_else(|| option_env!("CARGO_BIN_EXE_fuigo-pager").map(str::to_owned))
        .expect("pager test binary");
    let output = Command::new(binary)
        .args(["remote", "login"])
        .env("FUIGO_HOME", home.path())
        .env("FUIGO_REMOTE", "1")
        .env_remove("FUIGO_CONFIG")
        .env_remove("FUIGO_CONFIG_PATH")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires a controlling terminal"));
    assert!(!home.path().join("auth-remote").exists());
}

/// How FUIGO_HOME looks before an ordinary start with Remote off.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Home {
    Fresh,
    /// A `remote/` folder made by hand, mode 0755: kept as it is, nothing written into it.
    LooseRemote,
    /// A setgid FUIGO_HOME, which would make a new folder 02700: the created slot is still 0700.
    Setgid,
}

/// R-396(6): an ordinary start with Remote off contacts nothing for Remote and creates no Remote state, except the
/// empty owner-only slot the Linux sandbox binds read-only. Remote has no address in this build, and the queue runs
/// this test without a network: the turn below reaches only the local mock model.
#[tokio::test]
async fn remote_off_startup_creates_only_the_empty_linux_slot() {
    remote_off_startup(Home::Fresh).await;
}

#[cfg(unix)]
#[tokio::test]
async fn remote_off_startup_keeps_a_loose_remote_folder_as_it_is() {
    remote_off_startup(Home::LooseRemote).await;
}

#[cfg(unix)]
#[tokio::test]
async fn remote_off_startup_creates_an_owner_only_slot_under_a_setgid_home() {
    remote_off_startup(Home::Setgid).await;
}

async fn remote_off_startup(variant: Home) {
    use fuigo_test_support::{
        InferenceEndpoint, InferenceRequestMatcher, MockInferenceServer, ScriptedResponse,
        TestSandbox, run_headless_in_sandbox_borrowed_with_env, sse,
    };
    let server = MockInferenceServer::start().await.unwrap();
    server.preset_allow_access();
    let sandbox = TestSandbox::builder().git().mock_url(server.url()).build();
    let home = sandbox.fuigo_home();
    let remote = home.join("remote");
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        match variant {
            Home::Fresh => {}
            Home::LooseRemote => std::fs::DirBuilder::new()
                .mode(0o755)
                .create(&remote)
                .unwrap(),
            Home::Setgid => {
                std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o2755)).unwrap();
            }
        }
    }
    let arguments = serde_json::json!({"command": "true", "description": "start"}).to_string();
    let mut expectations = Vec::new();
    for (api, endpoint, call, text) in [
        (
            "responses",
            InferenceEndpoint::Responses,
            sse::responses_api_reasoning_then_tool_call_events(
                "",
                "call-1",
                "run_terminal_command",
                &arguments,
                "test-model",
            ),
            sse::responses_api_script_exact("done", "test-model"),
        ),
        (
            "chat completions",
            InferenceEndpoint::ChatCompletions,
            sse::chat_completions_reasoning_then_tool_call_events(
                "",
                "call-1",
                "run_terminal_command",
                &arguments,
                "test-model",
            ),
            sse::chat_completion_script_exact("done", "test-model"),
        ),
    ] {
        for (label, reply) in [("shell call", call), ("answer", text)] {
            expectations.push(server.expect_response(
                format!("{label} ({api})"),
                InferenceRequestMatcher::foreground(endpoint),
                ScriptedResponse::sse(reply),
            ));
        }
    }
    let mut command = tokio::process::Command::new(binary());
    command
        .args(["-p", "start", "--trust", "--yolo"])
        .current_dir(sandbox.workspace());
    let result =
        run_headless_in_sandbox_borrowed_with_env(command, &sandbox, &[("FUIGO_REMOTE", "0")])
            .await;
    assert!(
        !result.timed_out && result.status.success(),
        "stderr:\n{}\nrequests:\n{}",
        result.stderr,
        server.request_log_summary()
    );
    // Only the model was asked: nothing for Remote, Members Auth or a relay reached the one local server.
    for request in server.requests() {
        assert!(
            ["/v1/responses", "/v1/chat/completions", "/v1/models"]
                .contains(&request.path.as_str()),
            "{variant:?}: unexpected request {} {}",
            request.method,
            request.path
        );
    }
    assert!(!home.join("auth-remote").exists());
    if let Ok(meta) = std::fs::symlink_metadata(&remote) {
        assert!(
            (cfg!(target_os = "linux") || variant == Home::LooseRemote) && meta.is_dir(),
            "{variant:?}"
        );
        assert_eq!(
            std::fs::read_dir(&remote).unwrap().count(),
            0,
            "{variant:?}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = if variant == Home::LooseRemote {
                0o755
            } else {
                0o700
            };
            assert_eq!(meta.permissions().mode() & 0o7777, mode, "{variant:?}");
        }
    } else {
        assert!(
            variant != Home::LooseRemote,
            "the remote folder was removed"
        );
    }
    let mut pending = vec![home.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            assert!(
                ![
                    "host_key",
                    "devices.json",
                    "devices.lock",
                    "pairing_marks.json",
                    "credentials.json",
                    "credentials.lock",
                    "credentials.commit.lock",
                ]
                .contains(&name.to_string_lossy().as_ref()),
                "Remote state at {}",
                entry.path().display()
            );
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(entry.path());
            }
        }
    }
    drop(expectations);
}
