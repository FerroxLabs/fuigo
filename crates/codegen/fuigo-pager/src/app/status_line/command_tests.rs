use super::*;

/// Any plausible row: only the test that reads `$COLUMNS` cares about the size.
const ROW: RowSize = RowSize {
    cols: 80,
    lines: 24,
};

async fn run_row(command: &str) -> String {
    row_text(run_status_command(command, &ctx(), ROW, COMMAND_TIMEOUT).await)
}

/// What a state-triggered run would paint, which is what these cases assert.
fn row_text(outcome: RunOutcome) -> String {
    match outcome {
        RunOutcome::Output(line) => line,
        RunOutcome::Failed { text, .. } => text,
    }
}

fn ctx() -> StatusLineContext {
    crate::app::status_line::test_context("/tmp")
}

#[tokio::test]
async fn script_is_handed_the_payload_on_stdin_and_the_terminal_size() {
    let script = "cat; printf '%s %s' \"$COLUMNS\" \"$LINES\"";
    let row = run_command(
        script,
        &ctx(),
        RowSize {
            cols: 137,
            lines: 24,
        },
        COMMAND_TIMEOUT,
    )
    .await
    .unwrap();

    assert!(row.contains("\"cwd\":\"/tmp\""), "got {row}");
    assert!(row.ends_with("137 24"), "got {row}");
}

/// 52.7: a script learns which turn is running (the prompt id) and when it started, so it can show elapsed time or
/// tell one turn's output from the next. Both are in the payload on stdin while a turn runs.
#[tokio::test]
async fn script_is_handed_the_running_turns_prompt_id_and_start_time() {
    let mut ctx = ctx();
    ctx.prompt_id = Some("97135ed2-71a5-4581-b959-3341bbd03e5f".to_string());
    ctx.turn = Some(fuigo_status_line::StatusLineTurn {
        started_at_ms: 1_730_000_123_456,
    });
    let row = run_command("cat", &ctx, ROW, COMMAND_TIMEOUT)
        .await
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(row.trim()).expect("the payload is JSON");
    assert_eq!(payload["prompt_id"], "97135ed2-71a5-4581-b959-3341bbd03e5f");
    assert_eq!(payload["turn"]["started_at_ms"], 1_730_000_123_456_i64);

    // Between turns both are absent, not zero or empty.
    let idle = run_command(
        "cat",
        &crate::app::status_line::test_context("/tmp"),
        ROW,
        COMMAND_TIMEOUT,
    )
    .await
    .unwrap();
    let idle: serde_json::Value = serde_json::from_str(idle.trim()).unwrap();
    assert!(
        idle.get("prompt_id").is_none() && idle.get("turn").is_none(),
        "{idle}"
    );
}

#[tokio::test]
async fn payload_past_a_pipe_buffer_survives_a_script_that_writes_first() {
    let mut ctx = ctx();
    ctx.session_name = Some("n".repeat(128 * 1024));
    // Past the 64 KiB Linux pipe buffer in both directions.
    let script = "head -c 70000 /dev/zero | tr '\\0' x; cat >/dev/null; printf done";

    let row = tokio::time::timeout(
        Duration::from_secs(5),
        run_command(script, &ctx, ROW, COMMAND_TIMEOUT),
    )
    .await
    .expect("the payload write blocked against the script's own stdout");

    assert!(row.is_ok(), "{row:?}");
}

#[tokio::test]
async fn non_zero_exit_reports_the_code_only_when_it_printed_nothing() {
    assert_eq!(run_row("exit 3").await, "[status line: exit 3]");
    assert_eq!(run_row("printf ok; exit 3").await, "ok");
}

#[tokio::test]
async fn runaway_output_is_capped_rather_than_waiting_out_the_deadline() {
    let started = Instant::now();
    let row = run_command("yes hello", &ctx(), ROW, COMMAND_TIMEOUT)
        .await
        .unwrap();
    let elapsed = started.elapsed();
    let lines: Vec<&str> = row.split('\n').collect();

    assert!(elapsed < COMMAND_TIMEOUT / 2, "took {elapsed:?}");
    assert_eq!(lines.len(), MAX_STATUS_LINE_LINES as usize);
    // A `<=` bound on the length is also satisfied by the empty string.
    assert!(lines.iter().all(|line| *line == "hello"), "got {row:?}");
}

