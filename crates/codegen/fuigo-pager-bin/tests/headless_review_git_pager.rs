//! R-85(2) FIX/GITPAGER: `fuigo --trust -p "/review"` in a git repository with a small uncommitted diff, the model
//! running the review skill's git command, in a clean environment and with `GIT_PAGER=less` inherited.
//!
//! | case | the model runs | inherited pager | proves |
//! |---|---|---|---|
//! | clean env | `git --no-pager diff` | none | the skill's git reads the diff headless |
//! | `GIT_PAGER=less` | `git --no-pager diff` | `less` | a git that cannot page is not refused for an inherited pager |
//! | `GIT_PAGER=less` | `git log` | `less` | a git that may page still is (headless refuses it, exit 3) |

#![cfg(unix)]

use fuigo_test_support::{
    InferenceEndpoint, InferenceExpectation, InferenceRequestMatcher, MockInferenceServer,
    ScriptedResponse, TestSandbox, run_headless_in_sandbox, sse,
};

const MARKER: &str = "GITPAGER-probe-line";
/// What `fuigo_tty_utils::pager_env()` sets that a user's shell does not.
const HARNESS_PAGER_VARS: &[&str] = &[
    "PAGER",
    "GIT_PAGER",
    "GH_PAGER",
    "MANPAGER",
    "AWS_PAGER",
    "SYSTEMD_PAGER",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
];

fn pager_binary() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("PAGER_BINARY") {
        return std::path::absolute(&p)
            .unwrap_or_else(|e| panic!("failed to absolutize PAGER_BINARY {p}: {e}"));
    }
    option_env!("CARGO_BIN_EXE_fuigo-pager")
        .map(std::path::PathBuf::from)
        .expect("PAGER_BINARY is unset and this build is not `cargo test`")
}

/// One scripted foreground step on both wire backends.
fn step(
    server: &MockInferenceServer,
    name: &str,
    command: Option<&str>,
) -> [InferenceExpectation; 2] {
    let (responses, chat) = match command {
        Some(command) => {
            let args = serde_json::json!({ "command": command, "description": "show the diff" })
                .to_string();
            (
                sse::responses_api_reasoning_then_tool_call_events(
                    "",
                    name,
                    "run_terminal_command",
                    &args,
                    "test-model",
                ),
                sse::chat_completions_reasoning_then_tool_call_events(
                    "",
                    name,
                    "run_terminal_command",
                    &args,
                    "test-model",
                ),
            )
        }
        None => (
            sse::responses_api_script_exact("No findings.", "test-model"),
            sse::chat_completion_script_exact("No findings.", "test-model"),
        ),
    };
    [
        server.expect_response(
            format!("{name} (responses)"),
            InferenceRequestMatcher::foreground(InferenceEndpoint::Responses),
            ScriptedResponse::sse(responses),
        ),
        server.expect_response(
            format!("{name} (chat completions)"),
            InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions),
            ScriptedResponse::sse(chat),
        ),
    ]
}

/// Run `/review` with the model calling `command`; `git_pager` is the only git/pager variable the run inherits.
async fn probe(git_pager: Option<&str>, command: &str) -> (Option<i32>, String, String) {
    probe_env(git_pager, &[], command).await
}

/// [`probe`] with more inherited variables (`extra`).
async fn probe_env(
    git_pager: Option<&str>,
    extra: &[(&str, &str)],
    command: &str,
) -> (Option<i32>, String, String) {
    let server = MockInferenceServer::start()
        .await
        .expect("start the mock inference server");
    server.preset_allow_access();
    let mut sandbox = TestSandbox::builder().mock_url(server.url()).git().build();
    // A user's shell, not the hermetic harness: none of its git variables (each would steer git on its own).
    for var in ["GIT_CONFIG_GLOBAL", "GIT_EXEC_PATH", "GIT_ASKPASS"] {
        sandbox.remove_env(var);
    }
    if let Ok(rg) = std::env::var("RG_BIN_PATH") {
        sandbox.set_env("RG_BIN_PATH", rg);
    }
    let workspace = sandbox.workspace().to_path_buf();
    std::fs::write(workspace.join("README.md"), format!("{MARKER}\n")).unwrap();
    let _call = step(&server, "call-git", Some(command));
    let _answer = step(&server, "answer", None);

    // The harness adds its own pager variables to every child (`TestProcess::spawn` applies `pager_env()`); `env -u`
    // takes them away again, so Fuigo starts with exactly the environment of a user's shell.
    let mut cmd = tokio::process::Command::new("env");
    for var in HARNESS_PAGER_VARS {
        cmd.args(["-u", var]);
    }
    if let Some(pager) = git_pager {
        cmd.arg(format!("GIT_PAGER={pager}"));
    }
    for (name, value) in extra {
        cmd.arg(format!("{name}={value}"));
    }
    cmd.arg(pager_binary())
        .args(["--trust", "-p", "/review", "--output-format", "json"])
        .current_dir(&workspace);
    let result = run_headless_in_sandbox(cmd, sandbox).await;
    assert!(!result.timed_out, "stderr:\n{}", result.stderr);
    let bodies = server
        .request_bodies()
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let detail = format!(
        "stdout:\n{}\nstderr:\n{}\nrequests:\n{}",
        result.stdout,
        result.stderr,
        server.request_log_summary()
    );
    (result.status.code(), bodies, detail)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_reads_the_diff_in_a_clean_env() {
    let (code, bodies, detail) = probe(None, "git --no-pager diff").await;
    assert_eq!(code, Some(0), "{detail}");
    assert!(
        bodies.contains(&format!("+{MARKER}")),
        "the diff reached the model\n{detail}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_reads_the_diff_with_an_inherited_git_pager() {
    let (code, bodies, detail) = probe(Some("less"), "git --no-pager diff").await;
    assert_eq!(code, Some(0), "{detail}");
    assert!(
        bodies.contains(&format!("+{MARKER}")),
        "the diff reached the model\n{detail}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paging_git_is_still_refused_with_an_inherited_git_pager() {
    let (code, _bodies, detail) = probe(Some("less"), "git log").await;
    assert_eq!(
        code,
        Some(3),
        "a git that may page asks, and headless refuses\n{detail}"
    );
    assert!(
        detail.contains("GIT_PAGER"),
        "the refusal names the variable\n{detail}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_reads_the_diff_with_an_inherited_lessopen() {
    let (code, bodies, detail) = probe_env(
        None,
        &[
            ("LESSOPEN", "|lesspipe %s"),
            ("LESSCLOSE", "lesspipe %s %s"),
        ],
        "git --no-pager diff",
    )
    .await;
    assert_eq!(code, Some(0), "{detail}");
    assert!(
        bodies.contains(&format!("+{MARKER}")),
        "the diff reached the model\n{detail}"
    );
}
