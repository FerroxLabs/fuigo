use std::time::Duration;

use fuigo_test_support::{TestProcess, TestProcessConfig, TestSandbox, TestStdin, fuigo_binary};
use tokio::io::AsyncWriteExt as _;

const LAUNCHES: [&[&str]; 2] = [
    &["login", "--acp-terminal"],
    &[
        "agent",
        "--acp-registry",
        "stdio",
        "login",
        "--acp-terminal",
    ],
];
const KEY: &str = "registry-entered-test-Q8F6";

#[tokio::test]
async fn terminal_login_refuses_pipes_for_both_launches() {
    for argv in LAUNCHES {
        let sandbox = TestSandbox::new();
        let auth = sandbox.fuigo_home().join("auth.json");
        let mut cmd = tokio::process::Command::new(fuigo_binary());
        cmd.args(argv);
        let mut process = TestProcess::spawn(
            cmd,
            &sandbox,
            TestProcessConfig::new()
                .stdin(TestStdin::Piped)
                .envs([("FUIGO_API_KEY", KEY)]),
        )
        .expect("spawn non-interactive login");
        let mut pipe = process.take_stdin().expect("stdin pipe");
        let _ = pipe.write_all(format!("{KEY}\n").as_bytes()).await;
        let status = process
            .wait_with_deadline(Duration::from_secs(30))
            .await
            .expect("wait for terminal refusal")
            .expect("login waited on its stdin pipe");
        assert!(!status.success());
        assert!(process.stdout_tail().text.is_empty());
        let stderr = process.stderr_tail().text;
        assert!(stderr.contains("requires an interactive terminal"));
        assert!(!stderr.contains("Q8F6"));
        assert!(!auth.exists());
    }
}

#[cfg(unix)]
mod pty {

    use super::*;
    use fuigo_pager_pty_harness::PtyHarness;
    use fuigo_test_support::{AgentSpawnSpec, MockInferenceServer, RawStdioClient};
    use serde_json::{Value, json};

    fn launch(sandbox: &TestSandbox, argv: &[&str]) -> PtyHarness {
        PtyHarness::new_in_sandbox(
            &fuigo_binary(),
            30,
            120,
            argv,
            sandbox,
            &[("TERM", "xterm")],
            Some(sandbox.workspace()),
        )
        .expect("spawn terminal login")
    }

    fn enter_and_exit(terminal: &mut PtyHarness, input: &[u8]) -> u32 {
        assert!(
            terminal
                .wait_for_full_text("Input is hidden", Duration::from_secs(30))
                .is_ok(),
            "terminal login did not reach its hidden prompt"
        );
        terminal.inject_keys(input).expect("enter input");
        finish(terminal)
    }

    fn finish(terminal: &mut PtyHarness) -> u32 {
        let code = terminal
            .wait_for_exit_and_drain(Duration::from_secs(30), Duration::from_secs(1))
            .unwrap_or_else(|_| panic!("terminal login did not exit"));
        assert!(!String::from_utf8_lossy(terminal.raw_output()).contains("Q8F6"));
        code
    }