/// Past the 64 KiB the log keeps and the 64 KiB the pipe buffers, so the script is still writing when the log has all it wants.
const STDERR_PAST_THE_CAP: &str = "printf '%300000s' '' >&2";

#[tokio::test]
async fn stderr_past_the_cap_neither_kills_the_script_nor_stalls_it() {
    let row = run_row(&format!("{STDERR_PAST_THE_CAP}; printf ok")).await;

    assert_eq!(row, "ok", "stderr is drained and never painted");
}

#[tokio::test]
async fn script_that_closes_stdout_early_still_answers() {
    // stdout reaches EOF while the script is still writing to stderr, so the drain has to keep running while we wait for the script to exit
    let row = run_row(&format!("printf ok; exec 1>&-; {STDERR_PAST_THE_CAP}")).await;

    assert_eq!(row, "ok");
}

/// The wrapper backgrounds a grandchild that touches a marker 0.5s in, long after the run should have torn the group down.
/// Returns the row and whether the grandchild lived to touch it.
async fn no_grandchild_survives(case: &str, head: &str, timeout: Duration) -> (String, bool) {
    grandchild_outcome(
        case,
        |marker| format!("{head} & (sleep 0.5; touch {marker}) & wait"),
        timeout,
    )
    .await
}

async fn grandchild_outcome(
    case: &str,
    script: impl FnOnce(&str) -> String,
    timeout: Duration,
) -> (String, bool) {
    // `case` rather than anything derived from the script: the callers run concurrently, and a shared path lets one clear the other's marker
    let marker =
        std::env::temp_dir().join(format!("status_line-group-{}-{case}", std::process::id()));
    let _ = std::fs::remove_file(&marker);
    let script = script(&marker.display().to_string());

    let row = row_text(run_status_command(&script, &ctx(), ROW, timeout).await);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let survived = marker.exists();
    let _ = std::fs::remove_file(&marker);
    (row, survived)
}

#[tokio::test]
async fn timeout_kills_the_whole_process_group() {
    let (row, survived) =
        no_grandchild_survives("timeout", "sleep 300", Duration::from_millis(150)).await;

    assert_eq!(row, "[status line: timed out]");
    assert!(!survived, "a backgrounded grandchild outlived the timeout");
}

#[tokio::test]
async fn script_that_exits_cleanly_still_loses_what_it_backgrounded() {
    // Redirected, or the background job holds stdout open and the read waits for it: the run would then end on the timeout, not on a clean exit
    let (row, survived) = grandchild_outcome(
        "clean-exit",
        |marker| format!("(sleep 0.5; touch {marker}) >/dev/null 2>&1 & printf row"),
        COMMAND_TIMEOUT,
    )
    .await;

    assert_eq!(row, "row");
    assert!(!survived, "a grandchild outlived a script that exited 0");
}

#[tokio::test]
async fn background_job_holding_stdout_does_not_hold_the_row() {
    // No redirect, so the grandchild inherits stdout and the pipe stays open for five seconds after the shell exits
    // Reading to EOF would wait for it
    let started = Instant::now();
    let row =
        row_text(run_status_command("sleep 5 & printf row", &ctx(), ROW, COMMAND_TIMEOUT).await);

    assert_eq!(row, "row");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the row waited {:?} for a pipe the script had already finished with",
        started.elapsed()
    );
}

#[tokio::test]
async fn capped_runaway_still_has_its_process_group_killed() {
    // The cap returns without a status, which is what leaves the guard armed.
    let (_, survived) = no_grandchild_survives("cap", "yes hello", COMMAND_TIMEOUT).await;

    assert!(!survived, "a grandchild outlived the capped run");
}

