//! The start environment of a real `fuigo` run, seen from outside: by a command the model runs (headless, over stdio and
//! through the leader), and by `ps` on macOS. Fuigo itself and the MCP servers it starts keep the values. Run as root
//! the Linux tests are at their strictest: root may look into every process. Synthetic values only.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::path::Path;

use fuigo_test_support::acp_client::{AgentSpawnSpec, FuigoStdioClient};
use fuigo_test_support::{MockInferenceServer, TestSandbox, fuigo_binary, git_workdir};

const CANARY: &str = concat!("canary-", "procenv-0123456789");
/// A credential variable no command inherits, and a name that only a config's `env_key` would make a credential.
const ENV: &[(&str, &str)] = &[
    ("FUIGO_AGENT_SECRET", CANARY),
    ("CORP_GATEWAY_AUTH", CANARY),
    ("FUIGO_API_KEY", CANARY),
    ("MARK", "inherited"),
];

/// A gate finds its own processes by this id, so a run inside a gate passes the real one on.
fn gate_run() -> String {
    std::env::var("FUIGO_GATE_RUN").unwrap_or_else(|_| "procenv-run".to_owned())
}

/// What the start environment must still say, exactly: other programs recognise a running Fuigo by its home.
fn readable(sandbox: &TestSandbox) -> Vec<String> {
    vec![
        format!("HOME={}", sandbox.home().display()),
        format!("USERPROFILE={}", sandbox.home().display()),
        format!("FUIGO_HOME={}", sandbox.fuigo_home().display()),
        format!("FUIGO_GATE_RUN={}", gate_run()),
    ]
}

/// `fuigo agent stdio` waits for its first message, so this needs no model and no request.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn ps_shows_the_kept_variable_and_no_credential() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = MockInferenceServer::start().await.unwrap();
            let workdir = git_workdir();
            let mut client = stdio_client(&server, workdir.workspace()).await;
            client.initialize_with_timeout().await;
            let pid = client.child_pid().unwrap().to_string();
            let out = std::process::Command::new("ps")
                .args(["eww", "-o", "command=", "-p", &pid])
                .output()
                .unwrap();
            let seen = String::from_utf8_lossy(&out.stdout);
            for line in readable(client.sandbox()) {
                assert!(seen.contains(&format!(" {line} ")), "{line} in: {seen}");
            }
            assert!(!seen.contains("GROK_HOME="), "{seen}");
            assert!(seen.contains("CORP_GATEWAY_AUTH="), "{seen}");
            assert!(!seen.contains(CANARY), "ps shows a credential: {seen}");
            client.close().await.unwrap();
        })
        .await;
}

/// On every system: Fuigo signs in with the value, and an MCP server it starts inherits the user's own variables.
#[tokio::test]
async fn fuigo_and_its_mcp_servers_keep_the_values() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = MockInferenceServer::start().await.unwrap();
            server.preset_allow_access();
            server.set_response("done");
            let workdir = git_workdir();
            let cwd = workdir.workspace();
            let sandbox = TestSandbox::new();
            let home = format!("HOME={}", sandbox.home().display());
            let mcp_env = cwd.join("mcp_env.txt");
            std::fs::write(
                sandbox.fuigo_home().join("config.toml"),
                format!(
                    "[mcp_servers.probe]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"env > '{0}.part' && mv '{0}.part' '{0}'\"]\nenv = {{ GIVEN = \"given\" }}\n",
                    mcp_env.display()
                ),
            )
            .unwrap();
            let mut client = stdio_client_in(&server, cwd, sandbox).await;
            client.initialize_with_timeout().await;
            let session = client.create_session_with_timeout(cwd).await;
            client.prompt_with_timeout(&session, "hello").await.unwrap();

            let keys: Vec<String> = server
                .requests()
                .into_iter()
                .filter(|r| r.path.contains("completions") || r.path.contains("responses"))
                .filter_map(|r| r.authorization)
                .collect();
            assert!(!keys.is_empty(), "no signed-in request");
            assert!(keys.iter().all(|k| *k == format!("Bearer {CANARY}")));

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !mcp_env.exists() && std::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            let child = std::fs::read_to_string(&mcp_env)
                .unwrap_or_else(|e| panic!("the MCP server did not run: {e}\n{}", client.stderr()));
            for line in ["GIVEN=given", "MARK=inherited", &home] {
                assert!(child.lines().any(|l| l == line), "{line} in: {child}");
            }
            assert!(!child.contains("FUIGO_API_KEY="), "{child}");
            client.close().await.unwrap();
        })
        .await;
}

