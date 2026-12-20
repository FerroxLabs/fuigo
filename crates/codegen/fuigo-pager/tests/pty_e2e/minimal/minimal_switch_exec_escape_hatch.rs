// Per-test-case module for the `pty_e2e` integration test crate.
#[allow(unused_imports)]
use crate::common::*;

/// `FUIGO_SCREEN_MODE_SWITCH=exec` forces the legacy switch that quits, execs, and resumes, keeping that fallback covered end to end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn minimal_switch_exec_escape_hatch() {
    let content = ContentController::start().await.expect("start content");
    let sentinel = turn_sentinel(1);
    content.set_response(format!("{sentinel} fullscreen payload."));

    let project = tempfile::tempdir().expect("create project dir");
    std::fs::create_dir_all(project.path().join(".git")).expect("create .git");

    let binary = pager_binary().expect("resolve pager binary");
    // Answer the CPR query, or the minimal-mode probe that runs after exec silently downgrades to inline
    let mut harness = PtyHarness::spawn_with_content_env_in_dir(
        &binary,
        DEFAULT_ROWS,
        DEFAULT_COLS,
        &content,
        &["--no-leader"],
        &[("FUIGO_SCREEN_MODE_SWITCH", "exec")],
        Some(project.path()),
    )
    .expect("spawn fullscreen pager");
    harness.set_respond_to_queries(true);

    harness
        .wait_for_text(WELCOME_SCREEN_SENTINEL, WELCOME_TIMEOUT)
        .expect("welcome text");

    harness
        .inject_keys(format!("{PROMPT}\r").as_bytes())
        .expect("submit turn");
    harness
        .wait_for_text(&sentinel, Duration::from_secs(30))
        .expect("mock response in fullscreen");

    inject_keys_paced(&mut harness, b"/minimal");
    harness
        .wait_for_text(
            "Switch this session to minimal (scrollback-native) mode",
            Duration::from_secs(5),
        )
        .expect("slash dropdown offers /minimal");
    harness.update(Duration::from_millis(150));
    harness.inject_keys(b"\r").expect("submit /minimal");

    harness
        .wait_for_text(MINIMAL_SWITCH_BACK_IDLE_SENTINEL, Duration::from_secs(45))
        .unwrap_or_else(|e| {
            panic!(
                "exec /minimal did not reopen session in minimal mode: {e}\nscreen:\n{}",
                harness.screen_contents()
            )
        });
    harness
        .wait_for_full_text(&sentinel, Duration::from_secs(30))
        .unwrap_or_else(|e| {
            panic!(
                "prior turn must be present after exec /minimal resume: {e}\nfull:\n{}",
                harness.full_text()
            )
        });

    // The relaunch clear must wipe the "Reopening session…" line printed before the exec
    let screen = harness.screen_contents();
    assert!(
        !screen.contains("Reopening session"),
        "main screen should be cleared on exec /minimal relaunch; leftover reopen text:\n{screen}"
    );

    assert!(
        !harness.contains_text("panicked"),
        "pager panicked after exec /minimal\nscreen:\n{}",
        harness.screen_contents()
    );

    quit_minimal(&mut harness);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run explicitly with PAGER_BINARY"]
async fn k1_fixed_key_screen_relaunch() {
    use std::os::unix::fs::PermissionsExt;

    let content = ContentController::start().await.expect("start content");
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join(".git")).unwrap();
    let path = project.path().join("credential");
    let original = uuid::Uuid::new_v4().to_string();
    std::fs::write(&path, &original).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut harness = PtyHarness::spawn_with_content_env_in_dir(
        &pager_binary().unwrap(),
        DEFAULT_ROWS,
        DEFAULT_COLS,
        &content,
        &["--api-key-file", "credential"],
        &[("FUIGO_SCREEN_MODE_SWITCH", "exec")],
        Some(project.path()),
    )
    .expect("spawn with a relative launch file");
    harness.set_respond_to_queries(true);
    harness
        .wait_for_text(WELCOME_SCREEN_SENTINEL, WELCOME_TIMEOUT)
        .expect("welcome");
    assert!(
        exec_handoff_turn(&content, &mut harness, 1, &original),
        "wrong initial launch key"
    );
    assert_auth_refused(&mut harness);
    std::fs::remove_file(path).unwrap();

    exec_to_minimal(&mut harness, MINIMAL_SWITCH_BACK_IDLE_SENTINEL);
    assert!(
        exec_handoff_turn(&content, &mut harness, 2, &original),
        "wrong active key after screen-mode exec"
    );
    assert!(!String::from_utf8_lossy(harness.raw_output()).contains(&original));
    quit_minimal(&mut harness);
}

