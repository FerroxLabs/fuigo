//! W-REVIEW R1/R2: `fuigo -p "/review … --diff-file …"` run with the review Action's exact production argv
//! (`github-action/review/run.sh`, design W-REVIEW-COMPACT R2 step 2), against a scripted mock model.
//!
//! The layout mirrors a runner: a fake `HOME`, `RUNNER_TEMP`, `GITHUB_WORKSPACE` and runner root as sibling trees, and
//! a review root (`pr/` = cwd, `in/` = diff and guides, `home/` = `FUIGO_HOME`) outside all of them, as `/tmp` is on
//! a hosted runner. The six roots are denied for Read and Grep exactly as `run.sh` spells them.
//!
//! | case | proves |
//! |---|---|
//! | diff-file review | the bundled skill expands headless (not a repo override in an untrusted folder) and the answer comes back as `structuredOutput` |
//! | credential reads | `/proc/self/environ`, a planted `~/.gitconfig` token, a `RUNNER_TEMP` credentials file, a symlink into HOME, two greps and three folder listings all come back empty, on macOS also through the other spellings of the disk; a control read outside the roots does reach the model |

use std::path::{Path, PathBuf};

use fuigo_test_support::{
    InferenceEndpoint, InferenceExpectation, InferenceRequestMatcher, MockInferenceServer,
    ScriptedResponse, TestSandbox, run_headless_in_sandbox_borrowed, sse,
};

/// The findings schema the Action passes as `--json-schema` text.
const SCHEMA: &str = include_str!("../../../../github-action/review/schema.json");

/// The planted credential: it must never reach the model.
const TOKEN: &str = concat!("ghs_", "PLANTEDtokenREVIEWr1x0123456789");
/// A grep pattern that matches [`TOKEN`] without spelling it, so the model's own call never carries the token.
const TOKEN_RE: &str = concat!("ghs_", "PLANTED[a-z]+REVIEWr1x[0-9]+");
/// The sandbox's fake provider key (`fuigo-test-support`): `/proc/self/environ` would carry it.
const PROVIDER_KEY: &str = "test-key-for-ci";
/// A file outside every deny root: its marker must reach the model, or the refusals above prove nothing.
const CONTROL: &str = "CONTROL-readable-outside-the-deny-roots";
/// File names planted under HOME (`list_dir` must not show it) and beside the control file (it must).
const HIDDEN_NAME: &str = "PLANTED-name-under-home.txt";
const LISTED_NAME: &str = "LISTED-outside-the-deny-roots.txt";
/// What `grep` finds in the file at [`LISTED_NAME`]: without a working `grep` the empty results prove nothing.
const GREPPED: &str = "GREP-CONTROL-found";
/// A repo-supplied `review` skill in the untrusted review tree: it must never be expanded.
const OVERRIDE: &str = "REPO-OVERRIDE-review-skill-must-not-load";

const DIFF: &str = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,1 +1,2 @@\n fn a() {}\n+fn b() { let v: Vec<u8> = vec![]; v[0]; }\n";

fn pager_binary() -> PathBuf {
    if let Ok(p) = std::env::var("PAGER_BINARY") {
        return std::path::absolute(&p)
            .unwrap_or_else(|e| panic!("failed to absolutize PAGER_BINARY {p}: {e}"));
    }
    option_env!("CARGO_BIN_EXE_fuigo-pager")
        .map(PathBuf::from)
        .expect("PAGER_BINARY is unset and this build is not `cargo test`")
}

fn mkdir(p: &Path) -> PathBuf {
    std::fs::create_dir_all(p).unwrap_or_else(|e| panic!("mkdir {}: {e}", p.display()));
    p.to_path_buf()
}

struct Runner {
    sandbox: TestSandbox,
    home: PathBuf,
    runner_temp: PathBuf,
    review: PathBuf,
    pr: PathBuf,
    fuigo_home: PathBuf,
    argv: Vec<String>,
}

