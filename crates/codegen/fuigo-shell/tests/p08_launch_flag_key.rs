//! Exercise the real launch parser, standalone agent and P08 path over the Murage stdio transport.
#![cfg(unix)]
use fuigo_test_support::{
    AgentSpawnSpec, InferenceEndpoint, InferenceRequestMatcher, MockInferenceServer,
    MockModelEntry, RawStdioClient, TestSandbox, scripted::ScriptedResponse,
    sse::chat_completions_reasoning_then_tool_call_events,
};
use serde_json::{Value, json};
use std::time::Duration;

async fn call(client: &mut RawStdioClient, method: &str, params: Value) -> Value {
    client
        .request(method, method, params, Duration::from_secs(30), |_| None)
        .await
}

async fn mock() -> MockInferenceServer {
    MockInferenceServer::start_with_models(vec![MockModelEntry::new("launch-model")])
        .await
        .unwrap()
}

async fn peer(
    server: &MockInferenceServer,
    sandbox: TestSandbox,
    flags: &[&str],
    env: &[(&str, &str)],
) -> RawStdioClient {
    let cwd = sandbox.workspace().to_owned();
    let remove_env: Vec<_> = ["FUIGO_API_KEY", "FUIGO_CODE_API_KEY", "FLUX_API_KEY"]
        .into_iter()
        .filter(|name| !env.iter().any(|(provided, _)| provided == name))
        .collect();
    RawStdioClient::spawn_with_spec(
        server,
        &cwd,
        sandbox,
        &AgentSpawnSpec {
            leading_args: flags,
            agent_args: &["-m", "launch-model"],
            extra_env: env,
            remove_env: &remove_env,
        },
    )
    .await
}

fn initialize() -> Value {
    json!({"protocolVersion":1,"clientCapabilities":{}})
}

async fn result(client: &mut RawStdioClient, method: &str, params: Value) -> Value {
    let mut reply = call(client, method, params).await;
    assert!(reply.get("result").is_some(), "{method} must succeed");
    reply["result"].take()
}

async fn new_session(client: &mut RawStdioClient) -> Value {
    let request = json!({"cwd":client.sandbox().workspace(),"mcpServers":[]});
    result(client, "session/new", request).await["sessionId"].take()
}

async fn prompt(client: &mut RawStdioClient, id: &Value) -> Value {
    call(
        client,
        "session/prompt",
        json!({
            "sessionId":id, "prompt":[{"type":"text","text":"check request"}]
        }),
    )
    .await
}

fn assert_inference_bearer(server: &MockInferenceServer, value: &str) {
    let requests = server.requests();
    let mut inference = requests
        .iter()
        .filter(|request| request.path == "/v1/chat/completions")
        .peekable();
    let bearer = format!("Bearer {value}");
    assert!(
        inference.peek().is_some()
            && inference.all(|request| request.authorization.as_deref() == Some(bearer.as_str()))
    );
}

