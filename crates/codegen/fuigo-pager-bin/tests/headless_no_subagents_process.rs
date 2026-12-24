//! `fuigo -p --no-subagents` and `--no-plan`, at the PROCESS boundary: the tools the model is offered.

use fuigo_test_support::{
    MockInferenceServer, TestSandbox, run_headless_in_sandbox_borrowed_with_env,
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

/// One `-p` run; returns the sorted tool names of the agent turn that carried `prompt`.
async fn offered(
    server: &MockInferenceServer,
    sandbox: &TestSandbox,
    prompt: &str,
    extra: &[&str],
) -> Vec<String> {
    offered_env(server, sandbox, prompt, extra, &[]).await
}

async fn offered_env(
    server: &MockInferenceServer,
    sandbox: &TestSandbox,
    prompt: &str,
    extra: &[&str],
    env: &[(&str, &str)],
) -> Vec<String> {
    let mut cmd = tokio::process::Command::new(pager_binary());
    cmd.args(["-p", prompt, "--trust"])
        .args(extra)
        .current_dir(sandbox.workspace());
    let run = run_headless_in_sandbox_borrowed_with_env(cmd, sandbox, env).await;
    assert!(run.status.success(), "{prompt} {extra:?}: {}", run.stderr);
    let mut names: Vec<String> = server
        .request_bodies()
        .iter()
        // Read right after the run: later runs replay this prompt as history.
        .filter(|body| body.to_string().contains(prompt))
        .filter_map(|body| body["tools"].as_array())
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| {
                    t["function"]["name"]
                        .as_str()
                        .or_else(|| t["name"].as_str())
                })
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        // The agent turn is the request with the most tools (side requests carry few or none).
        .max_by_key(Vec::len)
        .unwrap_or_else(|| panic!("no request with tools for {prompt}: {}", run.stderr));
    names.sort();
    names
}

fn spawns(names: &[String]) -> bool {
    names.iter().any(|n| n == "spawn_subagent")
}