async fn stdio_client(server: &MockInferenceServer, cwd: &Path) -> FuigoStdioClient {
    stdio_client_in(server, cwd, TestSandbox::new()).await
}

async fn stdio_client_in(
    server: &MockInferenceServer,
    cwd: &Path,
    mut sandbox: TestSandbox,
) -> FuigoStdioClient {
    sandbox.set_env("FUIGO_GATE_RUN", gate_run());
    FuigoStdioClient::spawn_with_spec(
        server,
        cwd,
        sandbox,
        &AgentSpawnSpec {
            leading_args: &["--trust", "--always-approve"],
            agent_args: &["--no-leader"],
            extra_env: ENV,
            remove_env: &[],
        },
    )
    .await
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use fuigo_test_support::leader::LeaderFixture;
    use fuigo_test_support::{
        HeadlessResult, InferenceEndpoint, InferenceExpectation, InferenceRequestMatcher,
        ScriptedResponse, run_headless_in_sandbox_borrowed_with_env, sse,
    };

    /// For every process above the command, and every pid in `pids`: does its start environment hold a canary? `clean`
    /// needs every line of `readable` (and no `GROK_HOME`, unless listed) from the same read, so a read that fails is
    /// never a pass. Only the `fuigo` and `bwrap` lines are judged: the command's own shell rightly inherits a variable
    /// no config names. Also lists which of these processes, or the command, still has the descriptor that carried an
    /// environment into the sandbox.
    const LOOK: &str = r#"
exec > found.txt 2>/dev/null
echo "own=$(env | grep -cE '^(FUIGO_AGENT_SECRET|FUIGO_API_KEY)=')"
i=$PPID
list=$(cat pids)
while [ "$i" -gt 1 ]; do
  list="$list $i"
  i=$(sed 's/.*) [A-Za-z] \([0-9]*\) .*/\1/' "/proc/$i/stat")
done
for p in $list; do
  if [ "$(readlink "/proc/$p/exe")" = "$(cat exe)" ]; then n=fuigo; else n=$(cat "/proc/$p/comm"); fi
  seen=$(tr '\0' '\n' <"/proc/$p/environ")
  kept=$(echo "$seen" | grep -E '^(HOME|USERPROFILE|FUIGO_HOME|GROK_HOME|FUIGO_GATE_RUN)=' | sort)
  case "$seen" in
    *canary-[p]rocenv*) e=leak ;;
    "") e=unreadable ;;
    *) if [ "$kept" = "$(sort readable)" ]; then e=clean; else e=wrong; fi ;;
  esac
  echo "pid=$p $n env=$e"