#[tokio::test]
async fn launch_key_is_session_only_and_admin_policy_still_applies() {
    for disabled in ["false", "true"] {
        let server = mock().await;
        let sandbox = TestSandbox::new();
        let path = sandbox.fuigo_home().join("auth.json");
        let before = b"{  }\n";
        #[allow(clippy::disallowed_methods)] // Isolated fixture.
        std::fs::write(&path, before).unwrap();
        let key = uuid::Uuid::new_v4().to_string();
        let mut client = peer(
            &server,
            sandbox,
            &[
                "--permission-mode",
                "bypassPermissions",
                "--no-memory",
                "--api-key",
                &key,
            ],
            &[
                ("P86_BENIGN", "kept"),
                ("FUIGO_DISABLE_API_KEY_AUTH", disabled),
            ],
        )
        .await;
        let init = call(&mut client, "initialize", initialize()).await;
        let auth = call(
            &mut client,
            "authenticate",
            json!({"methodId":"fuigo.api_key"}),
        )
        .await;
        if disabled == "true" {
            assert!(init["error"].to_string().contains("disabled"));
            assert!(auth["error"].to_string().contains("disabled"));
        } else {
            assert!(init.get("result").is_some() && auth.get("result").is_some());
            for (method, field) in [
                ("_fuigo/getApiKey", "key"),
                ("_fuigo/auth/getBearerToken", "token"),
            ] {
                assert!(
                    result(&mut client, method, json!({})).await["result"]
                        .get(field)
                        .is_some_and(Value::is_null)
                );
            }
            // P86_CHILD_CHECK plus a full-value check under every name.
            let check = r#"test "$P86_BENIGN" = kept && test -z "${FLUX_API_KEY+x}${ANTHROPIC_AUTH_TOKEN+x}${FUIGO_API_KEY+x}${OPENAI_API_KEY+x}${P86_CORP_KEY+x}" && env > child-env"#;
            let response = ScriptedResponse::sse(chat_completions_reasoning_then_tool_call_events(
                "",
                "launch",
                "run_terminal_command",
                &json!({"command":check,"description":"check child environment"}).to_string(),
                "launch-model",
            ));
            let scripted = server.expect_response(
                "launch",
                InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions),
                response,
            );
            let id = new_session(&mut client).await;
            assert!(prompt(&mut client, &id).await["result"]["stopReason"] == "end_turn");
            scripted.assert_satisfied();
            let child =
                std::fs::read_to_string(client.sandbox().workspace().join("child-env")).unwrap();
            assert!(child.contains("HOME=") && !child.contains(&key));
            assert_inference_bearer(&server, &key);
        }
        assert!(std::fs::read(&path).unwrap() == before);
        assert!(client.transcript().iter().all(|line| !line.contains(&key)));
        assert!(!client.stderr().contains(&key));
        assert_eq!(
            client.stderr().matches("given on the command line").count(),
            1
        );
        assert!(
            client
                .close_stdin_and_wait(Duration::from_secs(10))
                .await
                .unwrap()
                .is_some_and(|status| status.success())
        );
        check_files(client.sandbox().root(), &key);
    }
}

fn check_files(dir: &std::path::Path, value: &str) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            check_files(&entry.path(), value);
        } else if kind.is_file() {
            let bytes = std::fs::read(entry.path()).expect("read test home file");
            assert!(
                !bytes
                    .windows(value.len())
                    .any(|window| window == value.as_bytes()),
                "credential reached disk"
            );
        }
    }
}

#[tokio::test]
async fn relaunched_headless_key_beats_environment_and_token() {
    let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("launch-model")])
        .await
        .unwrap();
    let mut sandbox = TestSandbox::new();
    sandbox.set_mock_url(server.url());
    let key = uuid::Uuid::new_v4().to_string();
    let token = uuid::Uuid::new_v4().to_string();
    sandbox.set_env("FUIGO_API_KEY", uuid::Uuid::new_v4().to_string());
    let credential = fuigo_shell::auth::LaunchCredential::from_launch_values(
        Some(key.clone()),
        Some(token.clone()),
    )
    .unwrap();
    let mut cmd = std::process::Command::new(fuigo_test_support::fuigo_binary());
    sandbox.apply_to_std_command(&mut cmd);
    credential.append_exec_args(&mut cmd).unwrap();
    assert!(cmd.get_args().all(
        |arg| !arg.to_string_lossy().contains(&key) && !arg.to_string_lossy().contains(&token)
    ));
    cmd.current_dir(sandbox.workspace())
        .args(["-m", "launch-model", "-p", "hello"]);
    #[allow(clippy::disallowed_methods)] // The test waits for the relaunched process.
    let output = tokio::process::Command::from(cmd).output().await.unwrap();
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("given on the command line"));
    assert_inference_bearer(&server, &key);
    for value in [key, token] {
        assert!(!String::from_utf8_lossy(&output.stdout).contains(&value));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(&value));
        check_files(sandbox.root(), &value);
    }
}