/// P120: a status-line command is a user-configured program; it must not inherit Fuigo's own secrets.
#[test]
fn p120_status_line_commands_do_not_inherit_fuigo_secrets() {
    use fuigo_secrets::test_probe as probe;
    const NAME: &str =
        "app::status_line::command::tests::p120_status_line_commands_do_not_inherit_fuigo_secrets";
    const REGISTERED: &str = "P120_STATUS_BEARER";
    if probe::in_parent(NAME, &[REGISTERED]) {
        return;
    }
    fuigo_tools::util::shell_env_policy::register_credential_env_names([REGISTERED]);
    let dir = probe::scratch_dir("p120-status");
    let out = dir.join("env.txt");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let row = runtime
        .block_on(run_command(
            &format!("env > '{}'; printf done", out.display()),
            &ctx(),
            ROW,
            COMMAND_TIMEOUT,
        ))
        .unwrap();
    assert_eq!(row, "done");
    let dump = std::fs::read_to_string(&out).expect("the command ran");
    probe::assert_clean(&dump, &[]);
    probe::assert_kept(&dump, REGISTERED);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Folders under a `fuigo-status-line-trust-*` temp directory are refused by the judge these tests install while they
/// hold an `untrusted` marker or are missing; every other folder is allowed, as with no judge. The command and dispatch
/// status-line tests install this same rule, so whichever install lands last serves both.
fn untrusted_root() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("fuigo-status-line-trust-{}", std::process::id()))
}

fn trust_judge(dir: &std::path::Path) -> bool {
    let ours = dir.starts_with(std::env::temp_dir())
        && dir.to_string_lossy().contains("fuigo-status-line-trust-");
    !(ours && (!dir.is_dir() || dir.join("untrusted").exists()))
}

/// A folder the installed judge refuses until its `untrusted` marker is removed (the grant).
fn untrusted_dir(case: &str) -> std::path::PathBuf {
    fuigo_tty_utils::install_repo_exec_judge(trust_judge);
    let dir = untrusted_root().join(case);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("untrusted"), "").unwrap();
    dir
}

fn canonical(dir: &std::path::Path) -> String {
    dunce::canonicalize(dir).unwrap().display().to_string()
}

