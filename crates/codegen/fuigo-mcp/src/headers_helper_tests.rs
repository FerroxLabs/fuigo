//! `headers_helper` runner: parsing, the limits, the process-group kill and the sent-credential record. Unix shells
//! only; fake values only.

#![cfg(unix)]

use super::*;

const MARK: &str = "fake-helper-OUTPUT-7c1d";

async fn run_fast(command: &str) -> Result<Vec<(String, String)>, HeadersHelperError> {
    run_with_timeout(
        command,
        "srv",
        "https://mcp.example/mcp",
        Duration::from_secs(5),
    )
    .await
}

/// No failure names what the helper printed.
fn assert_quiet(err: &HeadersHelperError) {
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains(MARK), "{shown}");
}

#[tokio::test]
async fn a_json_object_becomes_headers_and_the_helper_sees_the_server() {
    let headers = run_fast(
        r#"printf '{"Authorization":"Bearer %s-%s","X-Url":"%s"}' "$FUIGO_MCP_SERVER_NAME" fake-helper-token-0001 "$FUIGO_MCP_SERVER_URL""#,
    )
    .await
    .expect("headers");
    assert_eq!(
        headers,
        vec![
            (
                "Authorization".to_owned(),
                "Bearer srv-fake-helper-token-0001".to_owned()
            ),
            ("X-Url".to_owned(), "https://mcp.example/mcp".to_owned()),
        ]
    );
}

#[tokio::test]
async fn a_descriptive_value_is_not_recorded_as_a_sent_credential() {
    run_fast(r#"printf '{"Accept":"application/json"}'"#)
        .await
        .expect("headers");
    let echoed = "the server wants application/json";
    assert_eq!(
        fuigo_telemetry::sent_credentials::scrub(echoed),
        echoed,
        "a descriptive value was recorded as a credential"
    );
}

#[tokio::test]
async fn non_json_output_fails_without_naming_it() {
    let err = run_fast(&format!("echo {MARK}"))
        .await
        .expect_err("not json");
    assert_eq!(err, HeadersHelperError::NotJson);
    assert_quiet(&err);
}

#[tokio::test]
async fn a_json_value_that_is_not_an_object_fails() {
    let err = run_fast(&format!(r#"echo '["{MARK}"]'"#))
        .await
        .expect_err("array");
    assert_eq!(err, HeadersHelperError::NotJson);
    assert_quiet(&err);
}

#[tokio::test]
async fn a_non_string_value_fails_without_naming_it() {
    let err = run_fast(&format!(r#"echo '{{"A":"{MARK}","B":1}}'"#))
        .await
        .expect_err("number");
    assert_eq!(err, HeadersHelperError::NotStrings);
    assert_quiet(&err);
}

#[tokio::test]
async fn a_non_zero_exit_fails_without_naming_the_output() {
    let err = run_fast(&format!(r#"echo '{{"A":"{MARK}"}}'; exit 3"#))
        .await
        .expect_err("exit 3");
    assert_eq!(err, HeadersHelperError::Failed);
    assert_quiet(&err);
}

#[tokio::test]
async fn more_than_16_kib_of_output_fails() {
    let err = run_fast(&format!(
        r#"printf '{{"A":"'; head -c 20000 /dev/zero | tr '\0' x; echo '{MARK}"}}'"#
    ))
    .await
    .expect_err("too large");
    assert_eq!(err, HeadersHelperError::TooLarge);
    assert_quiet(&err);
}

#[tokio::test]
async fn a_helper_past_its_budget_is_killed_with_its_process_group() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("grandchild.pid");
    let started = std::time::Instant::now();
    let err = run_with_timeout(
        &format!(
            "sleep 30 & echo $! > '{}'; wait",
            pid_file.to_string_lossy()
        ),
        "srv",
        "https://mcp.example/mcp",
        Duration::from_millis(500),
    )
    .await
    .expect_err("timeout");
    assert_eq!(err, HeadersHelperError::Timeout(0));
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "returned only after the helper finished"
    );
    let pid: libc::pid_t = std::fs::read_to_string(&pid_file)
        .expect("pid written")
        .trim()
        .parse()
        .expect("pid");
    // The grandchild got SIGKILL with the group; give the kernel a moment to deliver it.
    let mut alive = true;
    for _ in 0..50 {
        // SAFETY: signal 0 only checks that the pid exists.
        alive = unsafe { libc::kill(pid, 0) } == 0;
        if !alive {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!alive, "the helper's grandchild outlived the timeout");
}

#[tokio::test]
async fn one_deadline_covers_the_read_and_the_wait() {
    // R-126 (2): stdout closes at 2 s and the shell exits at 6 s; a 3 s budget ends the run at 3 s, not at 2 + 3 s.
    let started = std::time::Instant::now();
    let err = run_with_timeout(
        r#"sleep 2; printf '{}'; exec >&-; sleep 4"#,
        "srv",
        "https://mcp.example/mcp",
        Duration::from_secs(3),
    )
    .await
    .expect_err("past the budget");
    assert_eq!(err, HeadersHelperError::Timeout(3));
    let took = started.elapsed();
    assert!(
        took < Duration::from_millis(4500),
        "the read and the wait each got the budget: {took:?}"
    );
}

#[tokio::test]
async fn a_cancelled_run_kills_the_helper_process_group() {
    // R-126 (3): the connect future dropped mid-run takes the helper's whole tree, not only the shell.
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("grandchild.pid");
    let command = format!(
        "sleep 30 & echo $! > '{}'; wait",
        pid_file.to_string_lossy()
    );
    let mut run = Box::pin(run_with_timeout(
        &command,
        "srv",
        "https://mcp.example/mcp",
        Duration::from_secs(20),
    ));
    let pid: libc::pid_t = tokio::select! {
        out = &mut run => panic!("the helper finished: {out:?}"),
        pid = async {
            loop {
                if let Some(pid) = std::fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        } => pid,
    };
    drop(run);
    let mut alive = true;
    for _ in 0..100 {
        // SAFETY: signal 0 only checks that the pid exists.
        alive = unsafe { libc::kill(pid, 0) } == 0;
        if !alive {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if alive {
        // SAFETY: our own test grandchild; do not leave it behind.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    assert!(!alive, "the helper's grandchild outlived the cancelled run");
}

#[test]
fn the_meta_carrier_round_trips_and_rejects_a_non_string() {
    let meta = headers_helper_meta("get-token --json");
    assert_eq!(
        configured_from_meta(Some(&meta)),
        Ok(Some("get-token --json".to_owned()))
    );
    assert_eq!(configured_from_meta(None), Ok(None));
    let bad = acp::Meta::from_iter([(META_KEY.to_owned(), serde_json::json!(1))]);
    assert_eq!(
        configured_from_meta(Some(&bad)),
        Err(HeadersHelperError::NotAString)
    );
}

#[test]
fn strip_removes_the_helper_from_an_http_launch() {
    let mut server = acp::McpServer::Http(
        acp::McpServerHttp::new("h", "https://mcp.example/mcp").meta(headers_helper_meta("x")),
    );
    assert!(strip_from_server(&mut server, "plugin"));
    let acp::McpServer::Http(http) = &server else {
        panic!("http")
    };
    assert!(http.meta.is_none(), "{:?}", http.meta);
    assert!(!strip_from_server(&mut server, "plugin"));
}