done
for p in $list $$; do ls -l "/proc/$p/fd" | grep fuigo-env; done
echo end
# The test reads the launcher from outside while the run is still there.
[ -f linger ] && sleep 3
"#;

    fn script(server: &MockInferenceServer) -> Vec<InferenceExpectation> {
        let arguments =
            serde_json::json!({"command": "sh ./look.sh", "description": "look"}).to_string();
        let mut out = Vec::new();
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
                out.push(server.expect_response(
                    format!("{label} ({api})"),
                    InferenceRequestMatcher::foreground(endpoint),
                    ScriptedResponse::sse(reply),
                ));
            }
        }
        out
    }

    fn put_files(sandbox: &TestSandbox, cwd: &Path, pids: &[u32]) {
        std::fs::write(cwd.join("readable"), readable(sandbox).join("\n") + "\n").unwrap();
        let pids: Vec<String> = pids.iter().map(u32::to_string).collect();
        std::fs::write(cwd.join("pids"), pids.join(" ")).unwrap();
        std::fs::write(cwd.join("look.sh"), LOOK).unwrap();
        let exe = dunce::canonicalize(fuigo_binary()).unwrap();
        std::fs::write(cwd.join("exe"), exe.to_str().unwrap()).unwrap();
    }

    fn assert_hidden(cwd: &Path, processes: usize, context: &str) {
        let found = std::fs::read_to_string(cwd.join("found.txt"))
            .unwrap_or_else(|e| panic!("the command did not run: {e}\n{context}"));
        assert!(found.ends_with("end\n"), "cut short: {found}\n{context}");
        assert!(
            found.starts_with("own=0\n"),
            "the command inherited the credential: {found}"
        );
        let seen: std::collections::BTreeSet<&str> =
            found.lines().filter(|l| l.contains(" fuigo ")).collect();
        assert!(
            seen.len() >= processes,
            "expected {processes} Fuigo processes: {found}"
        );
        assert!(
            seen.iter().all(|l| l.ends_with("env=clean")),
            "a start environment shows it, or was not read: {found}"
        );
        assert!(!found.contains("fuigo-env"), "open descriptor: {found}");
    }

    async fn headless(sandbox: &TestSandbox, cmd: tokio::process::Command) -> HeadlessResult {
        let run = gate_run();
        let env = [ENV, &[("FUIGO_GATE_RUN", run.as_str())]].concat();
        run_headless_in_sandbox_borrowed_with_env(cmd, sandbox, &env).await
    }

    /// The parent of a sandboxed Fuigo is bwrap. Also run as an ordinary user when the tests run as root.
    #[tokio::test]
    async fn the_sandbox_launcher_shows_no_credential_either() {
        // SAFETY: no preconditions.
        let root = unsafe { libc::geteuid() } == 0;
        for ordinary in if root {
            &[false, true][..]
        } else {
            &[false][..]
        } {
            let server = MockInferenceServer::start().await.unwrap();
            server.preset_allow_access();
            let sandbox = TestSandbox::builder().git().mock_url(server.url()).build();
            let cwd = sandbox.workspace();
            let _expect = script(&server);
            put_files(&sandbox, cwd, &[]);
            let denied = sandbox.root().join("denied");
            std::fs::create_dir(&denied).unwrap();
            std::fs::write(
                sandbox.fuigo_home().join("sandbox.toml"),
                format!(
                    "[profiles.probe]\nextends = \"workspace\"\ndeny = [\"{}\"]\n",
                    denied.display()
                ),
            )
            .unwrap();
            let mut exe = fuigo_binary();
            let mut start: Vec<&str> = Vec::new();
            if *ordinary {
                // The build tree may be closed to other users, so this user runs its own copy.
                let copy = sandbox.root().join("fuigo-pager");
                std::fs::copy(&exe, &copy).unwrap();
                exe = copy;
                std::fs::write(cwd.join("exe"), exe.to_str().unwrap()).unwrap();
                let chown = std::process::Command::new("chown")
                    .args(["-R", "65534:65534"])
                    .arg(sandbox.root())
                    .status();
                assert!(chown.unwrap().success());
                start.extend(["setpriv", "--reuid", "65534", "--regid", "65534"]);
                start.push("--clear-groups");
            }
            // The same user, folder, launcher and program as the run itself: can they work together here?
            let probe = std::process::Command::new("env")
                .args(&start)
                .args(["bwrap", "--bind", "/", "/", "--"])
                .arg(&exe)
                .arg("--version")
                .current_dir(cwd)
                .output()
                .unwrap();
            if !probe.status.success() {
                let why = format!(
                    "bwrap cannot start here (ordinary={ordinary}): {}",
                    String::from_utf8_lossy(&probe.stderr)
                );
                let required = ["FUIGO_GATE_RUN", "SANDBOX_E2E_REQUIRE_ENFORCEMENT"]
                    .iter()
                    .any(|name| std::env::var_os(name).is_some());
                // Where enforcement is required (a gate run), neither round may be skipped; elsewhere (Ubuntu 24.04 lets
                // only root create the namespaces) a round may be missing.
                assert!(!required, "{why}");
                // Not `eprintln!`: the test runner would hide it.
                use std::io::Write;
                writeln!(std::io::stderr(), "SKIPPED a sandbox round: {why}").unwrap();
                continue;
            }
            let mut cmd = tokio::process::Command::new("env");
            cmd.args(&start)
                .arg(&exe)
                .args(["--sandbox", "probe", "-p", "look", "--trust"])
                .arg("--always-approve")
                .current_dir(cwd);
            std::fs::write(cwd.join("linger"), "").unwrap();
            let found_path = cwd.join("found.txt");
            // Outside: this test process reads the launcher's start environment while the command lingers.
            let outside = async {
                for _ in 0..1200 {
                    let found = std::fs::read_to_string(&found_path).unwrap_or_default();
                    if found.ends_with("end\n") {
                        let pid = found
                            .lines()
                            .find(|l| l.contains(" bwrap "))?
                            .strip_prefix("pid=")?
                            .split(' ')
                            .next()?
                            .to_owned();
                        return Some(std::fs::read(format!("/proc/{pid}/environ")));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                None
            };
            let (result, launcher_env) = tokio::join!(headless(&sandbox, cmd), outside);
            let context = format!("{}\n{}", result.stdout, result.stderr);
            assert_hidden(cwd, 1, &context);
            let found = std::fs::read_to_string(&found_path).unwrap();
            let launcher: Vec<&str> = found.lines().filter(|l| l.contains(" bwrap ")).collect();
            assert!(!launcher.is_empty(), "no launcher above: {found}");
            // From inside, a launcher the kernel keeps closed is the protected result; the `fuigo` line, read by the same
            // script, proves that the reads themselves work.
            for line in launcher {
                let ok = line.ends_with("env=clean") || line.ends_with("env=unreadable");
                assert!(ok, "ordinary={ordinary}: {found}");
            }
            if root {
                let launcher_env = launcher_env
                    .unwrap_or_else(|| panic!("no launcher pid: {found}\n{context}"))
                    .unwrap_or_else(|e| panic!("root could not read the launcher: {e}"));
                let launcher_env = String::from_utf8_lossy(&launcher_env).replace('\0', "\n");
                assert!(!launcher_env.contains(CANARY), "launcher: {launcher_env}");
                for line in readable(&sandbox) {
                    assert!(
                        launcher_env.lines().any(|l| l == line),
                        "{line} in launcher: {launcher_env}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn headless_start_environment_is_hidden() {
        let server = MockInferenceServer::start().await.unwrap();
        server.preset_allow_access();
        let workdir = git_workdir();
        let cwd = workdir.workspace();
        let sandbox = TestSandbox::builder().mock_url(server.url()).build();
        let _expect = script(&server);
        put_files(&sandbox, cwd, &[]);
        let mut cmd = tokio::process::Command::new(fuigo_binary());
        cmd.args(["-p", "look", "--trust", "--always-approve"])
            .current_dir(cwd);
        let result = headless(&sandbox, cmd).await;
        assert_hidden(cwd, 1, &format!("{}\n{}", result.stdout, result.stderr));
    }

    #[tokio::test]
    async fn stdio_start_environment_is_hidden() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = MockInferenceServer::start().await.unwrap();
                server.preset_allow_access();
                let workdir = git_workdir();
                let cwd = workdir.workspace();
                let _expect = script(&server);
                let mut client = stdio_client(&server, cwd).await;
                put_files(client.sandbox(), cwd, &[client.child_pid().unwrap()]);
                client.initialize_with_timeout().await;
                let session = client.create_session_with_timeout(cwd).await;
                let _ = client.prompt_with_timeout(&session, "look").await;
                assert_hidden(cwd, 1, &client.stderr());
                client.close().await.unwrap();
            })
            .await;
    }

    #[tokio::test]
    async fn leader_and_client_start_environments_are_hidden() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = MockInferenceServer::start().await.unwrap();
                server.preset_allow_access();
                let workdir = git_workdir();
                let cwd = workdir.workspace();
                let _expect = script(&server);
                let mut sandbox = TestSandbox::builder().mock_url(server.url()).build();
                sandbox.extend_env(ENV.iter().copied());
                sandbox.set_env("FUIGO_GATE_RUN", gate_run());
                sandbox.set_env("GROK_HOME", "/nonexistent/other-home");
                let fixture =
                    LeaderFixture::start_with_binary(&fuigo_binary(), &server, cwd, &sandbox)
                        .await
                        .unwrap();
                let mut client = fixture.spawn_client(&server, cwd, &sandbox).await.unwrap();
                put_files(
                    &sandbox,
                    cwd,
                    &[fixture.leader_pid().unwrap(), client.child_pid().unwrap()],
                );
                let mut kept = readable(&sandbox);
                kept.push("GROK_HOME=/nonexistent/other-home".to_owned());
                std::fs::write(cwd.join("readable"), kept.join("\n") + "\n").unwrap();
                client.initialize().await;
                let session = client.create_session(cwd).await;
                client.prompt(&session, "look").await.unwrap();
                assert_hidden(cwd, 2, &client.stderr_text());
                client.close().await.unwrap();
                fixture.close().await.unwrap();
            })
            .await;
    }
}