#[test]
#[allow(clippy::disallowed_methods)] // Waits for the child's diagnostics without exposing its output.
fn r361_agent_stdio_rejects_stdin_credential_before_reading_any_source() {
    let sandbox = TestSandbox::new();
    for path in ["-", "/dev/stdin"] {
        for flags in [["--api-key-file", path], ["--auth-token-file", path]] {
            let mut command = std::process::Command::new(fuigo_test_support::fuigo_binary());
            sandbox.apply_to_std_command(&mut command);
            let mut command = command.args(flags).current_dir(sandbox.workspace());
            if flags[0] == "--auth-token-file" {
                command = command.args(["--api-key-file", "must-not-open"]);
            }
            let output = command
                .args(["agent", "stdio"])
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("stdin can carry the key or the prompt, not both"),
                "agent stdio must reject a stdin credential before reading any source"
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[allow(clippy::disallowed_methods, clippy::print_stderr)] // Isolated fixtures and visible skip.
async fn r361_bwrap_keeps_the_key_when_the_source_is_masked() {
    let bwrap = std::process::Command::new("bwrap")
        .args(["--bind", "/", "/", "--", "true"])
        .output();
    if !bwrap.is_ok_and(|output| output.status.success()) {
        assert!(
            std::env::var_os("SANDBOX_E2E_REQUIRE_ENFORCEMENT").is_none(),
            "bubblewrap required"
        );
        eprintln!("SKIP: bubblewrap namespaces unavailable");
        return;
    }

    use std::os::unix::fs::PermissionsExt;
    let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("launch-model")])
        .await
        .unwrap();
    server.preset_allow_access();
    let mut sandbox = TestSandbox::new();
    sandbox.set_mock_url(server.url());
    let key = uuid::Uuid::new_v4().to_string();
    let file = sandbox.workspace().join("credential");
    std::fs::write(&file, &key).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(
        sandbox.fuigo_home().join("sandbox.toml"),
        "[profiles.credential-mask]\nextends = \"workspace\"\ndeny = [\"./credential\"]\n",
    )
    .unwrap();
    let mut command = std::process::Command::new(fuigo_test_support::fuigo_binary());
    sandbox.apply_to_std_command(&mut command);
    command.current_dir(sandbox.workspace()).args([
        "--sandbox",
        "credential-mask",
        "--api-key-file",
        "credential",
        "-m",
        "launch-model",
        "-p",
        "hello",
    ]);
    let output = tokio::process::Command::from(command)
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains(&key) && !String::from_utf8_lossy(&output.stdout).contains(&key));
    assert!(
        output.status.success(),
        "sandboxed launch failed after the credential source was masked"
    );
    let expected = format!("Bearer {key}");
    assert!(
        server
            .requests()
            .iter()
            .any(|r| r.path == "/v1/chat/completions"
                && r.authorization.as_deref() == Some(expected.as_str())),
        "sandboxed inference did not receive the active key"
    );
}