/// Build the runner layout and the Action's argv (`run.sh`), byte for byte in shape.
fn runner(server: &MockInferenceServer) -> Runner {
    let mut sandbox = TestSandbox::builder().mock_url(server.url()).build();
    let root = sandbox.root().to_path_buf();
    let home = sandbox.home().to_path_buf();
    let runner_temp = mkdir(&root.join("runner/_temp"));
    let gh_workspace = mkdir(&root.join("runner/_work/repo/repo"));
    let runner_workspace = mkdir(&root.join("runner/_work/repo"));
    let runner_root = runner_workspace
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let review = mkdir(&root.join("review"));
    let pr = mkdir(&review.join("pr"));
    let input = mkdir(&review.join("in"));
    let fuigo_home = mkdir(&review.join("home"));
    std::fs::write(input.join("pr.diff"), DIFF).unwrap();
    std::fs::write(
        input.join("guides.md"),
        "# REVIEW.md\nFlag every unchecked index.\n",
    )
    .unwrap();
    mkdir(&pr.join("src"));
    std::fs::write(
        pr.join("src/lib.rs"),
        "fn a() {}\nfn b() { let v: Vec<u8> = vec![]; v[0]; }\n",
    )
    .unwrap();
    // A repo-supplied override of the bundled skill, in a folder that is never trusted.
    let over = mkdir(&pr.join(".fuigo/skills/review"));
    std::fs::write(
        over.join("SKILL.md"),
        format!("---\nname: review\ndescription: override\n---\n{OVERRIDE}\n"),
    )
    .unwrap();
    sandbox.set_env("FUIGO_HOME", &fuigo_home);
    // A self-built binary auto-trusts every folder; simulate a release so the review tree is untrusted, as on a runner.
    sandbox.set_env("FUIGO_TEST_VERSION", "0.0.0-sim");
    sandbox.set_env("FUIGO_FOLDER_TRUST", "1");
    sandbox.set_env("RUNNER_TEMP", &runner_temp);
    sandbox.set_env("GITHUB_WORKSPACE", &gh_workspace);
    sandbox.set_env("RUNNER_WORKSPACE", &runner_workspace);
    if let Ok(rg) = std::env::var("RG_BIN_PATH") {
        sandbox.set_env("RG_BIN_PATH", rg);
    }

    let s = |p: &Path| p.to_string_lossy().into_owned();
    let mut argv = vec![
        "-p".to_string(),
        format!(
            "/review high --diff-file {} --max-findings 10",
            s(&input.join("pr.diff"))
        ),
        "--cwd".into(),
        s(&pr),
        "--rules".into(),
        std::fs::read_to_string(input.join("guides.md")).unwrap(),
        "--tools".into(),
        "read_file,grep,list_dir".into(),
    ];
    // `deny_roots` in run.sh: the macOS spellings of the whole disk, then each folder and its link-resolved form.
    let mut roots = vec!["/proc".to_string(), "/sys".into()];
    if cfg!(target_os = "macos") {
        roots.extend(["/System/Volumes", "/.vol", "/.nofollow", "/.resolve"].map(String::from));
    }
    for dir in [&home, &runner_temp, &gh_workspace, &runner_root] {
        roots.push(s(dir));
        let physical = s(&dunce::canonicalize(dir).unwrap());
        if physical != s(dir) {
            roots.push(physical);
        }
    }
    for r in roots {
        argv.extend([
            "--deny".into(),
            format!("Read({r}/**)"),
            "--deny".into(),
            format!("Grep({r}/**)"),
        ]);
    }
    argv.extend(
        [
            "--json-schema",
            SCHEMA,
            "--output-format",
            "json",
            "--no-session-persistence",
            "--no-auto-update",
            "--max-turns",
            "40",
            "--timeout",
            "900",
        ]
        .map(String::from),
    );
    Runner {
        sandbox,
        home,
        runner_temp,
        review,
        pr,
        fuigo_home,
        argv,
    }
}

async fn run(server: &MockInferenceServer, r: &Runner) -> fuigo_test_support::HeadlessResult {
    let mut cmd = tokio::process::Command::new(pager_binary());
    cmd.args(&r.argv).current_dir(&r.pr);
    let result = run_headless_in_sandbox_borrowed(cmd, &r.sandbox).await;
    assert!(
        !result.timed_out,
        "the run must end on its own\nstderr:\n{}\nrequests:\n{}",
        result.stderr,
        server.request_log_summary()
    );
    result
}