#[tokio::test]
async fn untrusted_folder_runs_the_script_from_home_until_it_is_trusted() {
    let dir = untrusted_dir("command");
    let ctx = crate::app::status_line::test_context(dir.to_str().unwrap());

    let row = row_text(run_status_command("pwd -P", &ctx, ROW, COMMAND_TIMEOUT).await);
    assert_eq!(row, canonical(&fuigo_dirs::home_dir().unwrap()));

    std::fs::remove_file(dir.join("untrusted")).unwrap();
    let row = row_text(run_status_command("pwd -P", &ctx, ROW, COMMAND_TIMEOUT).await);
    assert_eq!(row, canonical(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The repository's `core.fsmonitor` program must not run while its folder is untrusted; the same script after the
/// grant runs it, which shows the marker would have been written.
#[tokio::test]
async fn git_in_the_script_runs_no_repository_program_while_untrusted() {
    for (case, git) in [
        ("fsmonitor-cwd", "git status"),
        ("fsmonitor-dash-c", "git -C \"$cwd\" status"),
    ] {
        let dir = untrusted_dir(case);
        std::fs::remove_file(dir.join("untrusted")).unwrap();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let marker = dir.join("marker");
        let hook = dir.join("fsmonitor.sh");
        let setup = format!(
            "cd '{repo}' && git init -q . && : > tracked && git add tracked \
             && printf '#!/bin/sh\\ntouch \"{marker}\"\\n' > '{hook}' && chmod +x '{hook}' \
             && git config core.fsmonitor '{hook}' && printf ready",
            repo = repo.display(),
            marker = marker.display(),
            hook = hook.display(),
        );
        assert_eq!(run_row(&setup).await, "ready");
        let _ = std::fs::remove_file(&marker);
        // The judge's marker sits in the session folder itself
        std::fs::write(repo.join("untrusted"), "").unwrap();
        let ctx = crate::app::status_line::test_context(repo.to_str().unwrap());
        let script = format!(
            "cwd=$(grep -o '\"cwd\":\"[^\"]*\"' | head -n 1 | cut -d '\"' -f 4); \
             {git} >/dev/null 2>&1; printf 'ran %s' \"$cwd\""
        );
        let ran = format!("ran {}", repo.display());

        let row = row_text(run_status_command(&script, &ctx, ROW, COMMAND_TIMEOUT).await);
        assert_eq!(row, ran, "{git}");
        assert!(
            !marker.exists(),
            "{git}: the repository's program ran while untrusted"
        );

        std::fs::remove_file(repo.join("untrusted")).unwrap();
        let row = row_text(run_status_command(&script, &ctx, ROW, COMMAND_TIMEOUT).await);
        assert_eq!(row, ran, "{git}");
        assert!(
            marker.exists(),
            "{git}: a trusted run should have run the program"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// `$HOME` can never be trusted. The test runs itself again with `HOME` set to an untrusted folder, which also lets it
/// hand the child the `GIT_*` variables a script must not inherit there.
#[test]
fn home_as_the_session_folder_runs_the_script() {
    const NAME: &str =
        "app::status_line::command::tests::home_as_the_session_folder_runs_the_script";
    const CHILD: &str = "STATUS_LINE_HOME_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = untrusted_dir("home");
        // With a relative `$FUIGO_HOME`, `GIT_DIR` must still be a path no one can create a repository at
        for fuigo_home in [None, Some("relative-home")] {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", NAME, "--nocapture"])
                .env(CHILD, "1")
                .env("HOME", &home)
                .env_remove("FUIGO_HOME")
                .env("GIT_DIR", "/inherited")
                .env("GIT_WORK_TREE", "/inherited")
                .env("GIT_COMMON_DIR", "/inherited")
                .env("GIT_INDEX_FILE", "/inherited");
            if let Some(dir) = fuigo_home {
                cmd.env("FUIGO_HOME", dir);
            }
            let child = cmd.output().unwrap();
            let out = String::from_utf8_lossy(&child.stdout);
            assert!(child.status.success() && out.contains("1 passed"), "{out}");
        }
        let _ = std::fs::remove_dir_all(&home);
        return;
    }
    fuigo_tty_utils::install_repo_exec_judge(trust_judge);
    let home = fuigo_dirs::home_dir().unwrap();
    let ctx = crate::app::status_line::test_context(home.to_str().unwrap());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let script = "pwd -P; env | grep -E '^GIT_(DIR|WORK_TREE|COMMON_DIR|INDEX_FILE)=' | sort";
    let row = row_text(runtime.block_on(run_status_command(script, &ctx, ROW, COMMAND_TIMEOUT)));
    let home = canonical(&home);
    let fuigo_home = match std::env::var_os("FUIGO_HOME") {
        Some(_) => "/dev/null".to_string(),
        None => format!("{home}/.fuigo"),
    };
    assert_eq!(
        row,
        format!("{home}\nGIT_DIR={fuigo_home}/status-line-no-repo")
    );
}

/// The `fuigo wrap` nonce answers clipboard requests for the wrapped program; a status-line script must not see it.
#[test]
fn status_line_commands_do_not_inherit_the_wrap_nonce() {
    use fuigo_secrets::test_probe as probe;
    const NAME: &str =
        "app::status_line::command::tests::status_line_commands_do_not_inherit_the_wrap_nonce";
    const NONCES: [&str; 2] = [
        crate::wrap_clipboard_image::NONCE_ENV,
        crate::wrap_clipboard_image::NONCE_ENV_LC,
    ];
    if probe::in_parent(NAME, &NONCES) {
        return;
    }
    let dir = probe::scratch_dir("status-nonce");
    let out = dir.join("env.txt");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let row = runtime
        .block_on(run_command(
            &format!("env > '{}'; printf done", out.display()),
            &ctx(),
            ROW,
            COMMAND_TIMEOUT,
        ))
        .unwrap();
    assert_eq!(row, "done");
    let dump = std::fs::read_to_string(&out).expect("the command ran");
    probe::assert_clean(&dump, &NONCES);
    let _ = std::fs::remove_dir_all(&dir);
}