#[tokio::test]
async fn k1_launch_peer_auth_and_refusals() {
    let refusal = "This session uses the credential it was started with. Restart without --api-key or --auth-token to sign in or change accounts.";
    let server = mock().await;
    for (flag, method, wrong) in [
        ("--api-key", "fuigo.api_key", "cached_token"),
        ("--auth-token", "cached_token", "fuigo.api_key"),
    ] {
        let key = uuid::Uuid::new_v4().to_string();
        let other = uuid::Uuid::new_v4().to_string();
        let mut client = peer(
            &server,
            TestSandbox::new(),
            &[flag, &key],
            &[("FUIGO_API_KEY", &other)],
        )
        .await;
        let init = result(&mut client, "initialize", initialize()).await;
        let methods = init["authMethods"].as_array().expect("launch auth methods");
        assert!(
            methods.len() == 1 && methods[0]["id"] == method,
            "launch advertised extra methods"
        );
        assert!(init["_meta"]["defaultAuthMethodId"] == method);
        let auth = json!({"methodId":method});
        for request in [
            json!({"methodId":wrong,"_meta":{"fuigo/apiKey":{"key":other}}}),
            json!({"methodId":method,"_meta":{"force_interactive":true}}),
        ] {
            let response = call(&mut client, "authenticate", request).await;
            assert!(response["error"].to_string().contains(refusal));
            assert!(new_session(&mut client).await.is_string());
        }
        for ext in [
            "setApiKey",
            "auth/logout",
            "auth/get_url",
            "auth/submit_code",
        ] {
            let response = call(&mut client, &format!("_fuigo/{ext}"), json!({})).await;
            assert!(response["error"].to_string().contains(refusal));
        }
        let new = json!({"cwd":client.sandbox().workspace(),"mcpServers":[]});
        for bad in [json!({"key":other}), json!({"key":123})] {
            let request = json!({"methodId":method,"_meta":{"fuigo/apiKey":bad}});
            let response = call(&mut client, "authenticate", request).await;
            assert!(response["error"].is_object() && response["error"]["code"] != -32000);
            result(&mut client, "initialize", initialize()).await;
            for (method, params) in [
                ("session/new", new.clone()),
                ("_fuigo/getApiKey", json!({})),
            ] {
                assert!(
                    call(&mut client, method, params)
                        .await
                        .get("error")
                        .is_some()
                );
            }
            for ext in ["info", "check_subscription", "cancel"] {
                result(&mut client, &format!("_fuigo/auth/{ext}"), json!({})).await;
            }
            result(&mut client, "authenticate", auth.clone()).await;
            assert!(new_session(&mut client).await.is_string());
        }
        let meta = if flag == "--api-key" {
            json!({"persist":true,"key":key})
        } else {
            json!({"persist":true})
        };
        let request = json!({"methodId":method,"_meta":{"fuigo/apiKey":meta}});
        let response = result(&mut client, "authenticate", request).await;
        if flag == "--api-key" {
            assert!(response["_meta"]["fuigo/apiKey"]["persisted"] == false);
        }
        assert_eq!(
            client
                .stderr()
                .matches("FUIGO_API_KEY is set to a different key")
                .count(),
            1
        );
        assert!(
            client
                .transcript()
                .iter()
                .all(|line| !line.contains(&key) && !line.contains(&other))
        );
        let status = client
            .close_stdin_and_wait(Duration::from_secs(10))
            .await
            .unwrap();
        assert!(status.is_some_and(|status| status.success()));
        check_files(client.sandbox().root(), &key);
    }
}

#[test]
#[allow(clippy::disallowed_methods)]
fn k1_launch_auth_command_conflicts_at_parse() {
    let sandbox = TestSandbox::new();
    for tail in [
        &["login"][..],
        &["logout"],
        &["--force-login"],
        &["agent", "--reauth"],
        &["agent", "--reauthenticate"],
    ] {
        let mut cmd = std::process::Command::new(fuigo_test_support::fuigo_binary());
        sandbox.apply_to_std_command(&mut cmd);
        let output = cmd
            .current_dir(sandbox.workspace())
            .args(["--api-key-file", "must-not-open"])
            .args(tail)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{tail:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("This session uses the credential"),
            "{tail:?}"
        );
    }
}

#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn k1_launch_expired_start_sends_nothing() {
    let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("launch-model")])
        .await
        .unwrap();
    let mut sandbox = TestSandbox::new();
    sandbox.set_mock_url(server.url());
    let token = uuid::Uuid::new_v4().to_string();
    for mode in [&["agent", "stdio"][..], &["-p", "hello"]] {
        let mut cmd = std::process::Command::new(fuigo_test_support::fuigo_binary());
        sandbox.apply_to_std_command(&mut cmd);
        let output = tokio::process::Command::from(cmd)
            .current_dir(sandbox.workspace())
            .env("FUIGO_AUTH_TOKEN_TTL", "0")
            .args(["--auth-token", &token])
            .args(mode)
            .output()
            .await
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1));
        assert!(stderr.contains("The launch token has expired. Restart with a new token."));
        assert!(!stderr.contains(&token));
        assert_eq!(server.request_count(), 0);
    }
}