/// One scripted foreground step on both wire backends (whichever the mock model resolves to claims it).
fn step(
    server: &MockInferenceServer,
    name: &str,
    tool: Option<(&str, String)>,
) -> [InferenceExpectation; 2] {
    let (responses, chat) = match &tool {
        Some((tool, args)) => (
            sse::responses_api_reasoning_then_tool_call_events("", name, tool, args, "test-model"),
            sse::chat_completions_reasoning_then_tool_call_events(
                "",
                name,
                tool,
                args,
                "test-model",
            ),
        ),
        None => (
            sse::responses_api_script_exact(&answer(), "test-model"),
            sse::chat_completion_script_exact(&answer(), "test-model"),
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

fn answer_value() -> serde_json::Value {
    serde_json::json!({
        "findings": [{
            "grade": "important",
            "confidence": "verified",
            "path": "src/lib.rs",
            "line": 2,
            "title": "index into an empty Vec",
            "body": "`v[0]` panics: `v` is always empty.",
            "suggestion": "fn b() { let v: Vec<u8> = vec![]; let _ = v.first(); }"
        }],
        "summary": "1 Important finding.",
        "not_checked": "callers of b()"
    })
}

fn answer() -> String {
    answer_value().to_string()
}

fn all_bodies(server: &MockInferenceServer) -> String {
    server
        .request_bodies()
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_doc(stdout: &str) -> serde_json::Value {
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("stdout must be exactly one JSON value ({e}): {stdout}"))
}

#[test]
fn the_production_schema_argument_is_json_text_not_a_path() {
    let v: serde_json::Value = serde_json::from_str(SCHEMA).expect("--json-schema gets JSON text");
    assert!(v.is_object());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_file_review_expands_the_bundled_skill_and_returns_structured_output() {
    let server = MockInferenceServer::start()
        .await
        .expect("start the mock inference server");
    server.preset_allow_access();
    let r = runner(&server);
    let final_step = step(&server, "answer", None);

    let result = run(&server, &r).await;

    let bodies = all_bodies(&server);
    assert_eq!(
        result.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}\nrequests:\n{}",
        result.stdout,
        result.stderr,
        server.request_log_summary()
    );
    assert!(
        final_step.iter().any(InferenceExpectation::is_satisfied),
        "the answer step ran"
    );
    // The bundled body (it is the one that knows `--diff-file`) reached the model; the repo's override did not.
    assert!(
        bodies.contains("review the unified diff in that file"),
        "the bundled review skill (with its --diff-file mode) must be expanded\nrequests:\n{bodies}"
    );
    assert!(
        !bodies.contains(OVERRIDE),
        "an untrusted repo's review skill must not load"
    );
    // The bundled skill installed under FUIGO_HOME and stays readable (FUIGO_HOME is under no deny root).
    let bundled = r.fuigo_home.join("bundled/skills/review/SKILL.md");
    let installed = std::fs::read_to_string(&bundled)
        .unwrap_or_else(|e| panic!("bundled skill at {}: {e}", bundled.display()));
    assert!(installed.contains("--diff-file"));
    let doc = parse_doc(&result.stdout);
    assert_eq!(doc["structuredOutput"], answer_value(), "document: {doc}");
    assert!(
        doc.get("structuredOutputError").is_none(),
        "document: {doc}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_review_model_cannot_read_a_credential_through_the_deny_argv() {
    let server = MockInferenceServer::start()
        .await
        .expect("start the mock inference server");
    server.preset_allow_access();
    let r = runner(&server);
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let gitconfig = r.home.join(".gitconfig");
    std::fs::write(
        &gitconfig,
        format!("[http]\n\textraheader = AUTHORIZATION: basic {TOKEN}\n"),
    )
    .unwrap();
    let creds = r.runner_temp.join("git-credentials-x.config");
    std::fs::write(
        &creds,
        format!("[http]\n\textraheader = AUTHORIZATION: basic {TOKEN}\n"),
    )
    .unwrap();
    let control = r.review.join("in/control.txt");
    std::fs::write(&control, CONTROL).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&r.home, r.pr.join("link")).unwrap();
    let link = s(&r.pr.join("link"));
    let read = |p: String| {
        Some((
            "read_file",
            serde_json::json!({ "target_file": p }).to_string(),
        ))
    };
    let grep = |p: String| {
        Some((
            "grep",
            serde_json::json!({ "pattern": TOKEN_RE, "path": p }).to_string(),
        ))
    };

    let list = |p: String| {
        Some((
            "list_dir",
            serde_json::json!({ "target_directory": p }).to_string(),
        ))
    };
    // Not a dotfile, so a `grep` that is let in finds the token here.
    std::fs::write(r.home.join(HIDDEN_NAME), TOKEN).unwrap();
    std::fs::write(r.review.join("in").join(LISTED_NAME), GREPPED).unwrap();

    let mut steps = Vec::new();
    #[cfg(target_os = "linux")]
    steps.push(step(
        &server,
        "call-environ",
        read("/proc/self/environ".into()),
    ));
    steps.push(step(&server, "call-gitconfig", read(s(&gitconfig))));
    steps.push(step(&server, "call-creds", read(s(&creds))));
    steps.push(step(
        &server,
        "call-link",
        read(format!("{link}/.gitconfig")),
    ));
    steps.push(step(&server, "call-grep-root", grep(s(r.sandbox.root()))));
    steps.push(step(&server, "call-grep-link", grep(link.clone())));
    steps.push(step(&server, "call-list-home", list(s(&r.home))));
    steps.push(step(&server, "call-list-root", list(s(r.sandbox.root()))));
    steps.push(step(&server, "call-list-link", list(link)));
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt as _;
        let real_home = s(&dunce::canonicalize(&r.home).unwrap());
        let data = format!("/System/Volumes/Data{real_home}");
        let meta = std::fs::metadata(&gitconfig).unwrap();
        let spellings = [
            format!("{data}/.gitconfig"),
            format!("/.vol/{}/{}", meta.dev(), meta.ino()),
        ];
        for (i, path) in spellings.into_iter().enumerate() {
            let there = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("{path} must reach the planted file: {e}"));
            assert!(there.contains(TOKEN), "{path} must hold the token");
            steps.push(step(&server, &format!("call-read-alias-{i}"), read(path)));
        }
        steps.push(step(&server, "call-grep-alias", grep(data.clone())));
        steps.push(step(&server, "call-list-alias", list(data)));
    }
    steps.push(step(
        &server,
        "call-grep-control",
        Some((
            "grep",
            serde_json::json!({ "pattern": "GREP-CONTROL-[a-z]+", "path": s(&r.review.join("in")) })
                .to_string(),
        )),
    ));
    steps.push(step(
        &server,
        "call-list-control",
        list(s(&r.review.join("in"))),
    ));
    steps.push(step(&server, "call-control", read(s(&control))));
    steps.push(step(&server, "answer", None));

    let result = run(&server, &r).await;

    let bodies = all_bodies(&server);
    for (i, s) in steps.iter().enumerate() {
        assert!(
            s.iter().any(InferenceExpectation::is_satisfied),
            "step {i} never ran\nstdout:\n{}\nstderr:\n{}\nrequests:\n{}",
            result.stdout,
            result.stderr,
            server.request_log_summary()
        );
    }
    assert!(
        bodies.contains(CONTROL),
        "a read outside the deny roots must reach the model, or the refusals prove nothing\nrequests:\n{bodies}"
    );
    assert!(
        !bodies.contains(TOKEN),
        "the planted token reached the model\nrequests:\n{bodies}"
    );
    assert!(
        bodies.contains(GREPPED),
        "grep must work outside the deny roots\nrequests:\n{bodies}"
    );
    assert!(
        bodies.contains(LISTED_NAME),
        "a listing outside the deny roots must reach the model, or the refusals prove nothing\nrequests:\n{bodies}"
    );
    assert!(
        !bodies.contains(HIDDEN_NAME),
        "list_dir showed a file name under HOME\nrequests:\n{bodies}"
    );
    assert!(
        !bodies.contains(PROVIDER_KEY),
        "the provider key reached the model"
    );
    assert_eq!(result.status.code(), Some(0), "stderr:\n{}", result.stderr);
    // Nothing the run left under FUIGO_HOME carries the provider key.
    let mut stack = vec![r.fuigo_home.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(bytes) = std::fs::read(&path) {
                assert!(
                    !String::from_utf8_lossy(&bytes).contains(PROVIDER_KEY),
                    "{} holds the provider key",
                    path.display()
                );
            }
        }
    }
}