    #[tokio::test]
    async fn both_terminal_launches_save_explicit_input_and_reconnect() {
        for argv in LAUNCHES {
            let mock = MockInferenceServer::start().await.expect("mock provider");
            mock.preset_allow_access();
            let sandbox = TestSandbox::builder().mock_url(mock.url()).build();
            let workspace = sandbox.workspace().to_owned();
            let auth = sandbox.fuigo_home().join("auth.json");
            let mut terminal = launch(&sandbox, argv);
            assert_eq!(
                enter_and_exit(&mut terminal, format!("{KEY}\n").as_bytes()),
                0
            );
            let output = String::from_utf8_lossy(terminal.raw_output());
            assert!(output.contains(auth.to_str().expect("UTF-8 path")));
            let stored: Value = serde_json::from_slice(&std::fs::read(auth).expect("saved store"))
                .expect("auth JSON");
            assert!(
                stored["fuigo::api_key"]["key"] == KEY,
                "explicit input was not saved"
            );

            let mut client = RawStdioClient::spawn_with_spec(
                &mock,
                &workspace,
                sandbox,
                &AgentSpawnSpec {
                    agent_args: &["--acp-registry"],
                    remove_env: &["FUIGO_API_KEY", "FUIGO_CODE_API_KEY"],
                    ..AgentSpawnSpec::default()
                },
            )
            .await;
            let mut session = Value::Null;
            for (method, params) in [
                (
                    "initialize",
                    json!({"protocolVersion": 1, "clientCapabilities": {"auth": {"terminal": true}}}),
                ),
                ("authenticate", json!({"methodId": "fuigo.api_key"})),
                ("session/new", json!({"cwd": workspace, "mcpServers": []})),
            ] {
                let reply = client
                    .request(method, method, params, Duration::from_secs(30), |_| None)
                    .await;
                assert!(reply.get("error").is_none(), "{method} failed");
                if method == "initialize" {
                    assert_eq!(reply["result"]["authMethods"][0]["id"], "fuigo.api_key");
                    assert_eq!(
                        reply["result"]["_meta"]["defaultAuthMethodId"],
                        "fuigo.api_key"
                    );
                }
                if method == "session/new" {
                    session = reply["result"]["sessionId"].clone();
                    assert!(session.is_string());
                }
            }
            let reply = client
                .request(
                    "turn",
                    "session/prompt",
                    json!({"sessionId": session, "prompt": [{"type": "text", "text": "hello"}]}),
                    Duration::from_secs(30),
                    |_| None,
                )
                .await;
            assert_eq!(reply["result"]["stopReason"], "end_turn");
            let bearer = format!("Bearer {KEY}");
            assert!(
                mock.requests().iter().any(|request| {
                    request.header("x-fuigo-turn-idx").is_some()
                        && request.authorization.as_deref() == Some(bearer.as_str())
                }),
                "mock inference did not receive the saved key"
            );
            client.close().await.expect("close ACP process");
            assert!(
                client
                    .transcript()
                    .iter()
                    .all(|line| !line.contains("Q8F6"))
            );
        }
    }

    #[tokio::test]
    async fn terminal_login_exits_nonzero_on_cancel_eof_or_empty_input() {
        for input in [&b"\x03"[..], b"\x04", b"\n"] {
            let mut sandbox = TestSandbox::new();
            sandbox.set_env("FUIGO_API_KEY", KEY);
            let mut terminal = launch(&sandbox, LAUNCHES[0]);
            assert_ne!(enter_and_exit(&mut terminal, input), 0);
            let output = String::from_utf8_lossy(terminal.raw_output());
            let expected = if input == b"\x03" {
                "terminal sign-in cancelled"
            } else {
                "no key read from the terminal"
            };
            assert!(
                output.contains(expected),
                "terminal sign-in exited without its input error"
            );
            assert!(!sandbox.fuigo_home().join("auth.json").exists());
        }
    }

    #[allow(clippy::disallowed_methods, reason = "test-owned auth path fixture")]
    #[tokio::test]
    async fn terminal_login_exits_nonzero_when_storage_fails() {
        let mut sandbox = TestSandbox::new();
        // An existing store with a valid NAME_MAX basename leaves no room for the atomic temp suffix.
        let auth = sandbox
            .fuigo_home()
            .join(format!("{}.json", "a".repeat(250)));
        std::fs::write(&auth, b"{}").expect("seed existing store");
        sandbox.set_env("FUIGO_AUTH_PATH", &auth);
        let mut terminal = launch(&sandbox, LAUNCHES[0]);
        assert_ne!(
            enter_and_exit(&mut terminal, format!("{KEY}\n").as_bytes()),
            0
        );
        assert_eq!(std::fs::read(auth).expect("existing store"), b"{}");
        assert!(String::from_utf8_lossy(terminal.raw_output()).contains("could not save"));
    }

