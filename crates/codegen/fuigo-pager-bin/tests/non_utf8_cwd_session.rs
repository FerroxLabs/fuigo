//! A session can be created and continued from a folder whose name is not valid UTF-8.
#![cfg(target_os = "linux")]

use fuigo_test_support::{
    InferenceEndpoint, InferenceRequestMatcher, MockInferenceServer, ScriptedResponse, TestSandbox,
    run_headless_in_sandbox_borrowed, sse,
};
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;

fn pager_binary() -> std::path::PathBuf {
    std::env::var_os("PAGER_BINARY")
        .map(Into::into)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_fuigo-pager").into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_create_and_continue_work_from_a_non_utf8_cwd() {
    let server = MockInferenceServer::start().await.unwrap();
    server.preset_allow_access();
    server.set_response("completed");
    let sandbox = TestSandbox::builder().mock_url(server.url()).build();
    let odd = sandbox
        .workspace()
        .join(OsString::from_vec(b"bad\xffdir".to_vec()));
    std::fs::create_dir(&odd).unwrap();
    let id = "5d1c7e0a-2b3f-4c86-9a41-6e7f8a9b0c1d";
    let run = |args: &[&str]| {
        let mut cmd = tokio::process::Command::new(pager_binary());
        cmd.args(args).current_dir(&odd);
        run_headless_in_sandbox_borrowed(cmd, &sandbox)
    };
    let first = run(&[
        "-p",
        "first",
        "--session-id",
        id,
        "--trust",
        "--output-format",
        "json",
    ])
    .await;
    assert!(first.status.success(), "{}\n{}", first.stdout, first.stderr);
    let second = run(&[
        "-p",
        "second",
        "--continue",
        "--trust",
        "--output-format",
        "json",
    ])
    .await;
    assert!(
        second.status.success(),
        "{}\n{}",
        second.stdout,
        second.stderr
    );
    let json: serde_json::Value = serde_json::from_str(&second.stdout).unwrap();
    assert_eq!(json["sessionId"].as_str(), Some(id), "{}", second.stdout);
}

/// An edit of a relative file in a non-UTF-8 folder is inside the workspace: `acceptEdits` approves it and the
/// file changes in the real folder, instead of the edit being judged against the folder's lossy spelling (a
/// folder that does not exist) and refused as outside the workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relative_edit_in_a_non_utf8_cwd_is_inside_the_workspace() {
    let server = MockInferenceServer::start().await.unwrap();
    server.preset_allow_access();
    let sandbox = TestSandbox::builder().mock_url(server.url()).build();
    let odd = sandbox
        .workspace()
        .join(OsString::from_vec(b"bad\xffdir".to_vec()));
    std::fs::create_dir(&odd).unwrap();
    std::fs::write(odd.join("main.rs"), "old line\n").unwrap();
    let arguments = serde_json::json!({
        "file_path": "main.rs",
        "old_string": "old line",
        "new_string": "new line",
    })
    .to_string();
    let _expectations = [
        server.expect_response(
            "relative edit (responses)",
            InferenceRequestMatcher::foreground(InferenceEndpoint::Responses),
            ScriptedResponse::sse(sse::responses_api_reasoning_then_tool_call_events(
                "",
                "call-1",
                "search_replace",
                &arguments,
                "test-model",
            )),
        ),
        server.expect_response(
            "relative edit (chat completions)",
            InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions),
            ScriptedResponse::sse(sse::chat_completions_reasoning_then_tool_call_events(
                "",
                "call-1",
                "search_replace",
                &arguments,
                "test-model",
            )),
        ),
    ];
    let mut cmd = tokio::process::Command::new(pager_binary());
    cmd.args([
        "-p",
        "edit main.rs",
        "--trust",
        "--permission-mode",
        "acceptEdits",
        "--output-format",
        "json",
    ])
    .current_dir(&odd);
    let result = run_headless_in_sandbox_borrowed(cmd, &sandbox).await;
    assert_eq!(
        result.status.code(),
        Some(0),
        "an in-folder edit must not be refused as outside the workspace\nstdout:\n{}\nstderr:\n{}\nrequests:\n{}",
        result.stdout,
        result.stderr,
        server.request_log_summary()
    );
    assert_eq!(
        std::fs::read_to_string(odd.join("main.rs")).unwrap(),
        "new line\n",
        "the edit must land in the real folder\nrequests:\n{}",
        server.request_log_summary()
    );
}

/// Two folders whose names differ only in bytes that are not UTF-8 keep separate histories: `--continue` in one never
/// resumes the session of the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_in_a_twin_folder_never_resumes_the_other_folders_session() {
    let server = MockInferenceServer::start().await.unwrap();
    server.preset_allow_access();
    server.set_response("completed");
    let sandbox = TestSandbox::builder().mock_url(server.url()).build();
    let twin = |name: &[u8]| {
        let dir = sandbox.workspace().join(OsString::from_vec(name.to_vec()));
        std::fs::create_dir(&dir).unwrap();
        dir
    };
    let (ff, fe) = (twin(b"a\xffb"), twin(b"a\xfeb"));
    let id = "5d1c7e0a-2b3f-4c86-9a41-6e7f8a9b0c1e";
    let run = |args: &[&str], cwd: &std::path::Path| {
        let mut cmd = tokio::process::Command::new(pager_binary());
        cmd.args(args)
            .args(["--output-format", "json"])
            .current_dir(cwd);
        run_headless_in_sandbox_borrowed(cmd, &sandbox)
    };
    let first = run(&["-p", "first", "--session-id", id], &ff).await;
    assert!(first.status.success(), "{}\n{}", first.stdout, first.stderr);
    let other = run(&["-p", "second", "--continue"], &fe).await;
    assert!(
        !other.stdout.contains(id),
        "the twin folder resumed the other folder's session\n{}\n{}",
        other.stdout,
        other.stderr
    );
    let same = run(&["-p", "third", "--continue"], &ff).await;
    assert!(same.stdout.contains(id), "{}\n{}", same.stdout, same.stderr);
}