async fn start() -> (MockInferenceServer, TestSandbox) {
    let server = MockInferenceServer::start().await.expect("mock server");
    server.preset_allow_access();
    let sandbox = TestSandbox::builder().mock_url(server.url()).build();
    (server, sandbox)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_flag_removes_only_the_subagent_tool() {
    let (server, sandbox) = start().await;
    let without = offered(&server, &sandbox, "probe-plain", &[]).await;
    assert!(spawns(&without), "{without:?}");
    let with = offered(&server, &sandbox, "probe-flag", &["--no-subagents"]).await;
    assert!(!spawns(&with), "{with:?}");
    let expected: Vec<_> = without
        .iter()
        .filter(|n| *n != "spawn_subagent")
        .cloned()
        .collect();
    assert_eq!(with, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_flag_holds_on_continue_resume_and_fork_and_lasts_one_run() {
    let (server, sandbox) = start().await;
    let id = "0199aaaa-0000-7000-8000-000000000001";
    let first = offered(&server, &sandbox, "probe-one", &["--session-id", id]).await;
    assert!(spawns(&first), "{first:?}");
    let off = "--no-subagents";
    for (prompt, extra) in [
        ("probe-two", vec!["--continue", off]),
        ("probe-three", vec!["--resume", id, off]),
        ("probe-four", vec!["--resume", id, "--fork-session", off]),
    ] {
        let names = offered(&server, &sandbox, prompt, &extra).await;
        assert!(!spawns(&names), "{prompt}: {names:?}");
    }
    let after = offered(&server, &sandbox, "probe-five", &["--resume", id]).await;
    assert!(spawns(&after), "{after:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_flag_wins_over_an_administrator_pin() {
    let (server, sandbox) = start().await;
    std::fs::write(
        sandbox.fuigo_home().join("requirements.toml"),
        "[subagents]\nenabled = true\n",
    )
    .expect("write requirements.toml");
    // The user's own config says off, so the tool is offered only if the pin is in force.
    std::fs::write(
        sandbox.fuigo_home().join("config.toml"),
        "[subagents]\nenabled = false\n",
    )
    .expect("write config.toml");
    let pinned = offered(&server, &sandbox, "probe-pinned", &[]).await;
    assert!(spawns(&pinned), "{pinned:?}");
    let with = offered(&server, &sandbox, "probe-off", &["--no-subagents"]).await;
    assert!(!spawns(&with), "{with:?}");
}

fn without_tools(names: &[String], drop: &[&str]) -> Vec<String> {
    names
        .iter()
        .filter(|n| !drop.contains(&n.as_str()))
        .cloned()
        .collect()
}

/// Name, extra args, extra env, config.toml.
type Case<'a> = (&'a str, &'a [&'a str], &'a [(&'a str, &'a str)], &'a str);

/// Every way of picking an agent: the flag removes `spawn_subagent` and that agent stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_flag_holds_with_a_picked_agent() {
    let (server, sandbox) = start().await;
    let agents = sandbox.fuigo_home().join("agents");
    std::fs::create_dir_all(&agents).expect("agents dir");
    let file = agents.join("mine.md");
    std::fs::write(
        &file,
        "---\nname: mine\ndescription: mine\n---\nprobe-custom-system-prompt\n",
    )
    .expect("write agent");
    let file = file.to_str().expect("UTF-8 path");
    let by_path = format!("[agent]\ndefinition = '{file}'\n");
    let flag_args = ["--agent", "mine"];
    let env = [("FUIGO_AGENT", "mine")];
    let cases: [Case; 4] = [
        ("flag", &flag_args, &[], ""),
        ("env", &[], &env, ""),
        ("config-name", &[], &[], "[agent]\nname = \"mine\"\n"),
        ("config-path", &[], &[], &by_path),
    ];
    for (case, args, env, config) in cases {
        std::fs::write(sandbox.fuigo_home().join("config.toml"), config).expect("write config");
        let plain = format!("probe-{case}-plain");
        let without = offered_env(&server, &sandbox, &plain, args, env).await;
        assert!(spawns(&without), "{case}: {without:?}");
        let prompt = format!("probe-{case}-off");
        let mut off = args.to_vec();
        off.push("--no-subagents");
        let with = offered_env(&server, &sandbox, &prompt, &off, env).await;
        assert_eq!(with, without_tools(&without, &["spawn_subagent"]), "{case}");
        let own_prompt = server.request_bodies().iter().any(|body| {
            let body = body.to_string();
            body.contains(&prompt) && body.contains("probe-custom-system-prompt")
        });
        assert!(own_prompt, "{case}: the picked agent was replaced");
    }
}

/// The user's own `--disallowed-tools` and `--tools` are kept beside the flags.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_flags_add_to_the_users_own_tool_flags() {
    let (server, sandbox) = start().await;
    // With no shell tool left, the two tools that only serve subagents go with `spawn_subagent`.
    let cases: [(&str, [&str; 2], &[&str]); 2] = [
        (
            "deny",
            ["--disallowed-tools", "grep"],
            &["spawn_subagent", "enter_plan_mode", "exit_plan_mode"],
        ),
        (
            "allow",
            ["--tools", "read_file,grep,task"],
            &[
                "spawn_subagent",
                "get_command_or_subagent_output",
                "kill_command_or_subagent",
            ],
        ),
    ];
    for (case, own, gone) in cases {
        let without = offered(&server, &sandbox, &format!("probe-{case}-own"), &own).await;
        assert!(spawns(&without), "{case}: {without:?}");
        let mut both = own.to_vec();
        both.extend(["--no-subagents", "--no-plan"]);
        let with = offered(&server, &sandbox, &format!("probe-{case}-both"), &both).await;
        assert_eq!(with, without_tools(&without, gone), "{case}");
    }
}

/// `--no-plan` takes away exactly the plan mode tools, from the default agent and a named one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_plan_removes_only_the_plan_mode_tools() {
    let (server, sandbox) = start().await;
    let cases: [(&str, &[&str]); 2] = [
        ("default", &[]),
        ("named", &["--agent", "fuigo-build-plan"]),
    ];
    for (case, agent) in cases {
        let plain = format!("probe-{case}-plan");
        let without = offered(&server, &sandbox, &plain, agent).await;
        for tool in ["enter_plan_mode", "exit_plan_mode", "spawn_subagent"] {
            assert!(
                without.iter().any(|n| n == tool),
                "{case} {tool}: {without:?}"
            );
        }
        let mut off = agent.to_vec();
        off.push("--no-plan");
        let with = offered(&server, &sandbox, &format!("probe-{case}-off"), &off).await;
        let gone = ["enter_plan_mode", "exit_plan_mode"];
        assert_eq!(with, without_tools(&without, &gone), "{case}");
        let again = format!("probe-{case}-again");
        let after = offered(&server, &sandbox, &again, agent).await;
        assert_eq!(after, without, "{case}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_flag_holds_in_a_new_and_a_resumed_worktree() {
    let server = MockInferenceServer::start().await.expect("mock server");
    server.preset_allow_access();
    let sandbox = TestSandbox::builder().mock_url(server.url()).git().build();
    let id = "0199aaaa-0000-7000-8000-000000000002";
    let off = "--no-subagents";
    let new = offered(
        &server,
        &sandbox,
        "probe-tree",
        &["--session-id", id, "--worktree", off],
    )
    .await;
    assert!(!spawns(&new), "{new:?}");
    let resumed = offered(
        &server,
        &sandbox,
        "probe-again",
        &["--resume", id, "--worktree", off],
    )
    .await;
    assert!(!spawns(&resumed), "{resumed:?}");
}