    #[allow(clippy::disallowed_methods, reason = "test-owned config fixture")]
    #[tokio::test]
    async fn terminal_login_refuses_when_config_or_policy_blocks_storage() {
        for (file, config, expected) in [
            ("config.toml", "[broken", "could not load sign-in policy"),
            (
                "config.toml",
                "[auth]\ndisable_api_key_auth = true",
                "disabled by policy",
            ),
            (
                "requirements.toml",
                "[auth]\nforce_login_team_uuid = 'a-team'",
                "disabled by policy",
            ),
            (
                "config.toml",
                "[auth]\npreferred_method = 'oidc'",
                "disabled by policy",
            ),
        ] {
            let sandbox = TestSandbox::new();
            std::fs::write(sandbox.fuigo_home().join(file), config).expect("test config");
            let mut terminal = launch(&sandbox, LAUNCHES[0]);
            assert_ne!(finish(&mut terminal), 0);
            let output = String::from_utf8_lossy(terminal.raw_output());
            assert!(
                output.contains(expected),
                "{file}: policy refusal was missing"
            );
            assert!(!output.contains("Input is hidden"));
            assert!(!sandbox.fuigo_home().join("auth.json").exists());
        }
    }

    #[tokio::test]
    async fn the_prompt_names_a_non_default_host_and_refuses_plain_http() {
        let mut sandbox = TestSandbox::new();
        sandbox.remove_env("FUIGO_API_BASE_URL");
        let mut terminal = launch(&sandbox, LAUNCHES[0]);
        assert_ne!(enter_and_exit(&mut terminal, b"\x04"), 0);
        let output = String::from_utf8_lossy(terminal.raw_output());
        assert!(
            !output.contains("set by"),
            "default endpoint must not be named"
        );

        sandbox.set_env("FUIGO_API_BASE_URL", "https://example.com/v1");
        let mut terminal = launch(&sandbox, LAUNCHES[0]);
        assert_ne!(enter_and_exit(&mut terminal, b"\x04"), 0);
        let output = String::from_utf8_lossy(terminal.raw_output());
        assert!(
            output.contains("API key for example.com (set by FUIGO_API_BASE_URL)"),
            "the prompt did not name its destination"
        );

        sandbox.set_env("FUIGO_API_BASE_URL", "http://example.com/v1");
        let mut terminal = launch(&sandbox, LAUNCHES[0]);
        assert_ne!(finish(&mut terminal), 0);
        let output = String::from_utf8_lossy(terminal.raw_output());
        assert!(output.contains("plain http"), "plain http was not refused");
        assert!(!output.contains("Input is hidden"));
        assert!(!sandbox.fuigo_home().join("auth.json").exists());
    }

    #[tokio::test]
    async fn input_queued_before_the_prompt_is_discarded() {
        let sandbox = TestSandbox::new();
        let mut terminal = launch(&sandbox, LAUNCHES[0]);
        terminal
            .inject_keys(b"queued-before-prompt-Z4M2\n")
            .expect("queue input");
        assert!(
            terminal
                .wait_for_full_text("Input is hidden", Duration::from_secs(30))
                .is_ok(),
            "terminal login did not reach its hidden prompt"
        );
        let _ = terminal.inject_keys(b"\x04");
        let code = terminal
            .wait_for_exit_and_drain(Duration::from_secs(30), Duration::from_secs(1))
            .unwrap_or_else(|_| panic!("terminal login did not exit"));
        assert_ne!(code, 0, "the queued line answered the prompt");
        assert!(!sandbox.fuigo_home().join("auth.json").exists());
    }

    #[allow(clippy::disallowed_methods, reason = "test-owned config fixture")]
    #[tokio::test]
    async fn a_requirements_policy_beats_the_old_alias_in_a_lower_layer() {
        for (requirements, config) in [
            (
                "[auth]\ndisable_api_key_auth = true",
                "[fuigo_com_config]\ndisable_api_key_auth = false",
            ),
            (
                "[auth]\npreferred_method = 'oidc'",
                "[fuigo_com_config]\npreferred_method = 'api_key'",
            ),
        ] {
            let sandbox = TestSandbox::new();
            std::fs::write(sandbox.fuigo_home().join("requirements.toml"), requirements)
                .expect("test requirements");
            std::fs::write(sandbox.fuigo_home().join("config.toml"), config).expect("test config");
            let mut terminal = launch(&sandbox, LAUNCHES[0]);
            assert_ne!(finish(&mut terminal), 0);
            let output = String::from_utf8_lossy(terminal.raw_output());
            assert!(output.contains("disabled by policy"), "{requirements}");
            assert!(!output.contains("Input is hidden"));
            assert!(!sandbox.fuigo_home().join("auth.json").exists());
        }
    }
}