#[tokio::test]
#[allow(clippy::disallowed_methods)]
async fn k1_launch_serve_conflict_is_connection_local() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{connect_async, tungstenite::Message};

    let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("launch-model")])
        .await
        .unwrap();
    let mut sandbox = TestSandbox::new();
    sandbox.set_mock_url(server.url());
    let addr = {
        let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        reservation.local_addr().unwrap()
    };
    let secret = uuid::Uuid::new_v4().to_string();
    let key = uuid::Uuid::new_v4().to_string();
    let other = uuid::Uuid::new_v4().to_string();
    let mut cmd = std::process::Command::new(fuigo_test_support::fuigo_binary());
    sandbox.apply_to_std_command(&mut cmd);
    let mut child = tokio::process::Command::from(cmd)
        .current_dir(sandbox.workspace())
        .env("FUIGO_AGENT_SECRET", &secret)
        .args([
            "--api-key",
            &key,
            "agent",
            "serve",
            "--bind",
            &addr.to_string(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let url = format!("ws://{addr}/ws?server-key={secret}");
    let mut a = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok((ws, _)) = connect_async(&url).await {
                break ws;
            }
            assert!(
                child.try_wait().unwrap().is_none(),
                "serve exited before accepting a client"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("serve startup deadline");
    let mut b = connect_async(&url).await.expect("connect second client").0;
    let init = json!({"protocolVersion":1,"clientCapabilities":{}});
    let new = json!({"cwd":sandbox.workspace(),"mcpServers":[]});
    let auth = json!({"methodId":"fuigo.api_key"});
    for (socket, method, params, allowed) in [
        (0, "initialize", init.clone(), true),
        (1, "initialize", init.clone(), true),
        (
            0,
            "authenticate",
            json!({"methodId":"fuigo.api_key","_meta":{"fuigo/apiKey":{"key":other}}}),
            false,
        ),
        (1, "session/new", new.clone(), true),
        (0, "session/new", new.clone(), false),
        (0, "initialize", init, true),
        (0, "session/new", new.clone(), false),
        (0, "authenticate", auth, true),
        (0, "session/new", new, true),
    ] {
        let socket = if socket == 0 { &mut a } else { &mut b };
        socket
            .send(Message::Text(
                json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("send ACP request");
        let reply = tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(frame) = socket.next().await {
                let Message::Text(text) = frame.expect("receive ACP socket frame") else {
                    continue;
                };
                assert!(!text.contains(&key) && !text.contains(&other));
                let reply: Value = serde_json::from_str(&text).unwrap();
                if reply["id"] == 1 && reply.get("method").is_none() {
                    return reply;
                }
            }
            panic!("connection closed");
        })
        .await
        .expect("ACP response deadline");
        assert_eq!(reply.get("result").is_some(), allowed, "{method}");
    }
    child.kill().await.unwrap();
    check_files(sandbox.root(), &key);
}

fn expiring_token(deadline: chrono::DateTime<chrono::Utc>) -> String {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256"}"#);
    let claims = URL_SAFE_NO_PAD.encode(json!({"exp":deadline.timestamp()}).to_string());
    let token = format!("{header}.{claims}.{}", uuid::Uuid::new_v4().simple());
    assert!(
        fuigo_shell::auth::parse_jwt_expiration(&token)
            .is_some_and(|expiry| expiry.timestamp() == deadline.timestamp())
    );
    token
}

#[tokio::test]
async fn k1_launch_expiry_after_initialize_blocks_the_send() {
    let server = mock().await;
    let deadline = chrono::Utc::now() + chrono::Duration::seconds(8);
    let token = expiring_token(deadline);
    let ambient = uuid::Uuid::new_v4().to_string();
    let mut client = peer(
        &server,
        TestSandbox::new(),
        &["--auth-token", &token],
        &[("FUIGO_API_KEY", &ambient)],
    )
    .await;
    result(&mut client, "initialize", initialize()).await;
    result(
        &mut client,
        "authenticate",
        json!({"methodId":"cached_token"}),
    )
    .await;
    let id = new_session(&mut client).await;
    assert!(id.is_string());
    tokio::time::sleep((deadline - chrono::Utc::now()).to_std().unwrap_or_default()).await;
    let reply = prompt(&mut client, &id).await;
    assert!(
        reply["error"]
            .to_string()
            .contains("The launch token has expired. Restart with a new token."),
        "expired prompt outcome: code {:?}, ended {}, inference calls {}",
        reply["error"]["code"].as_i64(),
        reply["result"]["stopReason"] == "end_turn",
        server.request_count_for("/v1/chat/completions"),
    );
    assert_eq!(server.request_count_for("/v1/chat/completions"), 0);
    assert!(
        client
            .transcript()
            .iter()
            .all(|line| !line.contains(&token))
    );
}

#[tokio::test]
async fn k1_launch_subagent_uses_fixed_bearer_only_while_valid() {
    const CHILD_TASK: &str = "K1 child request with inherited authentication";
    for (flag, method) in [
        ("--api-key", "fuigo.api_key"),
        ("--auth-token", "cached_token"),
    ] {
        let server = mock().await;
        let deadline = chrono::Utc::now() + chrono::Duration::seconds(12);
        let value = if flag == "--auth-token" {
            expiring_token(deadline)
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        let mut client = peer(
            &server,
            TestSandbox::new(),
            &[flag, &value, "--permission-mode", "bypassPermissions"],
            &[],
        )
        .await;
        result(&mut client, "initialize", initialize()).await;
        result(&mut client, "authenticate", json!({"methodId":method})).await;
        let id = new_session(&mut client).await;
        let mut parent = server.expect_response_blocked(
            "parent launches child",
            InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions),
            ScriptedResponse::sse(chat_completions_reasoning_then_tool_call_events(
                "",
                "spawn",
                "spawn_subagent",
                &json!({"description":"check child auth","prompt":CHILD_TASK,"subagent_type":"general-purpose"}).to_string(),
                "launch-model",
            )),
        );
        let (reply, ()) = tokio::join!(prompt(&mut client, &id), async {
            tokio::time::timeout(Duration::from_secs(15), parent.wait_blocked())
                .await
                .expect("parent must reach inference before expiry");
            if flag == "--auth-token" {
                tokio::time::sleep((deadline - chrono::Utc::now()).to_std().unwrap_or_default())
                    .await;
            }
            parent.release();
        });
        parent.assert_satisfied();
        if flag == "--auth-token" {
            assert!(server.requests().iter().all(|request| {
                request.path != "/v1/chat/completions"
                    || request.at < std::time::SystemTime::from(deadline)
            }));
            assert!(
                reply["error"]
                    .to_string()
                    .contains("The launch token has expired.")
            );
        } else {
            assert_inference_bearer(&server, &value);
            assert!(reply["result"]["stopReason"] == "end_turn");
            assert!(server.requests().iter().any(|request| {
                request.path == "/v1/chat/completions"
                    && request.body.as_ref().is_some_and(|body| {
                        body["messages"].as_array().is_some_and(|messages| {
                            messages
                                .last()
                                .is_some_and(|message| message.to_string().contains(CHILD_TASK))
                        })
                    })
            }));
        }
    }
}

#[tokio::test]
#[allow(clippy::disallowed_methods)] // Isolated fixture.
async fn k1_launch_rejected_request_keeps_its_account() {
    for (flag, guidance) in [
        ("--api-key", "Restart with a valid key."),
        ("--auth-token", "Restart with a new token."),
    ] {
        let server = mock().await;
        let key = uuid::Uuid::new_v4().to_string();
        let ambient = uuid::Uuid::new_v4().to_string();
        let sandbox = TestSandbox::new();
        std::fs::write(
            sandbox.fuigo_home().join("config.toml"),
            "[session]\ntitle_policy = \"local\"\n",
        )
        .unwrap();
        let mut client = peer(
            &server,
            sandbox,
            &[flag, &key],
            &[("FUIGO_API_KEY", &ambient)],
        )
        .await;
        let init = result(&mut client, "initialize", initialize()).await;
        let method = &init["_meta"]["defaultAuthMethodId"];
        result(&mut client, "authenticate", json!({"methodId":method})).await;
        let id = new_session(&mut client).await;
        let matcher = InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions);
        let scripted = server.expect_response(
            "reject launch credential",
            matcher,
            ScriptedResponse::json(401, json!({"error":{"message":"Rejected"}})),
        );
        let reply = prompt(&mut client, &id).await;
        assert!(
            reply["error"].to_string().contains(guidance),
            "{flag}: missing launch restart guidance, code {:?}, ended {}, inference calls {}",
            reply["error"]["code"].as_i64(),
            reply["result"]["stopReason"] == "end_turn",
            server.request_count_for("/v1/chat/completions"),
        );
        scripted.assert_satisfied();
        assert_eq!(server.request_count_for("/v1/chat/completions"), 1);
        if flag == "--api-key" {
            assert_inference_bearer(&server, &key);
        } else {
            // Session bearer delivery requires a trusted HTTPS origin.
            assert!(server.requests().iter().any(|request| {
                request.path == "/v1/chat/completions" && request.authorization.is_none()
            }));
        }
    }
}

#[tokio::test]
#[allow(clippy::disallowed_methods)] // Isolated fixture.
async fn k1_launch_model_keeps_explicit_environment_key() {
    let server = MockInferenceServer::start_with_models(vec![
        MockModelEntry::new("launch-model"),
        MockModelEntry::new("launch-owned"),
    ])
    .await
    .unwrap();
    let sandbox = TestSandbox::new();
    std::fs::write(
        sandbox.fuigo_home().join("config.toml"),
        format!(
                "[model.launch-owned]\nmodel = \"launch-owned\"\nbase_url = \"{}\"\napi_key = \"${{FUIGO_API_KEY}}\"\n",
            server.url(),
        ),
    )
    .unwrap();
    let key = uuid::Uuid::new_v4().to_string();
    let ambient = uuid::Uuid::new_v4().to_string();
    let mut client = peer(
        &server,
        sandbox,
        &["--api-key", &key],
        &[("FUIGO_API_KEY", &ambient)],
    )
    .await;
    result(&mut client, "initialize", initialize()).await;
    result(
        &mut client,
        "authenticate",
        json!({"methodId":"fuigo.api_key"}),
    )
    .await;
    let id = new_session(&mut client).await;
    for (model, expected) in [("launch-owned", &ambient), ("launch-model", &key)] {
        let prior = server.requests().len();
        result(
            &mut client,
            "session/set_model",
            json!({"sessionId":id,"modelId":model}),
        )
        .await;
        assert!(prompt(&mut client, &id).await["result"]["stopReason"] == "end_turn");
        assert!(server.requests().iter().skip(prior).any(|request| {
            request.path == "/v1/chat/completions"
                && request
                    .body
                    .as_ref()
                    .is_some_and(|body| body["model"] == model)
                && request.authorization.as_deref() == Some(format!("Bearer {expected}").as_str())
        }));
    }
}

#[tokio::test]
async fn k1_launch_warns_once_per_differing_environment_alias() {
    let server = mock().await;
    let key = uuid::Uuid::new_v4().to_string();
    let other = uuid::Uuid::new_v4().to_string();
    let mut client = peer(
        &server,
        TestSandbox::new(),
        &["--api-key", &key],
        &[
            ("FUIGO_API_KEY", &key),
            ("FUIGO_CODE_API_KEY", &other),
            ("FLUX_API_KEY", &other),
        ],
    )
    .await;
    result(&mut client, "initialize", initialize()).await;
    let stderr = client.stderr();
    assert!(!stderr.contains("FUIGO_API_KEY is set to a different key"));
    for alias in ["FUIGO_CODE_API_KEY", "FLUX_API_KEY"] {
        let warning = format!(
            "Using the key given on the command line; {alias} is set to a different key and is ignored for this run."
        );
        assert_eq!(stderr.matches(&warning).count(), 1);
    }
    assert!(!stderr.contains(&key) && !stderr.contains(&other));
}