#[cfg(unix)]
fn exec_handoff_turn(
    content: &ContentController,
    harness: &mut PtyHarness,
    n: u8,
    key: &str,
) -> bool {
    let sentinel = turn_sentinel(n);
    content.set_response(&sentinel);
    let prompt = format!("launch handoff turn {n}");
    harness
        .inject_keys(format!("{prompt}\r").as_bytes())
        .expect("send turn");
    assert!(
        harness
            .wait_for_text(&sentinel, Duration::from_secs(30))
            .is_ok(),
        "mock turn {n} did not finish"
    );
    assert!(
        harness.wait_for_turn_idle(Duration::from_secs(10)).is_ok(),
        "mock turn {n} did not settle"
    );
    let bearer = format!("Bearer {key}");
    let requests = content.requests();
    let request = requests
        .iter()
        .find(|r| {
            r.path == "/v1/chat/completions"
                && r.body
                    .as_ref()
                    .and_then(|b| b["messages"].as_array())
                    .and_then(|messages| messages.last())
                    .is_some_and(|last| {
                        last["role"] == "user" && last["content"].to_string().contains(&prompt)
                    })
        })
        .expect("foreground request reached the mock");
    request.authorization.as_deref() == Some(bearer.as_str())
}

#[cfg(unix)]
fn exec_to_minimal(harness: &mut PtyHarness, expected: &str) {
    inject_keys_paced(harness, b"/minimal");
    assert!(
        harness
            .wait_for_text(
                "Switch this session to minimal (scrollback-native) mode",
                Duration::from_secs(5)
            )
            .is_ok(),
        "minimal command did not open"
    );
    harness.update(Duration::from_millis(150));
    harness.inject_keys(b"\r").expect("exec switch");
    let resumed = harness.wait_for_text(expected, Duration::from_secs(45));
    let raw = String::from_utf8_lossy(harness.raw_output());
    #[cfg(target_os = "linux")]
    let replaced = harness
        .child_pid()
        .and_then(|pid| std::fs::read(format!("/proc/{pid}/cmdline")).ok())
        .is_some_and(|args| args.split(|&byte| byte == 0).any(|arg| arg == b"--resume"));
    #[cfg(not(target_os = "linux"))]
    let replaced = false;
    assert!(
        raw.contains("Reopening session"),
        "screen switch did not use exec (minimal appeared: {}, resumed argv: {replaced}, missing session: {}, resume hint: {}, process missing: {}, bad descriptor: {}, access refused: {})",
        resumed.is_ok(),
        raw.contains("No active session to reopen"),
        raw.contains("Failed to relaunch in requested mode"),
        raw.contains("No such file or directory"),
        raw.contains("Bad file descriptor"),
        raw.contains("Permission denied"),
    );
    assert!(
        resumed.is_ok(),
        "screen-mode exec did not show the expected screen"
    );
}

#[cfg(unix)]
fn assert_auth_refused(harness: &mut PtyHarness) {
    let refusal = "This session uses the credential it was started with.";
    for command in [b"/login\r".as_slice(), b"/logout\r"] {
        let previous = harness.screen_contents().matches(refusal).count();
        harness.inject_keys(command).expect("send auth command");
        assert!(
            harness
                .wait_until("new auth refusal", WELCOME_TIMEOUT, |harness| {
                    harness.screen_contents().matches(refusal).count() > previous
                })
                .is_ok(),
            "auth refusal did not reach the transcript"
        );
        assert!(
            !harness
                .screen_contents()
                .contains("Choose how Fuigo reaches a model.")
        );
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run explicitly with PAGER_BINARY"]
async fn k1_fixed_token_screen_relaunch() {
    let content = ContentController::start().await.expect("start content");
    seed_fake_oauth(&content, "previous-account");
    let path = content.sandbox().fuigo_home().join("auth.json");
    let saved = std::fs::read(&path).unwrap();
    let token = uuid::Uuid::new_v4().to_string();
    let front = content.session_front_env();
    let mut ops = Vec::from(oauth_credential_ops());
    ops.extend(oauth_provider_ops());
    ops.extend(front.iter().map(|(key, value)| EnvOp::set(key, value)));
    ops.push(EnvOp::set("FUIGO_SCREEN_MODE_SWITCH", "exec"));
    let mut harness = PtyHarness::spawn_with_content_env_ops_in_dir(
        &pager_binary().unwrap(),
        DEFAULT_ROWS,
        DEFAULT_COLS,
        &content,
        &["--auth-token", &token],
        &ops,
        Some(content.sandbox().workspace()),
    )
    .expect("spawn with a launch token");
    harness.set_respond_to_queries(true);
    assert!(
        harness
            .wait_for_text(WELCOME_SCREEN_SENTINEL, WELCOME_TIMEOUT)
            .is_ok()
    );
    assert!(exec_handoff_turn(&content, &mut harness, 1, &token));
    assert_auth_refused(&mut harness);
    exec_to_minimal(&mut harness, MINIMAL_SWITCH_BACK_IDLE_SENTINEL);
    assert!(exec_handoff_turn(&content, &mut harness, 2, &token));
    assert!(std::fs::read(path).unwrap() == saved);
    assert!(!String::from_utf8_lossy(harness.raw_output()).contains(&token));
    quit_minimal(&mut harness);
}
