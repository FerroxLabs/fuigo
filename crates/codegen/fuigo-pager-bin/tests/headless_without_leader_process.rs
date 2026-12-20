//! R-445 at the PROCESS boundary: `fuigo -p` always runs its own agent in this process, even while a leader runs and
//! `[cli] use_leader` is on; it never connects to the leader or starts one (user guide page 14). `fuigo agent --leader
//! stdio` against the same leader registers, so the count below can see a client.

#![cfg(unix)]

use std::process::Stdio;
use std::time::Duration;

use fuigo_test_support::{
    InferenceEndpoint, InferenceRequestMatcher, LeaderFixture, MockInferenceServer,
    ScriptedResponse, TestSandbox, git_workdir, leader::leader_log,
    run_headless_in_sandbox_borrowed_with_env, sse,
};

fn pager_binary() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("PAGER_BINARY") {
        return std::path::absolute(&p)
            .unwrap_or_else(|e| panic!("failed to absolutize PAGER_BINARY {p}: {e}"));
    }
    option_env!("CARGO_BIN_EXE_fuigo-pager")
        .map(std::path::PathBuf::from)
        .expect("PAGER_BINARY is unset and this build is not `cargo test`")
}

/// The prompt of the `-p` run: a client registers under its command line, so this word marks a `-p` registration.
const PROBE: &str = "r445-probe";

/// The registration lines of the running leader so far (each names the client's command line).
fn registered(sandbox: &TestSandbox) -> Vec<String> {
    leader_log(sandbox.home())
        .lines()
        .filter(|line| line.contains("Client registered"))
        .map(str::to_owned)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_p_never_reaches_a_running_leader() {
    let server = MockInferenceServer::start().await.expect("mock server");
    server.preset_allow_access();
    let _replies: Vec<_> = [
        (
            InferenceEndpoint::Responses,
            sse::responses_api_script_exact("done", "m"),
        ),
        (
            InferenceEndpoint::ChatCompletions,
            sse::chat_completion_script_exact("done", "m"),
        ),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (endpoint, events))| {
        server.expect_response(
            format!("the one reply on wire {i}"),
            InferenceRequestMatcher::foreground(endpoint),
            ScriptedResponse::sse(events),
        )
    })
    .collect();
    let sandbox = TestSandbox::builder().mock_url(server.url()).build();
    let work = git_workdir();
    std::fs::write(
        sandbox.fuigo_home().join("config.toml"),
        "[cli]\nuse_leader = true\n",
    )
    .expect("write config.toml");
    let leader =
        LeaderFixture::start_with_binary(&pager_binary(), &server, work.workspace(), &sandbox)
            .await
            .expect("start the leader");
    let socket = sandbox.fuigo_home().join("leader.sock");
    let socket = socket.to_str().expect("a UTF-8 socket path");
    let env = [("FUIGO_LEADER_SOCKET", socket)];

    let mut cmd = tokio::process::Command::new(pager_binary());
    cmd.args(["-p", PROBE, "--trust"])
        .current_dir(work.workspace());
    let run = run_headless_in_sandbox_borrowed_with_env(cmd, &sandbox, &env).await;
    assert!(run.status.success(), "{}", run.stderr);
    assert!(run.stdout.contains("done"), "{}", run.stdout);

    // Control: a client that does use the leader is seen. Once its line is there, a registration by `-p` (which ran
    // before it) would be there too.
    let mut cmd = tokio::process::Command::new(pager_binary());
    cmd.args(["agent", "--leader", "stdio"])
        .current_dir(work.workspace())
        .stdin(Stdio::null());
    let control = run_headless_in_sandbox_borrowed_with_env(cmd, &sandbox, &env).await;
    let control_seen = |lines: &[String]| {
        lines
            .iter()
            .any(|line| line.contains("agent --leader stdio"))
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !control_seen(&registered(&sandbox)) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let lines = registered(&sandbox);
    leader.close().await.expect("stop the leader");
    assert!(
        control_seen(&lines),
        "the control did not register (stderr: {}): {lines:#?}",
        control.stderr
    );
    assert!(
        !lines.iter().any(|line| line.contains(PROBE)),
        "`-p` registered with the leader: {lines:#?}"
    );
}
