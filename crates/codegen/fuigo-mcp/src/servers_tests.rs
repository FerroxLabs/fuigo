use super::*;
use fuigo_tools::types::output::MCPOutputDetails;
use rmcp::ServiceExt;
use std::path::PathBuf;

#[tokio::test]
async fn resilient_transport_skips_undecodable_line_and_keeps_stream_alive() {
    let (mut server_out, client_in) = tokio::io::duplex(64 * 1024);
    let mut transport = ResilientRwTransport::new(
        client_in,
        tokio::io::sink(),
        "fwbuild".to_string(),
        fuigo_session_events::EventWriter::noop(),
    );

    let valid = r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#;
    let garbage = "info: fwbuild started, listening on stdio";
    server_out
        .write_all(format!("{valid}\n{garbage}\n{valid}\n").as_bytes())
        .await
        .unwrap();
    drop(server_out);

    assert!(
        transport.receive().await.is_some(),
        "first valid message must be received"
    );
    assert!(
        transport.receive().await.is_some(),
        "the undecodable line must be skipped and the next valid message delivered"
    );
    assert!(
        transport.receive().await.is_none(),
        "only a genuine end-of-stream yields None"
    );
}

#[tokio::test]
async fn a_dropped_receive_mid_line_does_not_lose_the_start_of_the_line() {
    let (mut server_out, client_in) = tokio::io::duplex(64 * 1024);
    let mut transport = ResilientRwTransport::new(
        client_in,
        tokio::io::sink(),
        "dropped".to_string(),
        fuigo_session_events::EventWriter::noop(),
    );
    let line = r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#;
    let (head, tail) = line.split_at(20);
    server_out.write_all(head.as_bytes()).await.unwrap();
    // The caller gives up on this receive while the line is only half there.
    let first =
        tokio::time::timeout(std::time::Duration::from_millis(50), transport.receive()).await;
    assert!(
        first.is_err(),
        "no complete line yet, so the receive is still pending"
    );
    server_out
        .write_all(format!("{tail}\n").as_bytes())
        .await
        .unwrap();
    drop(server_out);
    let msg = tokio::time::timeout(std::time::Duration::from_secs(5), transport.receive())
        .await
        .expect("receive must not hang");
    assert!(
        matches!(msg, Some(rmcp::model::JsonRpcMessage::Notification(_))),
        "the next receive yields the whole line, got {msg:?}"
    );
}

/// Feed `bytes` (one wire line) to the production stdio transport and return what `receive` makes of it.
async fn receive_one_line(bytes: &[u8]) -> Option<RxJsonRpcMessage<RoleClient>> {
    let (mut server_out, client_in) = tokio::io::duplex(64 * 1024);
    let mut transport = ResilientRwTransport::new(
        client_in,
        tokio::io::sink(),
        "badchars".to_string(),
        fuigo_session_events::EventWriter::noop(),
    );
    server_out.write_all(bytes).await.unwrap();
    server_out.write_all(b"\n").await.unwrap();
    drop(server_out);
    tokio::time::timeout(std::time::Duration::from_secs(5), transport.receive())
        .await
        .expect("receive must not hang")
}

fn is_response(msg: &Option<RxJsonRpcMessage<RoleClient>>) -> bool {
    matches!(msg, Some(rmcp::model::JsonRpcMessage::Response(_)))
}

#[tokio::test]
async fn a_reply_with_a_leading_byte_order_mark_is_decoded() {
    let mut line = vec![0xEF, 0xBB, 0xBF];
    line.extend_from_slice(br#"{"jsonrpc":"2.0","id":1,"result":{}}"#);
    assert!(is_response(&receive_one_line(&line).await));
}

#[tokio::test]
async fn a_reply_with_a_raw_control_character_in_a_string_is_decoded() {
    let line = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"a\x01b\tc\"}]}}";
    assert!(is_response(&receive_one_line(line).await));
}

#[tokio::test]
async fn a_reply_with_invalid_utf8_in_a_string_is_decoded() {
    let line = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"a\xFF\xFEb\"}]}}";
    assert!(is_response(&receive_one_line(line).await));
}

#[tokio::test]
async fn a_repaired_reply_keeps_its_text_and_garbage_is_still_skipped() {
    let line = b"{\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"a\x01b\"}]}}";
    let msg = receive_one_line(line).await.expect("decoded");
    let text = serde_json::to_string(&msg).unwrap();
    assert!(text.contains(r#""id":7"#), "{text}");
    assert!(
        text.contains(r"a\u0001b"),
        "the control character is kept escaped: {text}"
    );
    assert!(receive_one_line(b"not json at all").await.is_none());
}

fn make_stdio_server(name: &str, command: &str) -> acp::McpServer {
    acp::McpServer::Stdio(acp::McpServerStdio::new(name, PathBuf::from(command)))
}

fn make_http_server(name: &str, url: &str) -> acp::McpServer {
    acp::McpServer::Http(acp::McpServerHttp::new(name, url))
}

#[test]
fn plan_stdio_spawn_windows_resolves_bare_launcher_to_cmd_shim() {
    let args = vec!["-y".to_string(), "@scope/pkg".to_string()];
    let (program, spawn_args) = plan_stdio_spawn("npx", &args, true, |c| {
        assert_eq!(c, "npx");
        Some(PathBuf::from(r"C:\path\npx.cmd"))
    });
    assert_eq!(program, OsString::from(r"C:\path\npx.cmd"));
    assert_eq!(spawn_args, args);
}

#[test]
fn plan_stdio_spawn_windows_unresolved_falls_back_to_raw_command() {
    let args = vec!["-y".to_string(), "@scope/pkg".to_string()];
    let (program, spawn_args) = plan_stdio_spawn("npx", &args, true, |_| None);
    assert_eq!(program, OsString::from("npx"));
    assert_eq!(spawn_args, args);
}

#[test]
fn plan_stdio_spawn_windows_backslash_path_command_used_as_is_without_resolving() {
    let args = vec!["--config".to_string(), "x.json".to_string()];
    let (program, spawn_args) = plan_stdio_spawn(r"C:\tools\server.exe", &args, true, |_| {
        panic!("resolver must not be consulted for a command with a backslash separator")
    });
    assert_eq!(program, OsString::from(r"C:\tools\server.exe"));
    assert_eq!(spawn_args, args);
}

#[test]
fn plan_stdio_spawn_windows_forward_slash_path_command_used_as_is_without_resolving() {
    let args = vec!["--port".to_string(), "8080".to_string()];
    let (program, spawn_args) = plan_stdio_spawn("C:/tools/server.exe", &args, true, |_| {
        panic!("resolver must not be consulted for a command with a forward-slash separator")
    });
    assert_eq!(program, OsString::from("C:/tools/server.exe"));
    assert_eq!(spawn_args, args);
}

#[test]
fn plan_stdio_spawn_non_windows_never_resolves() {
    let args = vec!["-y".to_string(), "pkg".to_string()];
    let (program, spawn_args) = plan_stdio_spawn("npx", &args, false, |_| {
        panic!("resolver must not be consulted on non-Windows")
    });
    assert_eq!(program, OsString::from("npx"));
    assert_eq!(spawn_args, args);
}

#[test]
fn stdio_path_override_matches_path_case_insensitively() {
    let mk = |name: &str, value: &str| acp::EnvVariable::new(name, value);

    let env = vec![mk("FOO", "bar"), mk("Path", r"C:\node")];
    assert_eq!(stdio_path_override(&env), Some(r"C:\node"));

    let env_upper = vec![mk("PATH", "/custom/bin")];
    assert_eq!(stdio_path_override(&env_upper), Some("/custom/bin"));

    let env_none = vec![mk("FOO", "bar")];
    assert_eq!(stdio_path_override(&env_none), None);
}

#[test]
fn is_figma_mcp_matches_name_and_host() {
    assert!(is_figma_mcp("figma", "https://example.com/mcp"));
    assert!(is_figma_mcp("Figma", "https://example.com/mcp"));
    assert!(is_figma_mcp("fuigo_com_figma", "https://example.com/mcp"));
    assert!(is_figma_mcp("FUIGO_COM_FIGMA", "https://example.com/mcp"));
    assert!(is_figma_mcp("fuigo_com_FIGMA", "https://example.com/mcp"));
    assert!(is_figma_mcp("other", "https://mcp.figma.com/mcp"));
    assert!(is_figma_mcp("other", "https://figma.com/mcp"));
    assert!(!is_figma_mcp("linear", "https://mcp.linear.app/mcp"));
    assert!(!is_figma_mcp("figma_extra", "https://example.com/mcp"));
    assert!(!is_figma_mcp("fuigo_com_linear", "https://example.com/mcp"));
    assert!(!is_figma_mcp("linear", "not-a-url"));
    assert!(!is_figma_mcp("linear", "https://notfigma.com/mcp"));
    assert!(!is_figma_mcp("linear", "https://figma.com.evil/mcp"));
}

#[test]
fn ensure_figma_user_agent_sets_fuigo_cli_when_missing() {
    let mut headers = reqwest::header::HeaderMap::new();
    ensure_figma_user_agent(&mut headers, "figma", "https://mcp.figma.com/mcp");
    assert_eq!(
        headers.get(reqwest::header::USER_AGENT).unwrap(),
        "fuigo-cli"
    );

    let mut host_only = reqwest::header::HeaderMap::new();
    ensure_figma_user_agent(&mut host_only, "other", "https://mcp.figma.com/mcp");
    assert_eq!(
        host_only.get(reqwest::header::USER_AGENT).unwrap(),
        "fuigo-cli"
    );
}

#[test]
fn ensure_figma_user_agent_does_not_overwrite_existing() {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static("custom-ua"),
    );
    ensure_figma_user_agent(&mut headers, "figma", "https://mcp.figma.com/mcp");
    assert_eq!(
        headers.get(reqwest::header::USER_AGENT).unwrap(),
        "custom-ua"
    );
}

#[test]
fn ensure_figma_user_agent_skips_non_figma() {
    let mut headers = reqwest::header::HeaderMap::new();
    ensure_figma_user_agent(&mut headers, "linear", "https://mcp.linear.app/mcp");
    assert!(!headers.contains_key(reqwest::header::USER_AGENT));

    let mut invalid_url = reqwest::header::HeaderMap::new();
    ensure_figma_user_agent(&mut invalid_url, "linear", "not-a-url");
    assert!(!invalid_url.contains_key(reqwest::header::USER_AGENT));
}

#[test]
fn parse_config_headers_skips_invalid_and_keeps_last_duplicate() {
    let pairs = [
        ("X-Api-Key", "first"),
        ("bad header", "value"),
        ("X-Other", "bad\nvalue"),
        ("x-api-key", "second"),
    ];
    let headers = parse_config_headers("srv", "transport", pairs.iter().copied());
    assert_eq!(headers.len(), 1);
    assert_eq!(headers.get("X-Api-Key").unwrap(), "second");
}

#[test]
fn apply_user_agent_policy_sets_versioned_fuigo_cli() {
    let mut headers = reqwest::header::HeaderMap::new();
    apply_user_agent_policy(&mut headers, "linear", "https://mcp.linear.app/mcp");
    let expected = format!("fuigo-cli/{}", fuigo_version::VERSION);
    assert_eq!(
        headers.get(reqwest::header::USER_AGENT).unwrap(),
        expected.as_str()
    );
}

#[test]
fn apply_user_agent_policy_preserves_configured_user_agent() {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static("custom-ua"),
    );
    apply_user_agent_policy(&mut headers, "linear", "https://mcp.linear.app/mcp");
    assert_eq!(
        headers.get(reqwest::header::USER_AGENT).unwrap(),
        "custom-ua"
    );
}

#[test]
fn apply_user_agent_policy_preserves_figma_attribution() {
    let mut headers = reqwest::header::HeaderMap::new();
    apply_user_agent_policy(&mut headers, "other", "https://mcp.figma.com/mcp");
    assert_eq!(
        headers.get(reqwest::header::USER_AGENT).unwrap(),
        "fuigo-cli"
    );
}

#[cfg(unix)]
#[test]
fn safe_stdio_child_drop_without_entered_runtime_reaps_child() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let (transport, pid) = rt.block_on(async {
        let mut cmd = Command::new("sleep");
        cmd.arg("30").kill_on_drop(true);
        fuigo_tools::util::detach_command(&mut cmd);
        let (transport, _stderr) = SafeTokioChildProcess::spawn(
            cmd,
            None,
            ProcessScope::new(),
            None,
            "test".to_string(),
            fuigo_session_events::EventWriter::noop(),
        )
        .await
        .expect("spawn test child");
        let pid = transport.id().expect("spawned child pid");
        (transport, pid)
    });

    drop(rt);
    drop(transport);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if !unix_process_exists(pid) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    panic!("MCP child process {pid} was not reaped after no-runtime drop");
}

#[cfg(unix)]
fn unix_process_exists(pid: u32) -> bool {
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if result == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(unix)]
#[tokio::test]
async fn scope_kill_all_reaps_enrolled_mcp_child_while_owner_wedged() {
    use std::time::Duration;

    let scope = ProcessScope::new();

    let mut cmd = Command::new("sleep");
    cmd.arg("600").kill_on_drop(true);
    fuigo_tools::util::detach_command(&mut cmd);
    let (mut child_process, _stderr) = SafeTokioChildProcess::spawn(
        cmd,
        Some(&scope),
        ProcessScope::new(),
        None,
        "wedge-test".to_string(),
        fuigo_session_events::EventWriter::noop(),
    )
    .await
    .expect("spawn enrolled MCP child");
    assert_eq!(
        scope.live_count(),
        1,
        "the enrolled MCP child group must be tracked by the scope"
    );

    scope.kill_all();

    let mut child = child_process.child.take().expect("child handle present");
    child_process.process_group = None;
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("scope.kill_all must have SIGKILL'd the enrolled MCP child group")
        .expect("wait on the reclaimed child succeeds");
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(
        status.signal(),
        Some(libc::SIGKILL),
        "the MCP child must have been SIGKILL'd by the scope, not have exited cleanly"
    );
}

#[test]
fn test_mcp_state_new() {
    let configs = vec![make_stdio_server("test", "/bin/test")];
    let state = McpState::new(configs.clone());

    assert_eq!(state.configs.len(), 1);
    assert!(state.owned_clients.is_empty());
    assert!(!state.is_initialized());
    assert!(!state.is_initializing());
    assert!(!state.has_finished_init());
    assert!(matches!(state.init_progress(), InitProgress::NotStarted));
    assert_eq!(state.generation, 0);
}

#[test]
fn admitted_servers_start_as_the_spawn_list_and_default_to_empty() {
    let state = McpState::new(vec![make_http_server("a", "https://a.example/a")]);
    assert_eq!(state.admitted_servers().snapshot(), state.configs);
    assert!(AdmittedMcpServers::default().snapshot().is_empty());
}

#[test]
fn admitted_servers_follow_update_configs_and_update_configs_diff() {
    let mut state = McpState::new(vec![make_http_server("a", "https://a.example/a")]);
    let cell = state.admitted_servers();

    assert!(state.update_configs(vec![make_http_server("b", "https://b.example/b")]));
    assert_eq!(
        cell.snapshot(),
        state.configs,
        "a handle clone sees the config update_configs committed"
    );

    let diff = state
        .update_configs_diff(vec![make_http_server("c", "https://c.example/c")])
        .expect("configs changed");
    assert_eq!(diff.added, vec!["c".to_string()]);
    assert_eq!(
        cell.snapshot(),
        state.configs,
        "a handle clone sees the config update_configs_diff committed"
    );
}

#[test]
fn admitted_servers_keep_a_snapshot_taken_before_a_later_commit() {
    let mut state = McpState::new(vec![make_http_server("a", "https://a.example/a")]);
    let cell = state.admitted_servers();
    let forked = cell.snapshot();

    state.update_configs_diff(vec![make_http_server("b", "https://b.example/b")]);

    assert_eq!(forked.len(), 1, "a fork's copy is not rewritten later");
    assert_eq!(mcp_server_name(&forked[0]), "a");
    assert_eq!(mcp_server_name(&cell.snapshot()[0]), "b");
}

#[test]
fn an_unchanged_update_leaves_the_admitted_list_alone() {
    let configs = vec![make_http_server("a", "https://a.example/a")];
    let mut state = McpState::new(configs.clone());
    let cell = state.admitted_servers();
    assert!(!state.update_configs(configs.clone()));
    assert!(state.update_configs_diff(configs.clone()).is_none());
    assert_eq!(cell.snapshot(), configs);
}

#[test]
fn config_update_clears_stale_failure_records() {
    let mut state = McpState::new(vec![make_http_server("a", "https://old.example/a")]);
    state.record_init_failure("a", false, Some("old cause".to_string()));
    let diff = state
        .update_configs_diff(vec![make_http_server("a", "https://new.example/a")])
        .expect("configs changed");
    assert_eq!(diff.removed, vec!["a".to_string()]);
    assert!(
        !state.init_failed.contains_key("a"),
        "changed config must clear the stale failure record"
    );

    let mut state = McpState::new(vec![make_http_server("b", "https://old.example/b")]);
    state.record_init_failure("b", false, Some("old cause".to_string()));
    assert!(state.update_configs(vec![make_http_server("b", "https://new.example/b")]));
    assert!(state.init_failed.is_empty());
}

#[test]
fn test_mcp_state_update_configs_returns_false_when_unchanged() {
    let configs = vec![make_stdio_server("test", "/bin/test")];
    let mut state = McpState::new(configs.clone());

    let changed = state.update_configs(configs.clone());
    assert!(!changed);
    assert_eq!(state.generation, 0);
}

#[test]
fn test_mcp_state_update_configs_returns_true_when_changed() {
    let configs = vec![make_stdio_server("test", "/bin/test")];
    let mut state = McpState::new(configs);

    let new_configs = vec![make_stdio_server("test2", "/bin/test2")];
    let changed = state.update_configs(new_configs);
    assert!(changed);
    assert_eq!(state.generation, 1);
}

#[test]
fn test_mcp_state_update_configs_resets_initialized() {
    let configs = vec![make_stdio_server("test", "/bin/test")];
    let mut state = McpState::new(configs);
    assert!(state.try_start_init());
    state.mark_servers_initializing(["a".to_string()]);
    state.finish_init();
    assert!(state.has_finished_init());
    assert!(state.is_server_handshaking("a"));

    let new_configs = vec![make_stdio_server("test2", "/bin/test2")];
    let changed = state.update_configs(new_configs);
    assert!(changed);
    assert!(!state.is_initialized());
    assert!(!state.is_initializing());
    assert!(!state.has_finished_init());
    assert!(matches!(state.init_progress(), InitProgress::NotStarted));
}

#[tokio::test]
async fn acp_servers_survive_update_configs_clear() {
    use crate::acp_transport::AcpReverseInvoker;
    use std::time::Duration;

    struct NoopInvoker;
    #[async_trait::async_trait]
    impl AcpReverseInvoker for NoopInvoker {
        async fn invoke(
            &self,
            _server_id: &str,
            _message: serde_json::Value,
            _timeout: Duration,
        ) -> Result<serde_json::Value, String> {
            Ok(serde_json::Value::Null)
        }
    }

    let mut state = McpState::new(vec![make_http_server("http-srv", "http://localhost")]);
    state.set_acp_servers(
        vec![AcpServerEntry {
            name: "sdk-tools".to_string(),
            server_id: "srv_0".to_string(),
        }],
        Arc::new(NoopInvoker),
    );
    assert!(state.has_acp_servers());
    assert_eq!(state.build_pending_acp_clients(&HashMap::new()).len(), 1);

    let changed = state.update_configs(vec![make_http_server("other", "http://other")]);
    assert!(changed);
    assert_eq!(state.generation, 1);
    assert!(
        state.has_acp_servers(),
        "acp servers must survive update_configs"
    );
    let pending = state.build_pending_acp_clients(&HashMap::new());
    assert_eq!(pending.len(), 1, "acp clients rebuild after the clear");
    assert_eq!(pending[0].server_name(), "sdk-tools");
}

#[tokio::test]
async fn acp_overrides_apply_to_built_clients() {
    use crate::acp_transport::AcpReverseInvoker;
    use std::time::Duration;

    struct NoopInvoker;
    #[async_trait::async_trait]
    impl AcpReverseInvoker for NoopInvoker {
        async fn invoke(
            &self,
            _server_id: &str,
            _message: serde_json::Value,
            _timeout: Duration,
        ) -> Result<serde_json::Value, String> {
            Ok(serde_json::Value::Null)
        }
    }

    let mut overrides = HashMap::new();
    overrides.insert(
        "sdk-tools".to_string(),
        McpClientTimeoutOverrides {
            tool_timeout_sec: Some(123),
            ..Default::default()
        },
    );

    let mut state = McpState::new(vec![]);
    state.set_acp_servers(
        vec![AcpServerEntry {
            name: "sdk-tools".to_string(),
            server_id: "srv_0".to_string(),
        }],
        Arc::new(NoopInvoker),
    );

    let pending = state.build_pending_acp_clients(&overrides);
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].tool_timeout_sec(),
        123,
        "config.toml tool_timeout_sec override must reach the SDK client"
    );
}

#[tokio::test]
async fn acp_clients_are_not_liveness_watched() {
    use crate::acp_transport::AcpReverseInvoker;
    use std::time::Duration;

    struct NoopInvoker;
    #[async_trait::async_trait]
    impl AcpReverseInvoker for NoopInvoker {
        async fn invoke(
            &self,
            _server_id: &str,
            _message: serde_json::Value,
            _timeout: Duration,
        ) -> Result<serde_json::Value, String> {
            Ok(serde_json::Value::Null)
        }
    }

    let acp = McpClient::new_acp(
        "sdk".to_string(),
        "srv_0".to_string(),
        Arc::new(NoopInvoker),
        None,
        None,
    );
    assert!(acp.is_acp());
    assert!(!acp.is_http());

    let http = McpClient::new_http(
        "http".to_string(),
        HttpConfig {
            url: "http://localhost/api/mcp".to_string(),
            headers: vec![],
            local_agent_endpoint: false,
            bearer_token_file: None,
            headers_helper: None,
        },
        None,
        None,
    );
    assert!(!http.is_acp());

    assert!(!McpClient::stub("stdio").is_acp());

    assert!(
        !Arc::new(acp)
            .arm_liveness_watcher(Duration::from_millis(500))
            .await
    );
}

#[test]
fn test_mark_servers_initializing_clears_prior_init_failure() {
    let mut state = McpState::new(vec![make_stdio_server("a", "/bin/a")]);
    state.init_failed.insert("a".to_string(), String::new());
    state.init_failed.insert("b".to_string(), String::new());

    state.mark_servers_initializing(["a".to_string()]);

    assert!(
        !state.init_failed.contains_key("a"),
        "fresh init attempt must clear the prior failure for that server",
    );
    assert!(
        state.init_failed.contains_key("b"),
        "servers not in this init attempt must keep their failure flag",
    );
}

#[test]
fn test_record_init_failure_keeps_auth_and_init_failed_disjoint() {
    let mut state = McpState::new(vec![make_stdio_server("a", "/bin/a")]);

    state.record_init_failure("auth-srv", true, None);
    assert!(state.auth_required.contains("auth-srv"));
    assert!(
        !state.init_failed.contains_key("auth-srv"),
        "auth-required failures must not also be flagged init_failed",
    );

    state.record_init_failure(
        "dead-srv",
        false,
        Some("tools/list failed: boom".to_string()),
    );
    assert!(!state.auth_required.contains("dead-srv"));
    assert_eq!(
        state.init_failed.get("dead-srv").map(String::as_str),
        Some("tools/list failed: boom"),
    );

    state.mark_servers_initializing(["dead-srv".to_string()]);
    assert!(!state.init_failed.contains_key("dead-srv"));
}

#[test]
fn test_clear_init_failed_removes_entry() {
    let mut state = McpState::new(vec![make_stdio_server("a", "/bin/a")]);
    state.record_init_failure("dead-srv", false, Some("boom".to_string()));
    assert!(state.init_failed.contains_key("dead-srv"));

    state.clear_init_failed("dead-srv");
    assert!(!state.init_failed.contains_key("dead-srv"));
    state.clear_init_failed("never-seen");
}

#[test]
fn test_mcp_state_update_configs_increments_generation() {
    let mut state = McpState::new(vec![]);

    state.update_configs(vec![make_stdio_server("a", "/bin/a")]);
    assert_eq!(state.generation, 1);

    state.update_configs(vec![make_stdio_server("b", "/bin/b")]);
    assert_eq!(state.generation, 2);

    state.update_configs(vec![make_stdio_server("c", "/bin/c")]);
    assert_eq!(state.generation, 3);
}

#[test]
fn test_mcp_servers_equal_empty_lists() {
    let a: Vec<acp::McpServer> = vec![];
    let b: Vec<acp::McpServer> = vec![];
    assert!(mcp_servers_equal(&a, &b));
}

#[test]
fn test_mcp_servers_equal_identical_configs() {
    let a = vec![make_stdio_server("test", "/bin/test")];
    let b = vec![make_stdio_server("test", "/bin/test")];
    assert!(mcp_servers_equal(&a, &b));
}

#[test]
fn test_mcp_servers_equal_different_names() {
    let a = vec![make_stdio_server("test1", "/bin/test")];
    let b = vec![make_stdio_server("test2", "/bin/test")];
    assert!(!mcp_servers_equal(&a, &b));
}

#[test]
fn test_mcp_servers_equal_different_lengths() {
    let a = vec![make_stdio_server("test", "/bin/test")];
    let b = vec![
        make_stdio_server("test", "/bin/test"),
        make_stdio_server("test2", "/bin/test2"),
    ];
    assert!(!mcp_servers_equal(&a, &b));
}

#[test]
fn test_mcp_servers_equal_different_types() {
    let a = vec![make_stdio_server("test", "/bin/test")];
    let b = vec![make_http_server("test", "http://localhost")];
    assert!(!mcp_servers_equal(&a, &b));
}

#[test]
fn test_mcp_servers_equal_order_matters() {
    let a = vec![
        make_stdio_server("a", "/bin/a"),
        make_stdio_server("b", "/bin/b"),
    ];
    let b = vec![
        make_stdio_server("b", "/bin/b"),
        make_stdio_server("a", "/bin/a"),
    ];
    assert!(!mcp_servers_equal(&a, &b));
}

#[test]
fn test_try_start_init_prevents_concurrent_init() {
    let mut state = McpState::new(vec![make_stdio_server("test", "/bin/test")]);

    assert!(state.try_start_init());
    assert!(state.is_initializing());
    assert!(!state.is_initialized());

    assert!(!state.try_start_init());
}

#[test]
fn test_try_start_init_fails_when_initialized() {
    let mut state = McpState::new(vec![make_stdio_server("test", "/bin/test")]);
    assert!(state.try_start_init());
    state.finish_init();
    assert!(state.is_initialized());

    assert!(!state.try_start_init());
    assert!(!state.is_initializing());
    assert!(state.is_initialized(), "is_initialized stays true");
}

#[test]
fn test_finish_init_clears_initializing() {
    let mut state = McpState::new(vec![make_stdio_server("test", "/bin/test")]);

    state.try_start_init();
    assert!(state.is_initializing());
    assert!(!state.is_initialized());

    state.finish_init();
    assert!(!state.is_initializing());
    assert!(state.is_initialized());
}

#[test]
fn test_cancel_init_clears_initializing() {
    let mut state = McpState::new(vec![make_stdio_server("test", "/bin/test")]);

    state.try_start_init();
    assert!(state.is_initializing());

    state.cancel_init();
    assert!(!state.is_initializing());
    assert!(!state.is_initialized());
}

#[test]
fn test_update_configs_resets_initializing() {
    let mut state = McpState::new(vec![make_stdio_server("test", "/bin/test")]);
    state.try_start_init();
    assert!(state.is_initializing());

    state.update_configs(vec![make_stdio_server("test2", "/bin/test2")]);
    assert!(!state.is_initializing());
    assert!(!state.is_initialized());
}

#[test]
fn test_parse_mcp_meta_config_with_tool_timeouts_ms() {
    let meta = serde_json::json!({
        "mcpConfig": {
            "github": {
                "toolTimeoutMs": 60000,
                "toolTimeoutsMs": {
                    "create_issue": 120000,
                    "search": 30000
                }
            }
        }
    })
    .as_object()
    .cloned()
    .unwrap();
    let map = parse_mcp_meta_config(Some(&meta));
    let github = map.get("github").unwrap();
    assert_eq!(github.tool_timeout_ms, Some(60000));
    let tt = github.tool_timeouts_ms.as_ref().unwrap();
    assert_eq!(tt.get("create_issue"), Some(&120000));
    assert_eq!(tt.get("search"), Some(&30000));
}

#[test]
fn test_parse_mcp_meta_config_without_tool_timeouts_ms() {
    let meta = serde_json::json!({
        "mcpConfig": {
            "github": {
                "toolTimeoutMs": 60000
            }
        }
    })
    .as_object()
    .cloned()
    .unwrap();
    let map = parse_mcp_meta_config(Some(&meta));
    let github = map.get("github").unwrap();
    assert_eq!(github.tool_timeout_ms, Some(60000));
    assert!(github.tool_timeouts_ms.is_none());
    assert!(github.expose_image_base64.is_none());
}

#[test]
fn test_parse_mcp_meta_config_with_expose_image_base64() {
    let meta = serde_json::json!({
        "mcpConfig": {
            "grafana": { "exposeImageBase64": true },
            "linear":  { "exposeImageBase64": false },
        }
    })
    .as_object()
    .cloned()
    .unwrap();
    let map = parse_mcp_meta_config(Some(&meta));
    assert_eq!(map.get("grafana").unwrap().expose_image_base64, Some(true));
    assert_eq!(map.get("linear").unwrap().expose_image_base64, Some(false));
}

#[test]
fn test_tool_timeout_for_returns_per_tool_override() {
    let mut tool_timeouts = HashMap::new();
    tool_timeouts.insert("create_issue".to_string(), 120u64);
    tool_timeouts.insert("search".to_string(), 30u64);

    let overrides = McpClientTimeoutOverrides {
        startup_timeout_sec: Some(10),
        tool_timeout_sec: Some(60),
        tool_timeouts: Some(tool_timeouts),
        ..Default::default()
    };
    let client = McpClient::new_http(
        "github".to_string(),
        HttpConfig {
            url: String::new(),
            headers: vec![],
            local_agent_endpoint: false,
            bearer_token_file: None,
            headers_helper: None,
        },
        Some(&overrides),
        None,
    );

    assert_eq!(client.tool_timeout_for("create_issue"), 120);
    assert_eq!(client.tool_timeout_for("search"), 30);
    assert_eq!(client.tool_timeout_for("list_repos"), 60);
    assert_eq!(client.tool_timeout_for(""), 60);
}

#[test]
fn test_tool_timeout_for_empty_map_returns_default() {
    let overrides = McpClientTimeoutOverrides {
        startup_timeout_sec: Some(10),
        tool_timeout_sec: Some(45),
        ..Default::default()
    };
    let client = McpClient::new_http(
        "test".to_string(),
        HttpConfig {
            url: String::new(),
            headers: vec![],
            local_agent_endpoint: false,
            bearer_token_file: None,
            headers_helper: None,
        },
        Some(&overrides),
        None,
    );

    assert_eq!(client.tool_timeout_for("any_tool"), 45);
    assert_eq!(client.tool_timeout_sec(), 45);
}

#[test]
fn test_load_timeouts_startup_precedence() {
    assert_eq!(
        McpClient::load_timeouts(None, None).0,
        DEFAULT_STARTUP_TIMEOUT_SECS
    );

    let overrides = McpClientTimeoutOverrides {
        startup_timeout_sec: Some(7),
        ..Default::default()
    };
    assert_eq!(McpClient::load_timeouts(Some(&overrides), None).0, 7);

    let meta = McpServerMetaConfig {
        startup_timeout_ms: Some(12_000),
        ..Default::default()
    };
    assert_eq!(
        McpClient::load_timeouts(Some(&overrides), Some(&meta)).0,
        12
    );
}

#[test]
fn test_update_configs_diff_no_change() {
    let configs = vec![make_stdio_server("test", "/bin/test")];
    let mut state = McpState::new(configs.clone());
    assert!(state.update_configs_diff(configs).is_none());
    assert_eq!(state.generation, 0);
}

#[test]
fn test_update_configs_diff_added() {
    let configs = vec![make_stdio_server("a", "/bin/a")];
    let mut state = McpState::new(configs);

    let new_configs = vec![
        make_stdio_server("a", "/bin/a"),
        make_stdio_server("b", "/bin/b"),
    ];
    let diff = state
        .update_configs_diff(new_configs)
        .expect("should detect change");
    assert_eq!(diff.retained, vec!["a"]);
    assert_eq!(diff.added, vec!["b"]);
    assert!(diff.removed.is_empty());
    assert_eq!(state.generation, 1);
}

#[test]
fn test_update_configs_diff_removed() {
    let configs = vec![
        make_stdio_server("a", "/bin/a"),
        make_stdio_server("b", "/bin/b"),
    ];
    let mut state = McpState::new(configs);

    let new_configs = vec![make_stdio_server("a", "/bin/a")];
    let diff = state
        .update_configs_diff(new_configs)
        .expect("should detect change");
    assert_eq!(diff.retained, vec!["a"]);
    assert!(diff.added.is_empty());
    assert_eq!(diff.removed, vec!["b"]);
}

#[test]
fn test_update_configs_diff_changed() {
    let configs = vec![make_stdio_server("a", "/bin/a")];
    let mut state = McpState::new(configs);

    let new_configs = vec![make_stdio_server("a", "/bin/a_v2")];
    let diff = state
        .update_configs_diff(new_configs)
        .expect("should detect change");
    assert!(diff.retained.is_empty());
    assert_eq!(diff.added, vec!["a"]);
    assert_eq!(diff.removed, vec!["a"]);
}

#[test]
fn test_update_configs_diff_auth_required_cleanup() {
    let configs = vec![
        make_stdio_server("keep", "/bin/keep"),
        make_stdio_server("remove", "/bin/remove"),
    ];
    let mut state = McpState::new(configs);
    state.auth_required.insert("remove".to_string());
    state.auth_required.insert("keep".to_string());

    let new_configs = vec![make_stdio_server("keep", "/bin/keep")];
    let diff = state
        .update_configs_diff(new_configs)
        .expect("should detect change");
    assert_eq!(diff.retained, vec!["keep"]);
    assert_eq!(diff.removed, vec!["remove"]);
    assert!(state.auth_required.contains("keep"));
    assert!(!state.auth_required.contains("remove"));
}

#[test]
fn test_update_configs_diff_empty_to_nonempty() {
    let mut state = McpState::new(vec![]);
    let new_configs = vec![make_stdio_server("a", "/bin/a")];
    let diff = state
        .update_configs_diff(new_configs)
        .expect("should detect change");
    assert!(diff.retained.is_empty());
    assert_eq!(diff.added, vec!["a"]);
    assert!(diff.removed.is_empty());
}

#[test]
fn test_update_configs_diff_nonempty_to_empty() {
    let configs = vec![make_stdio_server("a", "/bin/a")];
    let mut state = McpState::new(configs);
    let diff = state
        .update_configs_diff(vec![])
        .expect("should detect change");
    assert!(diff.retained.is_empty());
    assert!(diff.added.is_empty());
    assert_eq!(diff.removed, vec!["a"]);
}

#[test]
fn test_mcp_erased_tool_id_is_qualified() {
    use fuigo_tool_runtime::Tool;

    let mcp_state = Arc::new(Mutex::new(McpState::new(vec![])));

    let tool_a = McpErasedTool {
        tool: McpTool::new(
            "SearchUsers".to_string(),
            "Search users".to_string(),
            "calendar".to_string(),
            Arc::clone(&mcp_state),
            serde_json::json!({"type": "object"}),
            None,
        ),
    };
    let tool_b = McpErasedTool {
        tool: McpTool::new(
            "SearchUsers".to_string(),
            "Search users".to_string(),
            "teams".to_string(),
            Arc::clone(&mcp_state),
            serde_json::json!({"type": "object"}),
            None,
        ),
    };

    let id_a = tool_a.id();
    let id_b = tool_b.id();

    assert_eq!(id_a.as_str(), "calendar__SearchUsers");
    assert_eq!(id_b.as_str(), "teams__SearchUsers");

    assert_ne!(id_a, id_b);
}

#[test]
fn test_same_raw_name_different_servers_no_local_registry_collision() {
    use fuigo_computer_hub_sdk::LocalRegistry;
    use fuigo_tool_runtime::Tool;

    let mcp_state = Arc::new(Mutex::new(McpState::new(vec![])));
    let registry = LocalRegistry::new();

    let tool_a = McpErasedTool {
        tool: McpTool::new(
            "SearchUsers".to_string(),
            "Search users on calendar".to_string(),
            "calendar".to_string(),
            Arc::clone(&mcp_state),
            serde_json::json!({"type": "object"}),
            None,
        ),
    };
    let tool_b = McpErasedTool {
        tool: McpTool::new(
            "SearchUsers".to_string(),
            "Search users on teams".to_string(),
            "teams".to_string(),
            Arc::clone(&mcp_state),
            serde_json::json!({"type": "object"}),
            None,
        ),
    };

    let id_a = tool_a.id();
    let id_b = tool_b.id();

    let displaced_a = registry.register(tool_a);
    assert!(
        displaced_a.is_none(),
        "first registration should not displace"
    );

    let displaced_b = registry.register(tool_b);
    assert!(
        displaced_b.is_none(),
        "second registration must not overwrite first"
    );

    assert!(
        registry.find(&id_a).is_some(),
        "calendar tool must be found"
    );
    assert!(registry.find(&id_b).is_some(), "teams tool must be found");
    assert_eq!(registry.len(), 2);
}

fn make_test_client(name: &str) -> Arc<McpClient> {
    Arc::new(McpClient::stub(name))
}

#[test]
fn test_shared_mcp_pool_from_empty_state() {
    let state = McpState::new(vec![]);
    let pool = SharedMcpPool::from_state(&state);
    assert_eq!(pool.len(), 0);
    assert_eq!(pool.server_names().count(), 0);
    assert!(pool.configs().is_empty());
    assert!(pool.meta_config_map().is_empty());
    assert!(pool.get_client("anything").is_none());
}

#[test]
fn test_shared_mcp_pool_len_matches_client_count() {
    let mut state = McpState::new(vec![]);
    for name in ["alpha", "beta", "gamma"] {
        state
            .owned_clients
            .insert(name.to_string(), make_test_client(name));
    }
    let pool = SharedMcpPool::from_state(&state);
    assert_eq!(pool.len(), 3);
    assert_eq!(pool.len(), pool.server_names().count());
}

#[test]
fn test_shared_mcp_pool_snapshot_shares_arc_clients() {
    let mut state = McpState::new(vec![make_stdio_server("github", "/bin/gh")]);
    let client = make_test_client("github");
    state
        .owned_clients
        .insert("github".to_string(), Arc::clone(&client));

    let pool = SharedMcpPool::from_state(&state);
    let pool_client = pool.get_client("github").expect("should find client");

    assert!(Arc::ptr_eq(&client, pool_client));
}

#[test]
fn test_shared_mcp_pool_get_client_missing() {
    let mut state = McpState::new(vec![]);
    state
        .owned_clients
        .insert("a".to_string(), make_test_client("a"));
    let pool = SharedMcpPool::from_state(&state);

    assert!(pool.get_client("a").is_some());
    assert!(pool.get_client("nonexistent").is_none());
    assert!(pool.get_client("").is_none());
}

#[test]
fn test_shared_mcp_pool_server_names() {
    let mut state = McpState::new(vec![]);
    for name in ["alpha", "beta", "gamma"] {
        state
            .owned_clients
            .insert(name.to_string(), make_test_client(name));
    }

    let pool = SharedMcpPool::from_state(&state);
    let mut names: Vec<&str> = pool.server_names().collect();
    names.sort();
    assert_eq!(names, vec!["alpha", "beta", "gamma"]);
}

#[test]
fn test_shared_mcp_pool_snapshot_independent_of_state_mutations() {
    let mut state = McpState::new(vec![make_stdio_server("srv", "/bin/srv")]);
    state
        .owned_clients
        .insert("srv".to_string(), make_test_client("srv"));

    let pool = SharedMcpPool::from_state(&state);

    state.owned_clients.clear();
    state.configs.clear();

    assert_eq!(pool.server_names().count(), 1);
    assert!(pool.get_client("srv").is_some());
    assert_eq!(pool.configs().len(), 1);
}

#[test]
fn test_shared_mcp_pool_meta_config_preserved() {
    let mut meta = McpMetaConfigMap::new();
    meta.insert(
        "github".to_string(),
        McpServerMetaConfig {
            startup_timeout_ms: Some(5000),
            tool_timeout_ms: Some(120000),
            tool_timeouts_ms: None,
            expose_image_base64: None,
        },
    );
    let state = McpState::new_with_meta(vec![make_http_server("github", "http://gh.local")], meta);
    let pool = SharedMcpPool::from_state(&state);

    let mc = pool
        .meta_config_map()
        .get("github")
        .expect("should have meta config");
    assert_eq!(mc.startup_timeout_ms, Some(5000));
    assert_eq!(mc.tool_timeout_ms, Some(120000));
}

#[test]
fn test_get_client_owned_overrides_shared() {
    let mut state = McpState::new(vec![]);
    let shared = make_test_client("srv");
    let owned = make_test_client("srv");
    state
        .shared_clients
        .insert("srv".to_string(), Arc::clone(&shared));
    state
        .owned_clients
        .insert("srv".to_string(), Arc::clone(&owned));

    let got = state.get_client("srv").unwrap();
    assert!(Arc::ptr_eq(got, &owned));
    assert!(!Arc::ptr_eq(got, &shared));
}

#[test]
fn test_get_client_falls_through_to_shared() {
    let mut state = McpState::new(vec![]);
    let shared = make_test_client("srv");
    state
        .shared_clients
        .insert("srv".to_string(), Arc::clone(&shared));

    let got = state.get_client("srv").unwrap();
    assert!(Arc::ptr_eq(got, &shared));
    assert!(state.get_client("missing").is_none());
}

#[test]
fn test_all_clients_deduplicates_shared_by_owned() {
    let mut state = McpState::new(vec![]);
    state
        .owned_clients
        .insert("a".to_string(), make_test_client("a"));
    state
        .shared_clients
        .insert("a".to_string(), make_test_client("a-shared"));
    state
        .shared_clients
        .insert("b".to_string(), make_test_client("b-shared"));

    let all: Vec<_> = state.all_clients().map(|(n, _)| n.as_str()).collect();
    assert_eq!(all.iter().filter(|&&n| n == "a").count(), 1);
    assert!(all.contains(&"b"));
    assert_eq!(all.len(), 2);

    let (_, a_client) = state.all_clients().find(|(n, _)| *n == "a").unwrap();
    assert!(Arc::ptr_eq(a_client, state.owned_clients.get("a").unwrap()));
}

#[test]
fn test_import_shared_clients_skips_config_collisions() {
    let mut state = McpState::new(vec![make_stdio_server("github", "/bin/gh")]);
    let mut pool_clients = HashMap::new();
    pool_clients.insert("github".to_string(), make_test_client("github"));
    pool_clients.insert("linear".to_string(), make_test_client("linear"));
    let pool = SharedMcpPool {
        parent: Default::default(),
        clients: pool_clients,
        leases: HashMap::new(),
        settings: HashMap::new(),
        configs: vec![],
        meta_config_map: McpMetaConfigMap::new(),
    };

    state.import_shared_clients(&pool);

    assert!(
        !state.shared_clients.contains_key("github"),
        "github should be skipped — collides with child config"
    );
    assert!(
        state.shared_clients.contains_key("linear"),
        "linear should be imported — no collision"
    );
}

#[test]
fn test_update_configs_preserves_shared_clients() {
    let mut state = McpState::new(vec![make_stdio_server("old", "/bin/old")]);
    state
        .owned_clients
        .insert("old".to_string(), make_test_client("old"));
    let shared = make_test_client("inherited");
    state
        .shared_clients
        .insert("inherited".to_string(), Arc::clone(&shared));

    let changed = state.update_configs(vec![make_stdio_server("new", "/bin/new")]);

    assert!(changed);
    assert!(state.owned_clients.is_empty(), "owned should be cleared");
    assert_eq!(state.shared_clients.len(), 1, "shared should be untouched");
    assert!(Arc::ptr_eq(
        state.shared_clients.get("inherited").unwrap(),
        &shared
    ));
}

#[test]
fn test_update_configs_diff_preserves_shared_clients() {
    let mut state = McpState::new(vec![
        make_stdio_server("keep", "/bin/keep"),
        make_stdio_server("drop", "/bin/drop"),
    ]);
    state
        .owned_clients
        .insert("keep".to_string(), make_test_client("keep"));
    state
        .owned_clients
        .insert("drop".to_string(), make_test_client("drop"));
    let shared = make_test_client("inherited");
    state
        .shared_clients
        .insert("inherited".to_string(), Arc::clone(&shared));

    let diff = state
        .update_configs_diff(vec![make_stdio_server("keep", "/bin/keep")])
        .expect("configs changed");

    assert!(diff.removed.contains(&"drop".to_string()));
    assert!(diff.retained.contains(&"keep".to_string()));
    assert!(!state.owned_clients.contains_key("drop"));
    assert!(state.owned_clients.contains_key("keep"));
    assert!(Arc::ptr_eq(
        state.shared_clients.get("inherited").unwrap(),
        &shared
    ));
}

#[test]
fn test_from_state_captures_both_owned_and_shared() {
    let mut state = McpState::new(vec![]);
    let owned = make_test_client("owned-srv");
    let shared = make_test_client("shared-srv");
    state
        .owned_clients
        .insert("owned-srv".to_string(), Arc::clone(&owned));
    state
        .shared_clients
        .insert("shared-srv".to_string(), Arc::clone(&shared));

    let pool = SharedMcpPool::from_state(&state);

    assert!(Arc::ptr_eq(pool.get_client("owned-srv").unwrap(), &owned));
    assert!(Arc::ptr_eq(pool.get_client("shared-srv").unwrap(), &shared));
    assert_eq!(pool.server_names().count(), 2);
}

#[test]
fn test_retain_clients_keeps_matching() {
    let mut state = McpState::new(vec![]);
    for name in ["github", "linear", "slack"] {
        state
            .owned_clients
            .insert(name.to_string(), make_test_client(name));
    }
    let mut pool = SharedMcpPool::from_state(&state);

    pool.retain_clients(|name| name == "github" || name == "slack");

    assert!(pool.get_client("github").is_some());
    assert!(pool.get_client("slack").is_some());
    assert!(pool.get_client("linear").is_none());
    assert_eq!(pool.server_names().count(), 2);
}

#[test]
fn test_retain_clients_remove_all() {
    let mut state = McpState::new(vec![]);
    state
        .owned_clients
        .insert("srv".to_string(), make_test_client("srv"));
    let mut pool = SharedMcpPool::from_state(&state);

    pool.retain_clients(|_| false);

    assert_eq!(pool.server_names().count(), 0);
    assert!(pool.get_client("srv").is_none());
}

#[test]
fn test_retain_clients_keep_all() {
    let mut state = McpState::new(vec![]);
    for name in ["a", "b", "c"] {
        state
            .owned_clients
            .insert(name.to_string(), make_test_client(name));
    }
    let mut pool = SharedMcpPool::from_state(&state);

    pool.retain_clients(|_| true);

    assert_eq!(pool.server_names().count(), 3);
}

#[test]
fn test_retain_clients_preserves_arc_identity() {
    let mut state = McpState::new(vec![]);
    let client = make_test_client("keep");
    state
        .owned_clients
        .insert("keep".to_string(), Arc::clone(&client));
    state
        .owned_clients
        .insert("drop".to_string(), make_test_client("drop"));
    let mut pool = SharedMcpPool::from_state(&state);

    pool.retain_clients(|name| name == "keep");

    assert!(Arc::ptr_eq(pool.get_client("keep").unwrap(), &client));
}

fn make_mcp_tool(server_name: &str, name: &str) -> McpTool {
    McpTool::new(
        name.to_string(),
        "test desc".to_string(),
        server_name.to_string(),
        Arc::new(Mutex::new(McpState::new(vec![]))),
        serde_json::json!({}),
        None,
    )
}

#[test]
fn qualified_mcp_name_parser_accepts_structurally_valid_tool_ids() {
    for (name, expected) in [
        ("linear__list_issues", ("linear", "list_issues")),
        ("123__lookup", ("123", "lookup")),
        ("server:scope__tool", ("server:scope", "tool")),
    ] {
        let (id, server, tool) = parse_mcp_qualified_name(name).expect("valid qualified ID");
        assert_eq!(id.as_str(), name);
        assert_eq!((server, tool), expected);
        assert_eq!(
            parse_mcp_tool_name(name),
            Some((expected.0.to_owned(), expected.1.to_owned()))
        );
    }
}

#[test]
fn qualified_mcp_name_parser_rejects_malformed_names() {
    for name in [
        "server__part__tool",
        "server__tool__part",
        "foo___bar",
        "foo____bar",
        "__tool",
        "server__",
        "server",
        "",
        "server__bad.tool",
    ] {
        assert!(
            parse_mcp_qualified_name(name).is_none(),
            "unexpectedly accepted {name:?}"
        );
    }
}

#[test]
fn into_registration_validates_qualified_name() {
    let registration = make_mcp_tool("linear", "list_issues")
        .into_registration()
        .expect("should register");
    assert_eq!(registration.name, "linear__list_issues");

    let digit_tool = make_mcp_tool("auth", "2fa_enable")
        .into_registration()
        .expect("digit-leading tool segments are catalog-valid");
    assert_eq!(digit_tool.name, "auth__2fa_enable");

    for (server, tool) in [
        ("server__part", "tool"),
        ("server", "tool__part"),
        ("foo_", "bar"),
        ("foo", "_bar"),
        ("foo_", "_bar"),
        ("", "tool"),
        ("server", ""),
        ("123", "lookup"),
        ("server:scope", "tool"),
    ] {
        assert!(
            make_mcp_tool(server, tool).into_registration().is_err(),
            "unexpectedly registered {server:?} and {tool:?}"
        );
    }
}

#[test]
fn into_registration_admits_qualified_names_longer_than_provider_64() {
    let server_62 = format!("a{}", "b".repeat(61));
    let qualified = format!("{server_62}__b");
    assert_eq!(qualified.len(), 65);
    assert!(parse_mcp_qualified_name(&qualified).is_some());
    assert!(validate_tool_name(&qualified).is_err());
    let registration = make_mcp_tool(&server_62, "b")
        .into_registration()
        .expect("qualified catalog keys may exceed the 64-char provider budget");
    assert_eq!(registration.name, qualified);
}

#[test]
fn test_is_retriable_transport_closed() {
    assert!(is_retriable_transport_error(&ServiceError::TransportClosed));
}

#[test]
fn test_is_retriable_transport_send() {
    let err = ServiceError::TransportSend(rmcp::transport::DynamicTransportError::from_parts(
        "test",
        std::any::TypeId::of::<()>(),
        Box::new(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "connection reset",
        )),
    ));
    assert!(is_retriable_transport_error(&err));
}

#[test]
fn test_not_retriable_unexpected_response() {
    assert!(!is_retriable_transport_error(
        &ServiceError::UnexpectedResponse
    ));
}

#[test]
fn test_not_retriable_cancelled() {
    assert!(!is_retriable_transport_error(&ServiceError::Cancelled {
        reason: Some("shutdown".to_string()),
    }));
}

#[test]
fn test_not_retriable_timeout() {
    assert!(!is_retriable_transport_error(&ServiceError::Timeout {
        timeout: std::time::Duration::from_secs(30),
    }));
}

fn mcp_service_err(code: i32) -> ServiceError {
    ServiceError::McpError(rmcp::ErrorData::new(
        rmcp::model::ErrorCode(code),
        "boom",
        None,
    ))
}

#[test]
fn should_recover_mcp_error_recovers_everything_outside_excluded_set() {
    assert!(should_recover_mcp_error(-32603));
    assert!(should_recover_mcp_error(-32002));
    assert!(should_recover_mcp_error(-32000));
    assert!(should_recover_mcp_error(-32099));
    assert!(should_recover_mcp_error(-32100));
    assert!(should_recover_mcp_error(0));
    assert!(should_recover_mcp_error(1));
    assert!(should_recover_mcp_error(i32::MIN));
    assert!(should_recover_mcp_error(i32::MAX));
}

#[test]
fn should_recover_mcp_error_skips_deterministic_client_errors() {
    assert!(!should_recover_mcp_error(-32700));
    assert!(!should_recover_mcp_error(-32600));
    assert!(!should_recover_mcp_error(-32601));
    assert!(!should_recover_mcp_error(-32602));
}

#[test]
fn should_recover_service_error_http_mcperror_recoverable() {
    assert!(should_recover_service_error(
        &mcp_service_err(-32603),
        true,
        false,
        false,
    ));
}

#[test]
fn should_recover_service_error_http_mcperror_invalid_params_skipped() {
    assert!(!should_recover_service_error(
        &mcp_service_err(-32602),
        true,
        false,
        false,
    ));
}

#[test]
fn should_recover_service_error_stdio_mcperror_not_recovered() {
    assert!(!should_recover_service_error(
        &mcp_service_err(-32603),
        false,
        false,
        false,
    ));
}

#[test]
fn should_recover_service_error_mcperror_at_most_once_per_dispatch() {
    assert!(!should_recover_service_error(
        &mcp_service_err(-32603),
        true,
        false,
        true,
    ));
}

#[test]
fn should_recover_service_error_http_mcperror_auth_rejection_not_recovered() {
    let auth_err = ServiceError::McpError(rmcp::ErrorData::new(
        rmcp::model::ErrorCode(-32603),
        "Unauthorized: token expired",
        None,
    ));
    assert!(!should_recover_service_error(&auth_err, true, false, false));
    let session_err = ServiceError::McpError(rmcp::ErrorData::new(
        rmcp::model::ErrorCode(-32603),
        "session not found",
        None,
    ));
    assert!(should_recover_service_error(
        &session_err,
        true,
        false,
        false
    ));
}

#[test]
fn should_recover_service_error_transport_errors_always_recover() {
    assert!(should_recover_service_error(
        &ServiceError::TransportClosed,
        true,
        false,
        false
    ));
    assert!(should_recover_service_error(
        &ServiceError::TransportClosed,
        false,
        false,
        false
    ));
    assert!(should_recover_service_error(
        &ServiceError::TransportClosed,
        true,
        false,
        true
    ));
}

#[test]
fn should_recover_service_error_other_non_transport_not_recovered() {
    assert!(!should_recover_service_error(
        &ServiceError::UnexpectedResponse,
        true,
        false,
        false
    ));
    assert!(!should_recover_service_error(
        &ServiceError::Timeout {
            timeout: std::time::Duration::from_secs(30),
        },
        true,
        false,
        false
    ));
}

#[tokio::test]
async fn recover_and_retry_surfaces_original_error_when_recover_fails() {
    let config = HttpConfig {
        url: "http://192.0.2.1:1/unreachable".to_string(),
        headers: vec![],
        local_agent_endpoint: false,
        bearer_token_file: None,
        headers_helper: None,
    };
    let overrides = McpClientTimeoutOverrides {
        startup_timeout_sec: Some(1),
        ..Default::default()
    };
    let client = Arc::new(McpClient::new_http(
        "wedged".to_string(),
        config,
        Some(&overrides),
        None,
    ));

    let tool = McpErasedTool {
        tool: McpTool::new(
            "do_thing".to_string(),
            "desc".to_string(),
            "wedged".to_string(),
            Arc::new(Mutex::new(McpState::new(vec![]))),
            serde_json::json!({"type": "object"}),
            None,
        ),
    };

    let original = mcp_service_err(-32603);
    let expected = call_error(&original);
    let params = CallToolRequestParams::new("do_thing");

    let mut reconnect_attempted = false;
    let mut is_timeout = false;
    let ew = fuigo_session_events::EventWriter::noop();

    let delivery = CallDelivery::default();
    delivery.mark_sent();
    let err = tool
        .recover_and_retry(
            &client,
            None,
            &client.request_tracker.begin_request(),
            params,
            std::time::Duration::from_secs(1),
            1,
            original,
            false,
            &mut reconnect_attempted,
            &mut is_timeout,
            &mut false,
            &ew,
            &delivery,
        )
        .await
        .expect_err("recover must fail against an unreachable host");

    assert_eq!(err.to_string(), expected, "original error must be surfaced");
    assert!(reconnect_attempted, "reconnect attempt must be flagged");
    assert!(!is_timeout, "a recover failure is not a tool timeout");
}

use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy)]
enum CallToolBehavior {
    ErrorThenOk {
        code: i32,
    },
    AlwaysError {
        code: i32,
    },
    HangThenOk {
        hang_ms: u64,
    },
    /// The first `tools/call` gets an HTTP 401 challenge (refused unrun); later ones hang `hang_ms`.
    ChallengeThenHang {
        hang_ms: u64,
    },
    /// The first `tools/call` gets an HTTP 401 challenge (refused unrun); later ones succeed.
    ChallengeThenOk,
    /// The first `tools/call` gets a JSON-RPC "Unauthorized" error; later ones succeed.
    UnauthorizedThenOk,
    HoldCall,
    /// Every `tools/call` succeeds with an empty `content` and only `structuredContent`.
    StructuredOnly,
    /// SEP-2322: first `tools/call` returns `input_required` with a form
    /// elicitation and a `requestState`; the retry completes.
    FormElicitThenOk,
    /// SEP-2322 + transport recovery: round 0 returns `input_required`, the
    /// retry is refused with an HTTP 401 challenge (so it never ran), and the
    /// post-recovery retry completes.
    FormElicitThenErrorThenOk,
    /// SEP-2322 URL mode: round 0 returns a URL elicitation + `requestState`,
    /// round 1 returns a `requestState`-only `input_required` (out-of-band
    /// interaction still pending), round 2 completes.
    UrlElicitThenStateOnlyThenOk,
}

#[derive(Clone)]
struct FakeMcpHandles {
    inits: Arc<AtomicUsize>,
    /// `server/discover` probes received.
    discovers: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
    init_version: Arc<parking_lot::Mutex<Option<String>>>,
    init_user_agents: Arc<parking_lot::Mutex<Vec<String>>>,
    /// `capabilities` object from the last `initialize` request.
    init_capabilities: Arc<parking_lot::Mutex<Option<serde_json::Value>>>,
    /// Raw `tools/call` request bodies, for asserting MRTR retry wire shapes.
    call_bodies: Arc<parking_lot::Mutex<Vec<serde_json::Value>>>,
    /// `MCP-Protocol-Version` header of each `tools/call`, parallel to `call_bodies`.
    call_version_headers: Arc<parking_lot::Mutex<Vec<Vec<String>>>>,
    call_gate: Arc<tokio::sync::Semaphore>,
    call_entered: Arc<tokio::sync::Notify>,
}

fn header_values(
    headers: &axum::http::HeaderMap,
    name: axum::http::header::HeaderName,
) -> Vec<String> {
    headers
        .get_all(name)
        .iter()
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .collect()
}

/// How the fake reacts to the SEP-2575 `server/discover` probe.
#[derive(Clone, Copy, Default)]
enum DiscoverBehavior {
    /// JSON-RPC method-not-found — the typical legacy SDK reaction.
    #[default]
    MethodNotFound,
    /// A modern server: discover succeeds with 2026-07-28.
    Modern,
    /// Legacy middleware that 500s the probe with a non-JSON body — one of the
    /// malformed shapes that must still fall back to `initialize`.
    NonJsonServerError,
    /// A server that ACCEPTS `server/discover` and never answers it, so the probe
    /// phase burns its whole [`McpClient::probe_timeout_secs`] before the legacy fallback.
    Swallow,
}

#[derive(Clone, Default)]
struct FakeMcpOptions {
    discover: DiscoverBehavior,
    /// When set, `initialize` is rejected with an "Unauthorized" JSON-RPC
    /// error, for asserting that fallback errors keep their auth classification.
    init_unauthorized: bool,
    init_auth_refusals: usize,
    /// Delay before every `initialize` reply. Lets a legacy phase fail just SHORT of
    /// `startup_timeout_sec`, which is what fires the protocol-version fallback retry
    /// (`serve_legacy` maps a pre-window failure to `HandshakeFailed`, not `Timeout`).
    init_delay_ms: u64,
    /// `initialize` requests from this 0-based index on are accepted and never answered,
    /// so that phase burns its whole `startup_timeout_sec`.
    init_hang_from: Option<usize>,
    /// Accept `tools/list` and never answer it: the post-handshake round-trip stalls.
    list_hang: bool,
    /// Serve no `GET /mcp` stream (405), as an OAuth host whose discovery probes the resource URL.
    post_only: bool,
}

#[derive(Clone)]
struct FakeMcpState {
    behavior: CallToolBehavior,
    options: FakeMcpOptions,
    handles: FakeMcpHandles,
}

async fn fake_handle_post(
    axum::extract::State(state): axum::extract::State<FakeMcpState>,
    headers: axum::http::HeaderMap,
    axum::Json(req): axum::Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let id = req["id"].clone();
    let ok = || {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id.clone(),
            "result": {"content": [{"type": "text", "text": "ok"}], "isError": false},
        })
    };
    let err = |code: i32, msg: String| {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id.clone(),
            "error": {"code": code, "message": msg},
        })
    };
    let challenge = || {
        (
            axum::http::StatusCode::UNAUTHORIZED,
            [("www-authenticate", "Bearer realm=\"fake\"")],
        )
            .into_response()
    };
    match req["method"].as_str() {
        Some("initialize") => {
            let init_n = state.handles.inits.fetch_add(1, Ordering::Relaxed);
            *state.handles.init_version.lock() =
                req["params"]["protocolVersion"].as_str().map(str::to_owned);
            *state.handles.init_capabilities.lock() = Some(req["params"]["capabilities"].clone());
            state
                .handles
                .init_user_agents
                .lock()
                .extend(header_values(&headers, axum::http::header::USER_AGENT));
            if state
                .options
                .init_hang_from
                .is_some_and(|from| init_n >= from)
            {
                std::future::pending::<()>().await;
            }
            if state.options.init_delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(
                    state.options.init_delay_ms,
                ))
                .await;
            }
            if state.options.init_unauthorized || init_n < state.options.init_auth_refusals {
                return axum::Json(err(-32001, "Unauthorized: token expired".to_string()))
                    .into_response();
            }
            // A SEP-2575 session-less server has no `initialize` at all: the request reaches
            // JSON-RPC dispatch and gets method-not-found, exactly like a legacy server's
            // reaction to `server/discover`.
            if matches!(state.options.discover, DiscoverBehavior::Modern) {
                return axum::Json(err(-32601, "Method not found".to_string())).into_response();
            }
            let result = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id.clone(),
                "result": {
                    "protocolVersion": req["params"]["protocolVersion"].clone(),
                    "capabilities": {},
                    "serverInfo": {"name": "fake", "version": "0.0.0"},
                },
            });
            ([("mcp-session-id", "fake-session")], axum::Json(result)).into_response()
        }
        Some("server/discover") => {
            state.handles.discovers.fetch_add(1, Ordering::Relaxed);
            match state.options.discover {
                DiscoverBehavior::Modern => axum::Json(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id.clone(),
                    "result": {
                        "resultType": "complete",
                        "supportedVersions": ["2026-07-28"],
                        "capabilities": {"tools": {}},
                        "ttlMs": 0,
                        "cacheScope": "private",
                        "_meta": {
                            "io.modelcontextprotocol/serverInfo": {"name": "fake", "version": "0.0.0"}
                        },
                    },
                }))
                .into_response(),
                // A legacy server: the SEP-2575 probe reaches JSON-RPC dispatch
                // and gets method-not-found.
                DiscoverBehavior::MethodNotFound => {
                    axum::Json(err(-32601, "Method not found".to_string())).into_response()
                }
                DiscoverBehavior::Swallow => {
                    std::future::pending::<()>().await;
                    unreachable!("`std::future::pending` never resolves")
                }
                DiscoverBehavior::NonJsonServerError => (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    "middleware exploded",
                )
                    .into_response(),
            }
        }
        Some("tools/list") if state.options.list_hang => {
            std::future::pending::<()>().await;
            unreachable!("`std::future::pending` never resolves")
        }
        Some("tools/list") => axum::Json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id.clone(),
            "result": {"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]},
        }))
        .into_response(),
        Some("tools/call") => {
            let n = state.handles.calls.fetch_add(1, Ordering::Relaxed);
            state.handles.call_bodies.lock().push(req.clone());
            state
                .handles
                .call_version_headers
                .lock()
                .push(header_values(
                    &headers,
                    axum::http::header::HeaderName::from_static("mcp-protocol-version"),
                ));
            let input_required = |result: serde_json::Value| {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id.clone(),
                    "result": result,
                })
            };
            match state.behavior {
                CallToolBehavior::ErrorThenOk { code } => {
                    if n == 0 {
                        axum::Json(err(code, "session expired".to_string())).into_response()
                    } else {
                        axum::Json(ok()).into_response()
                    }
                }
                CallToolBehavior::AlwaysError { code } => {
                    axum::Json(err(code, format!("attempt {}", n + 1))).into_response()
                }
                CallToolBehavior::HangThenOk { hang_ms } => {
                    if n == 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(hang_ms)).await;
                    }
                    axum::Json(ok()).into_response()
                }
                CallToolBehavior::ChallengeThenHang { hang_ms } => {
                    if n == 0 {
                        challenge()
                    } else {
                        tokio::time::sleep(std::time::Duration::from_millis(hang_ms)).await;
                        axum::Json(ok()).into_response()
                    }
                }
                CallToolBehavior::ChallengeThenOk => {
                    if n == 0 {
                        challenge()
                    } else {
                        axum::Json(ok()).into_response()
                    }
                }
                CallToolBehavior::UnauthorizedThenOk => {
                    if n == 0 {
                        axum::Json(err(-32001, "Unauthorized: token expired".to_string()))
                            .into_response()
                    } else {
                        axum::Json(ok()).into_response()
                    }
                }
                CallToolBehavior::HoldCall => {
                    state.handles.call_entered.notify_one();
                    state.handles.call_gate.acquire().await.unwrap().forget();
                    axum::Json(ok()).into_response()
                }
                CallToolBehavior::StructuredOnly => axum::Json(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id.clone(),
                    "result": {"content": [], "structuredContent": {"ticket": 4242}},
                }))
                .into_response(),
                CallToolBehavior::FormElicitThenOk => {
                    if n == 0 {
                        axum::Json(input_required(serde_json::json!({
                            "resultType": "input_required",
                            "inputRequests": {
                                "user_email": {
                                    "method": "elicitation/create",
                                    "params": {
                                        "mode": "form",
                                        "message": "Please provide your email",
                                        "requestedSchema": {
                                            "type": "object",
                                            "properties": {
                                                "email": {"type": "string", "format": "email"}
                                            },
                                            "required": ["email"]
                                        }
                                    }
                                }
                            },
                            "requestState": "sealed-round-1",
                        })))
                        .into_response()
                    } else {
                        axum::Json(ok()).into_response()
                    }
                }
                CallToolBehavior::FormElicitThenErrorThenOk => match n {
                    0 => axum::Json(input_required(serde_json::json!({
                        "resultType": "input_required",
                        "inputRequests": {
                            "user_email": {
                                "method": "elicitation/create",
                                "params": {
                                    "mode": "form",
                                    "message": "Please provide your email",
                                    "requestedSchema": {
                                        "type": "object",
                                        "properties": {
                                            "email": {"type": "string", "format": "email"}
                                        },
                                        "required": ["email"]
                                    }
                                }
                            }
                        },
                        "requestState": "sealed-round-1",
                    })))
                    .into_response(),
                    1 => challenge(),
                    _ => axum::Json(ok()).into_response(),
                },
                CallToolBehavior::UrlElicitThenStateOnlyThenOk => match n {
                    0 => axum::Json(input_required(serde_json::json!({
                        "resultType": "input_required",
                        "inputRequests": {
                            "user_auth": {
                                "method": "elicitation/create",
                                "params": {
                                    "mode": "url",
                                    "message": "Connect your account",
                                    "url": "https://example.com/connect",
                                    "elicitationId": "e-42"
                                }
                            }
                        },
                        "requestState": "sealed-url-1",
                    })))
                    .into_response(),
                    1 => axum::Json(input_required(serde_json::json!({
                        "resultType": "input_required",
                        "requestState": "sealed-url-2",
                    })))
                    .into_response(),
                    _ => axum::Json(ok()).into_response(),
                },
            }
        }
        _ => axum::http::StatusCode::ACCEPTED.into_response(),
    }
}

async fn fake_handle_get() -> axum::response::Response {
    use axum::response::IntoResponse;
    let body =
        axum::body::Body::from_stream(futures::stream::pending::<Result<String, std::io::Error>>());
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        body,
    )
        .into_response()
}

async fn spawn_test_http_server(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let addr = listener.local_addr().expect("test server addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/mcp")
}

async fn spawn_fake_mcp(behavior: CallToolBehavior) -> (String, FakeMcpHandles) {
    spawn_fake_mcp_with(behavior, FakeMcpOptions::default()).await
}

/// A SEP-2575 modern server: `server/discover` succeeds and `initialize` is
/// never expected on the wire.
async fn spawn_fake_mcp_modern(behavior: CallToolBehavior) -> (String, FakeMcpHandles) {
    spawn_fake_mcp_with(
        behavior,
        FakeMcpOptions {
            discover: DiscoverBehavior::Modern,
            ..Default::default()
        },
    )
    .await
}

async fn spawn_fake_mcp_with(
    behavior: CallToolBehavior,
    options: FakeMcpOptions,
) -> (String, FakeMcpHandles) {
    let (app, handles) = fake_mcp_router(behavior, options);
    (spawn_test_http_server(app).await, handles)
}

fn fake_mcp_router(
    behavior: CallToolBehavior,
    options: FakeMcpOptions,
) -> (axum::Router, FakeMcpHandles) {
    let handles = FakeMcpHandles {
        inits: Arc::new(AtomicUsize::new(0)),
        discovers: Arc::new(AtomicUsize::new(0)),
        calls: Arc::new(AtomicUsize::new(0)),
        init_version: Arc::new(parking_lot::Mutex::new(None)),
        init_user_agents: Arc::new(parking_lot::Mutex::new(Vec::new())),
        init_capabilities: Arc::new(parking_lot::Mutex::new(None)),
        call_bodies: Arc::new(parking_lot::Mutex::new(Vec::new())),
        call_version_headers: Arc::new(parking_lot::Mutex::new(Vec::new())),
        call_gate: Arc::new(tokio::sync::Semaphore::new(0)),
        call_entered: Arc::default(),
    };
    let mcp = if options.post_only {
        axum::routing::post(fake_handle_post)
    } else {
        axum::routing::get(fake_handle_get).post(fake_handle_post)
    };
    let app = axum::Router::new()
        .route("/mcp", mcp)
        .with_state(FakeMcpState {
            behavior,
            options,
            handles: handles.clone(),
        });
    (app, handles)
}

/// A client whose startup budget exceeds the `server/discover` probe timeout,
/// so the handshake runs the probe phase before any legacy fallback.
fn fake_http_client_probing(url: &str, tool_timeout_sec: u64) -> Arc<McpClient> {
    fake_http_client_with_startup(
        url,
        McpClient::DISCOVER_PROBE_TIMEOUT_SECS + 5,
        tool_timeout_sec,
    )
}

fn fake_http_client_with_startup(
    url: &str,
    startup_timeout_sec: u64,
    tool_timeout_sec: u64,
) -> Arc<McpClient> {
    let overrides = McpClientTimeoutOverrides {
        startup_timeout_sec: Some(startup_timeout_sec),
        tool_timeout_sec: Some(tool_timeout_sec),
        ..Default::default()
    };
    fake_http_client_with_overrides(url, overrides)
}

fn fake_http_client(url: &str, tool_timeout_sec: u64) -> Arc<McpClient> {
    let overrides = McpClientTimeoutOverrides {
        startup_timeout_sec: Some(5),
        tool_timeout_sec: Some(tool_timeout_sec),
        ..Default::default()
    };
    fake_http_client_with_overrides(url, overrides)
}

fn fake_http_client_with_overrides(
    url: &str,
    overrides: McpClientTimeoutOverrides,
) -> Arc<McpClient> {
    Arc::new(McpClient::new_http(
        "fake".to_string(),
        HttpConfig {
            url: url.to_string(),
            headers: vec![],
            local_agent_endpoint: false,
            bearer_token_file: None,
            headers_helper: None,
        },
        Some(&overrides),
        None,
    ))
}

/// The tool for `client`, published as server `fake` the way `run` finds it (a parked call sends only to
/// the published client).
fn fake_echo_tool(client: &Arc<McpClient>) -> McpErasedTool {
    let mut state = McpState::new(vec![]);
    state
        .owned_clients
        .insert("fake".to_string(), Arc::clone(client));
    McpErasedTool {
        tool: McpTool::new(
            "echo".to_string(),
            "echo desc".to_string(),
            "fake".to_string(),
            Arc::new(Mutex::new(state)),
            serde_json::json!({"type": "object"}),
            None,
        ),
    }
}

fn event_types(jsonl: &str) -> Vec<serde_json::Value> {
    jsonl
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .collect()
}

// ── Protocol-version downgrade (GitHub-shaped server) ────────────────────────

/// Mirrors api.githubcopilot.com/mcp as observed 2026-09-12: `initialize` at a version newer than
/// 2025-11-25 is answered 200 with `protocolVersion: 2025-11-25`, but the session is bound to the
/// version the client REQUESTED - every later request whose `mcp-protocol-version` header differs
/// from that (rmcp sends the negotiated one, starting with `notifications/initialized`) is
/// `400 invalid session`. Initialising at 2025-11-25 (or older) gives a working session.
#[derive(Clone, Default)]
struct GithubLikeHandles {
    /// `protocolVersion` of every `initialize`, in order.
    init_versions: Arc<parking_lot::Mutex<Vec<String>>>,
    /// session id -> the version that session was initialised WITH (not the negotiated one).
    sessions: Arc<parking_lot::Mutex<std::collections::HashMap<String, String>>>,
    rejected: Arc<AtomicUsize>,
}

const GITHUB_LIKE_MAX_VERSION: &str = "2025-11-25";

async fn github_like_handle_post(
    axum::extract::State(handles): axum::extract::State<GithubLikeHandles>,
    headers: axum::http::HeaderMap,
    axum::Json(req): axum::Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let id = req["id"].clone();
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    if req["method"].as_str() == Some("initialize") {
        let requested = req["params"]["protocolVersion"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let negotiated = if requested.as_str() > GITHUB_LIKE_MAX_VERSION {
            GITHUB_LIKE_MAX_VERSION.to_owned()
        } else {
            requested.clone()
        };
        let session = format!("s{}", handles.init_versions.lock().len() + 1);
        handles.init_versions.lock().push(requested.clone());
        handles.sessions.lock().insert(session.clone(), requested);
        let result = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": negotiated,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "github-like", "version": "0.0.0"},
            },
        });
        return ([("mcp-session-id", session)], axum::Json(result)).into_response();
    }
    let bound_version =
        header("mcp-session-id").and_then(|s| handles.sessions.lock().get(&s).cloned());
    if bound_version.is_none() || bound_version != header("mcp-protocol-version") {
        handles.rejected.fetch_add(1, Ordering::Relaxed);
        return (axum::http::StatusCode::BAD_REQUEST, "invalid session").into_response();
    }
    match req["method"].as_str() {
        Some("tools/list") => axum::Json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"tools": [{"name": "get_me", "inputSchema": {"type": "object"}}]},
        }))
        .into_response(),
        _ => axum::http::StatusCode::ACCEPTED.into_response(),
    }
}

async fn spawn_github_like_mcp() -> (String, GithubLikeHandles) {
    let handles = GithubLikeHandles::default();
    let app = axum::Router::new()
        .route(
            "/mcp",
            axum::routing::get(|| async { axum::http::StatusCode::METHOD_NOT_ALLOWED })
                .post(github_like_handle_post),
        )
        .with_state(handles.clone());
    (spawn_test_http_server(app).await, handles)
}

#[tokio::test(flavor = "multi_thread")]
async fn http_handshake_falls_back_to_the_previous_protocol_version_when_the_server_rejects_the_session()
 {
    let (url, handles) = spawn_github_like_mcp().await;
    let client = fake_http_client(&url, 5);
    let service = client.ensure_initialized().await.expect("handshake");

    // First initialise at the requested version (whose session the server then rejects), second
    // at the fallback.
    assert_eq!(
        *handles.init_versions.lock(),
        vec![
            REQUESTED_PROTOCOL_VERSION.as_str().to_owned(),
            FALLBACK_PROTOCOL_VERSION.as_str().to_owned()
        ]
    );
    assert_eq!(FALLBACK_PROTOCOL_VERSION.as_str(), GITHUB_LIKE_MAX_VERSION);
    assert!(
        handles.rejected.load(Ordering::Relaxed) >= 1,
        "the first session must have been rejected"
    );
    assert_eq!(
        service
            .peer_info()
            .map(|info| info.protocol_version.as_str().to_owned()),
        Some(GITHUB_LIKE_MAX_VERSION.to_owned())
    );
    // The live session is the second one: its requests carry the version it was initialised
    // with, so the server accepts them. Without the fallback the handshake itself fails.
    let tools = service
        .list_tools(None)
        .await
        .expect("tools/list on the re-initialised session");
    assert_eq!(
        tools
            .tools
            .iter()
            .map(|t| t.name.as_ref())
            .collect::<Vec<_>>(),
        vec!["get_me"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn http_handshake_initialises_once_when_the_server_speaks_the_requested_version() {
    // The stock fake echoes the requested version back: no downgrade, no second `initialize`.
    let (url, handles) = spawn_fake_mcp(CallToolBehavior::HangThenOk { hang_ms: 0 }).await;
    let client = fake_http_client(&url, 5);
    client.ensure_initialized().await.expect("handshake");
    assert_eq!(handles.inits.load(Ordering::Relaxed), 1);
    assert_eq!(
        handles.init_version.lock().as_deref(),
        Some(REQUESTED_PROTOCOL_VERSION.as_str())
    );
}

// ── SEP-2575 `server/discover` probe phase ───────────────────────────────────

/// The probe phase shrinks to the startup budget instead of being skipped: a short budget
/// still negotiates modern servers, it just gives `server/discover` less time.
#[test]
fn probe_timeout_tracks_short_startup_budgets() {
    let url = "http://127.0.0.1:1/mcp";
    assert_eq!(
        fake_http_client_with_startup(url, 5, 5).probe_timeout_secs(),
        5
    );
    assert_eq!(
        fake_http_client_with_startup(url, McpClient::DISCOVER_PROBE_TIMEOUT_SECS, 5)
            .probe_timeout_secs(),
        McpClient::DISCOVER_PROBE_TIMEOUT_SECS
    );
    assert_eq!(
        fake_http_client_with_startup(url, McpClient::DISCOVER_PROBE_TIMEOUT_SECS + 5, 5)
            .probe_timeout_secs(),
        McpClient::DISCOVER_PROBE_TIMEOUT_SECS
    );
}

/// Waiters parked on an in-flight handshake must budget for both phases: the
/// holder can legitimately take probe + startup, so a `startup_timeout_sec`-only
/// wait would time out concurrent first tool calls.
#[test]
fn handshake_budget_covers_the_probe_phase() {
    let url = "http://127.0.0.1:1/mcp";
    assert_eq!(
        fake_http_client_with_startup(url, 5, 5).handshake_budget_secs(),
        10
    );
    let long = McpClient::DISCOVER_PROBE_TIMEOUT_SECS + 5;
    assert_eq!(
        fake_http_client_with_startup(url, long, 5).handshake_budget_secs(),
        long + McpClient::DISCOVER_PROBE_TIMEOUT_SECS
    );
}

/// A deadline-sized client on the transport of the caller's choosing. Deadline-driven callers
/// hand the client the DEADLINE, not a startup budget: only the client knows which handshake
/// phases its transport runs.
fn deadline_overrides(deadline_secs: u64) -> McpClientTimeoutOverrides {
    McpClientTimeoutOverrides {
        handshake_deadline_sec: Some(deadline_secs),
        tool_timeout_sec: Some(5),
        ..Default::default()
    }
}

/// A real stdio client. `sleep` never reads its stdin, so the legacy `initialize` can only end at
/// its own window — the shape of a hung stdio server, and the one transport that runs no probe.
#[cfg(unix)]
async fn fake_stdio_client_with_overrides(overrides: McpClientTimeoutOverrides) -> Arc<McpClient> {
    let mut cmd = Command::new("sleep");
    cmd.arg("120").kill_on_drop(true);
    fuigo_tools::util::detach_command(&mut cmd);
    let (transport, _stderr) = SafeTokioChildProcess::spawn(
        cmd,
        None,
        ProcessScope::new(),
        None,
        "stdio-srv".to_string(),
        fuigo_session_events::EventWriter::noop(),
    )
    .await
    .expect("spawn stdio test child");
    Arc::new(McpClient::new_stdio(
        "stdio-srv".to_string(),
        transport,
        Some(&overrides),
        None,
    ))
}

/// A real ACP client: in-process bridge, so it probes but has no server-side session to fall back
/// for. The invoker never answers; none of these tests drive a handshake through it.
#[cfg_attr(not(unix), allow(dead_code))]
fn fake_acp_client_with_overrides(overrides: McpClientTimeoutOverrides) -> Arc<McpClient> {
    use crate::acp_transport::AcpReverseInvoker;

    struct NeverInvoker;
    #[async_trait::async_trait]
    impl AcpReverseInvoker for NeverInvoker {
        async fn invoke(
            &self,
            _server_id: &str,
            _message: serde_json::Value,
            _timeout: std::time::Duration,
        ) -> Result<serde_json::Value, String> {
            std::future::pending().await
        }
    }

    Arc::new(McpClient::new_acp(
        "acp-srv".to_string(),
        "srv_0".to_string(),
        Arc::new(NeverInvoker),
        Some(&overrides),
        None,
    ))
}

/// The probing half of the deadline split, unchanged from upstream: a transport that runs
/// `server/discover` must keep that window OUT of its legacy phase, or a swallowed probe burns
/// the entire deadline in phase 1 and the `initialize` never runs.
#[test]
fn max_startup_within_deadline_fits_the_probe_phase() {
    let probe = McpClient::DISCOVER_PROBE_TIMEOUT_SECS;
    // Room for a full probe plus the legacy window: probe + startup == deadline.
    assert_eq!(McpClient::max_startup_within_deadline(30), 30 - probe);
    assert_eq!(McpClient::max_startup_within_deadline(2 * probe), probe);
    // Shorter deadlines split evenly: the probe timeout tracks the startup budget.
    assert_eq!(
        McpClient::max_startup_within_deadline(2 * probe - 1),
        probe - 1
    );
    assert_eq!(McpClient::max_startup_within_deadline(10), 5);
    assert_eq!(McpClient::max_startup_within_deadline(6), 3);
}

/// The invariant the `drive_server_starts` comment actually claims: a hung handshake fails with
/// THIS SERVER's error before the shared deadline has to cancel it — on every transport.
///
/// That needs two things a transport-blind startup budget cannot give:
/// - stdio keeps the WHOLE deadline for its `initialize`. It runs no probe
///   (`try_handshake` sends it straight to `serve_legacy`), so reserving a probe window costs a
///   cold-start `npx`/`uvx` server ten seconds of a phase it never runs.
/// - the worst case, not one attempt, is what fits. `handshake_budget_secs() <= deadline` was
///   the quantity the old test pinned, and it is not the quantity that matters: plain HTTP adds
///   a protocol-version fallback on top, for `2 * deadline - probe` against a `deadline`-long
///   drive. `ensure_initialized` bounds its retries by the deadline's remainder, which is what
///   makes the worst case fit without shrinking anyone's first attempt.
#[cfg(unix)]
#[tokio::test]
async fn a_handshake_deadline_bounds_the_worst_case_on_every_transport() {
    let url = "http://127.0.0.1:1/mcp";
    for deadline in [0u64, 1, 2, 3, 6, 10, 12, 19, 20, 30, 45, 60] {
        let floor = deadline.max(McpClient::MIN_HANDSHAKE_DEADLINE_SECS);
        let stdio = fake_stdio_client_with_overrides(deadline_overrides(deadline)).await;
        let acp = fake_acp_client_with_overrides(deadline_overrides(deadline));
        let http = fake_http_client_with_overrides(url, deadline_overrides(deadline));
        let oauth = fake_http_auth_client_with_deadline(url, deadline).await;
        for (label, client) in [
            ("stdio", &stdio),
            ("acp", &acp),
            ("http", &http),
            ("oauth", &oauth),
        ] {
            assert!(
                client.handshake_worst_case_secs() <= floor,
                "{label} at a {deadline}s deadline: worst case {}s exceeds it",
                client.handshake_worst_case_secs(),
            );
        }
        // Stdio keeps the whole deadline (capped by the configured default, as every transport
        // is): no probe phase means no reservation for one.
        assert_eq!(
            stdio.startup_timeout_sec(),
            DEFAULT_STARTUP_TIMEOUT_SECS.min(deadline.max(1)),
            "stdio at a {deadline}s deadline must keep its whole `initialize` window",
        );
        assert_eq!(stdio.probe_phase_secs(), 0);
        // The probing transports split the deadline, exactly as upstream does.
        assert_eq!(
            acp.startup_timeout_sec(),
            DEFAULT_STARTUP_TIMEOUT_SECS.min(McpClient::max_startup_within_deadline(deadline)),
        );
        assert_eq!(http.startup_timeout_sec(), acp.startup_timeout_sec());
    }

    // The concrete case the bind path ships: a 30 s discovery deadline.
    let stdio = fake_stdio_client_with_overrides(deadline_overrides(30)).await;
    assert_eq!(stdio.startup_timeout_sec(), 30, "v1.0.19 parity for stdio");
    assert!(
        stdio.startup_timeout_sec() > McpClient::max_startup_within_deadline(30),
        "a transport-blind budget would hand stdio {}s",
        McpClient::max_startup_within_deadline(30),
    );
    let http = fake_http_client_with_overrides("http://127.0.0.1:1/mcp", deadline_overrides(30));
    assert_eq!(http.startup_timeout_sec(), 20);
    // Unclamped, plain HTTP's worst case here is probe 10 + startup 20 + the fallback's second
    // startup 20 = 50 s against a 30 s deadline. The deadline clamp is what brings it back.
    assert_eq!(
        http.handshake_budget_secs() + http.version_fallback_secs(),
        50
    );
    assert_eq!(http.handshake_worst_case_secs(), 30);
}

/// Without a deadline (the ordinary config path) nothing is clamped: retries keep running on
/// their own phase timeouts, exactly as they did before deadline-driven callers existed.
#[test]
fn no_deadline_means_no_clamp() {
    let http = fake_http_client_with_startup("http://127.0.0.1:1/mcp", 30, 5);
    assert_eq!(http.handshake_deadline_sec, None);
    assert_eq!(http.handshake_worst_case_secs(), 70);
    assert_eq!(
        http.remaining_handshake_window(std::time::Duration::ZERO),
        None,
    );
}

/// The retry window leaves the caller a margin that grows with its deadline: the slack between
/// this client's own error and the caller's cancellation is exactly that margin, and it has to
/// absorb the startup latency the client's clock does not see.
#[test]
fn the_retry_window_leaves_the_caller_a_proportional_margin() {
    let url = "http://127.0.0.1:1/mcp";
    let window = |deadline: u64, elapsed_secs: u64| {
        fake_http_client_with_overrides(url, deadline_overrides(deadline))
            .remaining_handshake_window(std::time::Duration::from_secs(elapsed_secs))
            .expect("a deadline was configured")
            .as_secs()
    };
    // Shipped bind deadline: margin 7, so a first attempt that failed fast leaves the retry more
    // than the 20 s startup budget it would use anyway.
    assert_eq!(window(30, 0), 23);
    assert_eq!(window(30, 3), 20);
    assert_eq!(window(30, 29), 0);
    // Short deadlines keep the two-second floor.
    assert_eq!(window(8, 0), 6);
    assert_eq!(window(2, 0), 0);
    for deadline in [2u64, 8, 12, 20, 30, 60] {
        let margin = deadline - window(deadline, 0);
        assert!(
            margin >= 2 && margin <= deadline,
            "{deadline}s -> margin {margin}s"
        );
    }
}

/// An OAuth-capable client, for the budget arithmetic. The manager only has to EXIST for
/// [`McpClient::handshake_worst_case_secs`] to admit a refresh retry, so it is pointed at a closed
/// port: construction must not touch the network.
#[cfg_attr(not(unix), allow(dead_code))]
async fn fake_http_auth_client_with_startup(url: &str, startup_timeout_sec: u64) -> Arc<McpClient> {
    let overrides = McpClientTimeoutOverrides {
        startup_timeout_sec: Some(startup_timeout_sec),
        tool_timeout_sec: Some(5),
        ..Default::default()
    };
    fake_http_auth_client_with_overrides(url, overrides).await
}

/// The OAuth client of [`fake_http_auth_client_with_startup`], sized from a caller deadline.
#[cfg_attr(not(unix), allow(dead_code))]
async fn fake_http_auth_client_with_deadline(url: &str, deadline_secs: u64) -> Arc<McpClient> {
    fake_http_auth_client_with_overrides(url, deadline_overrides(deadline_secs)).await
}

#[cfg_attr(not(unix), allow(dead_code))]
async fn fake_http_auth_client_with_overrides(
    url: &str,
    overrides: McpClientTimeoutOverrides,
) -> Arc<McpClient> {
    let manager = crate::http_policy::auth_manager("http://127.0.0.1:1/mcp")
        .await
        .expect("loopback auth manager");
    Arc::new(McpClient::new_http_auth(
        "fake".to_string(),
        HttpConfig {
            url: url.to_string(),
            headers: vec![],
            local_agent_endpoint: false,
            bearer_token_file: None,
            headers_helper: None,
        },
        Arc::new(tokio::sync::Mutex::new(manager)),
        crate::credentials::ObservedAccessToken::default(),
        None,
        Some(&overrides),
        None,
    ))
}

/// The worst case a handshake waiter has to sit through is NOT one `try_handshake`.
///
/// One `ensure_initialized` attempt runs the `server/discover` probe, the legacy `initialize`, and
/// — whenever that legacy phase fails before its window closes — the protocol-version fallback's
/// second legacy `initialize`: probe + 2 * startup, 10 + 30 + 30 = 70 s at the defaults.
/// (`serve_legacy` returns `HandshakeFailed`, not `Timeout`, for everything short of the window, so
/// the `!Timeout` gate on that retry does not suppress it.) An OAuth-capable client can then
/// refresh its token and run a further full handshake.
#[cfg(unix)]
#[tokio::test]
async fn handshake_worst_case_covers_the_fallback_and_the_oauth_refresh_retry() {
    let url = "http://127.0.0.1:1/mcp";
    // Plain HTTP at the 30 s default: probe 10 + startup 30 + the fallback's second startup 30.
    let http = fake_http_client_with_startup(url, 30, 5);
    assert_eq!(http.handshake_budget_secs(), 40);
    assert_eq!(http.version_fallback_secs(), 30);
    assert_eq!(http.handshake_worst_case_secs(), 70);

    // A REAL stdio client, not `McpClient::stub` — the stub holds a `PendingTransport::Http`, so
    // `restorable_http_transport` hands it a fallback retry and it is the wrong stand-in for a
    // transport that has none. Stdio runs no probe either: its budget is the startup window flat.
    let stdio_overrides = McpClientTimeoutOverrides {
        startup_timeout_sec: Some(30),
        tool_timeout_sec: Some(5),
        ..Default::default()
    };
    let stdio = fake_stdio_client_with_overrides(stdio_overrides.clone()).await;
    assert_eq!(stdio.probe_phase_secs(), 0);
    assert_eq!(stdio.handshake_budget_secs(), 30);
    assert_eq!(stdio.version_fallback_secs(), 0);
    assert_eq!(stdio.handshake_worst_case_secs(), 30);

    // ACP probes (the bridge is rebuildable) but holds no server-side session, so no fallback.
    let acp = fake_acp_client_with_overrides(stdio_overrides);
    assert_eq!(
        acp.probe_phase_secs(),
        McpClient::DISCOVER_PROBE_TIMEOUT_SECS
    );
    assert_eq!(acp.handshake_budget_secs(), 40);
    assert_eq!(acp.version_fallback_secs(), 0);
    assert_eq!(acp.handshake_worst_case_secs(), 40);

    // OAuth: a failed attempt (70), the refresh interlude (15), and a full retry. The retry runs
    // after the fallback block, so it is one `handshake_budget_secs()` (40), not another 70.
    let oauth = fake_http_auth_client_with_startup(url, 30).await;
    assert_eq!(
        oauth.handshake_worst_case_secs(),
        70 + McpClient::OAUTH_REFRESH_RETRY_ALLOWANCE_SECS + 40,
    );
    assert_eq!(oauth.handshake_worst_case_secs(), 125);
    // Every handshake waiter must clear the non-OAuth 70 s bound the comment at the fallback gate
    // records; the OAuth arm clears it with room for the second attempt.
    assert!(oauth.handshake_worst_case_secs() >= 70);
    assert!(http.handshake_worst_case_secs() >= 70);
}

/// The fallback's GATE and the budget that has to cover it must read the same fact.
///
/// `restorable_http_transport` decides whether the protocol-version retry can fire;
/// `version_fallback_secs` decides whether every waiter parked on the handshake budgets for it.
/// A client that budgets "no fallback" while its retry fires under-sizes every one of those
/// waiters — the round-1 failure, one level out. Both now read `transport_kind`, so the pair
/// cannot drift; this walks every `PendingTransport` shape the crate builds and pins that.
#[cfg(unix)]
#[tokio::test]
async fn the_fallback_gate_and_its_budget_read_the_same_transport_fact() {
    use crate::acp_transport::AcpReverseInvoker;

    struct NeverInvoker;
    #[async_trait::async_trait]
    impl AcpReverseInvoker for NeverInvoker {
        async fn invoke(
            &self,
            _server_id: &str,
            _message: serde_json::Value,
            _timeout: std::time::Duration,
        ) -> Result<serde_json::Value, String> {
            std::future::pending().await
        }
    }

    let http_config = HttpConfig {
        url: "http://127.0.0.1:1/mcp".to_string(),
        headers: vec![],
        local_agent_endpoint: false,
        bearer_token_file: None,
        headers_helper: None,
    };
    let auth_manager = Arc::new(tokio::sync::Mutex::new(
        crate::http_policy::auth_manager("http://127.0.0.1:1/mcp")
            .await
            .expect("loopback auth manager"),
    ));
    let mut cmd = Command::new("sleep");
    cmd.arg("120").kill_on_drop(true);
    fuigo_tools::util::detach_command(&mut cmd);
    let (stdio_transport, _stderr) = SafeTokioChildProcess::spawn(
        cmd,
        None,
        ProcessScope::new(),
        None,
        "stdio-srv".to_string(),
        fuigo_session_events::EventWriter::noop(),
    )
    .await
    .expect("spawn stdio test child");

    let shapes = [
        ("stdio", PendingTransport::Stdio(Box::new(stdio_transport))),
        (
            "acp",
            PendingTransport::Acp {
                server_id: "srv_0".to_string(),
                invoker: Arc::new(NeverInvoker),
            },
        ),
        ("http", PendingTransport::Http(http_config.clone())),
        (
            "http-auth",
            PendingTransport::HttpAuth {
                config: http_config,
                auth_manager,
            },
        ),
    ];
    // Every shape is built with `http_config: None` ON PURPOSE. That is not a contrived client:
    // it is exactly the shape `McpClient::stub` hands out — a `PendingTransport::Http` with no
    // `http_config` — and any future constructor can do the same. Under a budget keyed on
    // `http_config` the two HTTP shapes report "no fallback" while `restorable_http_transport`
    // hands their retry a fresh transport, and every waiter parked on them is under-sized.
    let overrides = McpClientTimeoutOverrides {
        startup_timeout_sec: Some(30),
        tool_timeout_sec: Some(5),
        ..Default::default()
    };
    for (label, pending) in shapes {
        let can_retry = restorable_http_transport(&pending).is_some();
        let client = McpClient::new_with_transport(
            label.to_string(),
            pending,
            Some(&overrides),
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(
            can_retry,
            client.version_fallback_secs() > 0,
            "{label}: the fallback GATE says the retry can{} fire, but the fallback BUDGET \
             allows {}s for it",
            if can_retry { "" } else { "not" },
            client.version_fallback_secs(),
        );
    }

    // The client-level consequence, on real clients: stdio and ACP provably cannot fire the
    // retry and budget zero for it.
    let stdio = fake_stdio_client_with_overrides(overrides.clone()).await;
    let acp = fake_acp_client_with_overrides(overrides);
    for (label, client) in [("stdio", &stdio), ("acp", &acp)] {
        assert_eq!(client.version_fallback_secs(), 0, "{label}");
        assert!(
            client
                .reconnect
                .as_ref()
                .and_then(restorable_http_transport)
                .is_none(),
            "{label}: no rebuildable HTTP transport, so the retry cannot fire",
        );
    }
}

/// Regression (U110): a waiter parked on `init_done` must budget for the holder's whole
/// `ensure_initialized`, not for one `handshake_budget_secs()`.
///
/// The fake swallows `server/discover` (burning the whole probe phase), then rejects the first
/// `initialize` just SHORT of the startup window — a `HandshakeFailed`, which fires the
/// protocol-version fallback — and hangs the second one until its window expires. That is a
/// legitimate 6 + 4 + 6 = 16 s handshake inside a 12 s `handshake_budget_secs()`. A park sized on
/// one budget releases the waiter with the "init still in progress" wedge error at 13 s, while the
/// holder is still working.
#[tokio::test(flavor = "multi_thread")]
async fn parked_waiter_survives_the_protocol_version_fallback_retry() {
    let (url, handles) = spawn_fake_mcp_with(
        CallToolBehavior::HangThenOk { hang_ms: 0 },
        FakeMcpOptions {
            discover: DiscoverBehavior::Swallow,
            init_unauthorized: true,
            init_auth_refusals: 0,
            init_delay_ms: 4_000,
            init_hang_from: Some(1),
            list_hang: false,
            post_only: false,
        },
    )
    .await;
    let client = fake_http_client_with_startup(&url, 6, 5);
    // probe 6 + startup 6. The fake's handshake legitimately runs past this.
    assert_eq!(client.handshake_budget_secs(), 12);

    let holder_client = Arc::clone(&client);
    let holder = tokio::spawn(async move {
        let started = std::time::Instant::now();
        let err = holder_client
            .ensure_initialized()
            .await
            .expect_err("the fake never completes a handshake");
        (err, started.elapsed())
    });
    // The holder is 6 s into the swallowed probe by now, so it owns the slot.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let waiter_client = Arc::clone(&client);
    let waiter = tokio::spawn(async move { waiter_client.ensure_initialized().await });

    let (holder_err, holder_elapsed) = holder.await.expect("holder task");
    assert!(
        matches!(holder_err, McpError::Timeout { .. }),
        "the fallback phase hangs its whole window: {holder_err}"
    );
    // Premise: the holder legitimately outlasts one `handshake_budget_secs()`.
    assert!(
        holder_elapsed > std::time::Duration::from_secs(client.handshake_budget_secs()),
        "holder finished in {holder_elapsed:?}, inside one handshake budget - the fake did not \
         exercise the fallback retry"
    );
    // Both `initialize` attempts reached the wire: the rejection and the fallback.
    assert_eq!(handles.inits.load(Ordering::Relaxed), 2);
    // The waiter must still be parked. A park of `handshake_budget_secs() + 1` expired ~2.5 s ago.
    assert!(
        !waiter.is_finished(),
        "parked waiter was released before the holder published: its park does not cover the \
         holder's worst case"
    );
    waiter.abort();
    // The park that kept it: probe 6 + startup 6 + the fallback's second startup 6.
    assert_eq!(client.handshake_worst_case_secs(), 18);
    assert!(
        holder_elapsed <= std::time::Duration::from_secs(client.handshake_worst_case_secs()),
        "holder took {holder_elapsed:?}, past handshake_worst_case_secs"
    );
}

/// The bound on "handshake + the first `tools/list`" belongs to the client, not to its callers.
///
/// `ensure_initialized` bounds each handshake phase, but the post-handshake `tools/list` is
/// otherwise unbounded: a server that connects and then stalls on it holds the caller forever.
/// Callers cannot size that window themselves — only the client knows whether a probe phase, a
/// protocol-version fallback or an OAuth refresh retry are in play.
#[tokio::test(flavor = "multi_thread")]
async fn tool_registrations_are_bounded_when_tools_list_stalls() {
    let (url, _handles) = spawn_fake_mcp_with(
        CallToolBehavior::HangThenOk { hang_ms: 0 },
        FakeMcpOptions {
            list_hang: true,
            post_only: false,
            ..Default::default()
        },
    )
    .await;
    let client = fake_http_client_with_startup(&url, 1, 1);
    let mcp_state = Arc::new(Mutex::new(McpState::new(vec![])));

    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        client.get_tool_registrations(mcp_state),
    )
    .await
    .expect("`get_tool_registrations` must bound itself, not hang on a stalled `tools/list`");
    // `McpToolRegistration` is not `Debug`, so unwrap the `Err` by hand.
    let Err(err) = outcome else {
        panic!("the fake never answers `tools/list`; registrations must not succeed");
    };

    assert!(matches!(err, McpError::Timeout { .. }), "{err}");
    // The bound it applied: (probe 1 + startup 1 + the fallback's second startup 1) plus a
    // `max(startup, DISCOVER_PROBE_TIMEOUT_SECS)` list window.
    let expected = client.handshake_worst_case_secs() + McpClient::DISCOVER_PROBE_TIMEOUT_SECS;
    assert_eq!(expected, 13);
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(expected),
        "cut off after {:?}, short of the handshake worst case plus the list window",
        started.elapsed()
    );
}

/// Wire-level counterpart: a 5s-startup client (the desktop bind path's size class) still
/// probes `server/discover`, so a modern server is negotiated without any `initialize`.
#[tokio::test(flavor = "multi_thread")]
async fn short_startup_budget_still_negotiates_modern_servers() {
    let (url, handles) = spawn_fake_mcp_modern(CallToolBehavior::HangThenOk { hang_ms: 0 }).await;
    let client = fake_http_client(&url, 5);

    client.ensure_initialized().await.expect("handshake");

    assert_eq!(handles.discovers.load(Ordering::Relaxed), 1);
    assert_eq!(
        handles.inits.load(Ordering::Relaxed),
        0,
        "a short-budget client must still reach the modern session"
    );
}

/// A short-budget client against a legacy server probes once, then runs the legacy
/// `initialize`. Fuigo's legacy phase names `REQUESTED_PROTOCOL_VERSION` first (with the
/// `FALLBACK_PROTOCOL_VERSION` retry of `ensure_initialized` behind it); the stock fake
/// accepts the requested version, so exactly one `initialize` reaches the wire.
#[tokio::test(flavor = "multi_thread")]
async fn short_startup_budget_probes_then_falls_back_to_initialize() {
    let (url, handles) = spawn_fake_mcp(CallToolBehavior::AlwaysError { code: -32603 }).await;
    let client = fake_http_client(&url, 5);

    client.ensure_initialized().await.expect("handshake");

    assert_eq!(handles.discovers.load(Ordering::Relaxed), 1);
    assert_eq!(handles.inits.load(Ordering::Relaxed), 1);
    assert_eq!(
        handles.init_version.lock().as_deref(),
        Some(REQUESTED_PROTOCOL_VERSION.as_str()),
        "the legacy initialize must name the requested protocolVersion"
    );
}

/// A legacy server whose middleware reacts to the probe with a malformed shape
/// (non-JSON 500) must still handshake: the probe fails on its own transport and
/// the legacy `initialize` runs on a fresh one.
#[tokio::test(flavor = "multi_thread")]
async fn junk_discover_response_still_handshakes_via_initialize() {
    let (url, handles) = spawn_fake_mcp_with(
        CallToolBehavior::AlwaysError { code: -32603 },
        FakeMcpOptions {
            discover: DiscoverBehavior::NonJsonServerError,
            ..Default::default()
        },
    )
    .await;
    let client = fake_http_client_probing(&url, 5);

    client.ensure_initialized().await.expect("handshake");

    assert_eq!(handles.discovers.load(Ordering::Relaxed), 1);
    assert_eq!(
        handles.inits.load(Ordering::Relaxed),
        1,
        "a malformed probe reaction must still reach the initialize fallback"
    );
}

/// When the legacy `initialize` itself fails, its error must surface directly
/// — with its auth classification intact — rather than being hidden behind a
/// generic probe-then-fallback wrapper. Under Fuigo's legacy phase the rejection
/// is seen twice (requested version, then the `FALLBACK_PROTOCOL_VERSION` retry)
/// and the probe is not repeated for the version retry.
#[tokio::test(flavor = "multi_thread")]
async fn legacy_fallback_surfaces_the_initialize_error_for_classification() {
    let (url, handles) = spawn_fake_mcp_with(
        CallToolBehavior::AlwaysError { code: -32603 },
        FakeMcpOptions {
            init_unauthorized: true,
            ..Default::default()
        },
    )
    .await;
    let client = fake_http_client_probing(&url, 5);

    let err = client
        .ensure_initialized()
        .await
        .expect_err("initialize is rejected");

    assert_eq!(handles.discovers.load(Ordering::Relaxed), 1);
    assert_eq!(handles.inits.load(Ordering::Relaxed), 2);
    assert!(
        err.is_auth_rejection(),
        "the initialize rejection must keep its auth classification: {err}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("Unauthorized"),
        "the initialize error text must surface to the user: {msg}"
    );
}

/// A SEP-2575 modern server: `server/discover` negotiates 2026-07-28, no `initialize` is
/// sent, and every request carries the client context in per-request `_meta`.
#[tokio::test(flavor = "multi_thread")]
async fn handshake_negotiates_modern_discover_without_initialize() {
    let (url, handles) = spawn_fake_mcp_modern(CallToolBehavior::HangThenOk { hang_ms: 0 }).await;
    let client = fake_http_client_probing(&url, 5);
    client.set_elicitation_tx(Some(crate::elicitation::ElicitationInbox::new()));

    client.ensure_initialized().await.expect("handshake");

    assert_eq!(
        handles.discovers.load(Ordering::Relaxed),
        1,
        "startup must negotiate via server/discover"
    );
    assert_eq!(
        handles.inits.load(Ordering::Relaxed),
        0,
        "a modern server must never receive initialize"
    );

    let tool = fake_echo_tool(&client);
    let ew = fuigo_session_events::EventWriter::noop();
    let mut reconnect = false;
    let mut is_timeout = false;
    let out = tool
        .try_call_tool(
            &client,
            &serde_json::json!({}),
            &mut reconnect,
            &mut is_timeout,
            &ew,
        )
        .await
        .expect("tools/call succeeds over the modern session");
    assert!(!out.is_error.unwrap_or(false));
    let bodies = handles.call_bodies.lock().clone();
    assert!(!bodies.is_empty(), "tools/call must reach the server");
    assert_eq!(
        bodies
            .first()
            .and_then(|b| b.get("params"))
            .and_then(|p| p.get("_meta"))
            .and_then(|m| m.get("io.modelcontextprotocol/protocolVersion"))
            .and_then(|v| v.as_str()),
        Some("2026-07-28"),
        "modern-era requests must carry the negotiated protocolVersion in _meta: {:?}",
        bodies.first()
    );
    assert!(
        bodies
            .first()
            .and_then(|body| body.pointer(
                "/params/_meta/io.modelcontextprotocol~1clientCapabilities/elicitation/form"
            ))
            .is_some_and(serde_json::Value::is_object),
        "modern-era requests carry the elicitation capability rmcp stamps: {:?}",
        bodies.first()
    );
    assert_eq!(
        handles.call_version_headers.lock().first(),
        Some(&vec!["2026-07-28".to_owned()]),
        "the header must name the negotiated modern version"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn http_transport_sends_default_user_agent_on_initialize() {
    let (url, handles) = spawn_fake_mcp(CallToolBehavior::HangThenOk { hang_ms: 0 }).await;
    let client = fake_http_client(&url, 5);
    client.ensure_initialized().await.expect("handshake");
    assert_eq!(
        *handles.init_user_agents.lock(),
        vec![format!("fuigo-cli/{}", fuigo_version::VERSION)]
    );
}

/// A not-yet-Ready client that is no longer the published one (its server was removed between `run`'s
/// lookup and the call) fails after the park and sends no `tools/call`.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_to_a_client_removed_before_the_park_sends_nothing() {
    let (url, handles) = spawn_fake_mcp(CallToolBehavior::HangThenOk { hang_ms: 0 }).await;
    let client = fake_http_client(&url, 5);
    let tool = fake_echo_tool(&client);
    tool.tool.mcp_state.lock().await.owned_clients.clear();
    let tmp = tempfile::tempdir().unwrap();
    let ew = fuigo_session_events::EventWriter::open_at(tmp.path());
    let (mut reconnect, mut is_timeout) = (false, false);
    let out = tool
        .try_call_tool(
            &client,
            &serde_json::json!({}),
            &mut reconnect,
            &mut is_timeout,
            &ew,
        )
        .await;
    assert!(out.is_err(), "(4) the call to a removed server succeeded");
    assert_eq!(
        handles.calls.load(Ordering::SeqCst),
        0,
        "(4) the call was sent to a removed server"
    );
}

/// An HTTP 401 challenge means the server refused the call unrun, so recovery may send it again.
#[tokio::test(flavor = "multi_thread")]
async fn try_call_tool_http_auth_challenge_recovers_then_retry_succeeds() {
    let (url, handles) = spawn_fake_mcp(CallToolBehavior::ChallengeThenOk).await;
    let client = fake_http_client(&url, 5);
    let tool = fake_echo_tool(&client);
    let tmp = tempfile::tempdir().unwrap();
    let ew = fuigo_session_events::EventWriter::open_at(tmp.path());

    let mut reconnect = false;
    let mut is_timeout = false;
    let raw = serde_json::json!({});
    let out = tool
        .try_call_tool(&client, &raw, &mut reconnect, &mut is_timeout, &ew)
        .await
        .expect("recovered call should succeed");

    assert!(
        !out.is_error.unwrap_or(false),
        "retry should return a success result"
    );
    assert!(reconnect, "reconnect_attempted must be set");
    assert!(!is_timeout);
    assert_eq!(
        handles.calls.load(Ordering::Relaxed),
        2,
        "one failed + one retried tools/call"
    );
    assert_eq!(
        handles.inits.load(Ordering::Relaxed),
        2,
        "initial handshake + one recovery re-init"
    );
    assert_eq!(
        handles.init_version.lock().as_deref(),
        Some("2026-07-28"),
        "initialize must offer protocolVersion 2026-07-28"
    );

    let jsonl = std::fs::read_to_string(tmp.path().join("events.jsonl")).unwrap();
    let events = event_types(&jsonl);
    assert!(
        events.iter().any(|e| e["type"] == "mcp_transport_error"),
        "expected mcp_transport_error in {jsonl}"
    );
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "mcp_transport_reconnect" && e["success"] == true),
        "expected a successful mcp_transport_reconnect in {jsonl}"
    );
}

/// A JSON-RPC error may come after the tool ran, so the call is not sent again: the session is rebuilt for the next
/// call and this one returns its own error.
#[tokio::test(flavor = "multi_thread")]
async fn try_call_tool_http_mcperror_reconnects_without_resending() {
    let (url, handles) = spawn_fake_mcp(CallToolBehavior::ErrorThenOk { code: -32603 }).await;
    let client = fake_http_client(&url, 5);
    let tool = fake_echo_tool(&client);
    let ew = fuigo_session_events::EventWriter::noop();

    let mut reconnect = false;
    let mut is_timeout = false;
    let raw = serde_json::json!({});
    let err = tool
        .try_call_tool(&client, &raw, &mut reconnect, &mut is_timeout, &ew)
        .await
        .expect_err("the failed call is returned, not replayed");

    assert!(err.to_string().contains("session expired"), "got: {err}");
    assert!(reconnect, "the session is rebuilt for the next call");
    assert!(!is_timeout);
    assert_eq!(handles.calls.load(Ordering::Relaxed), 1, "no replay");

    let out = tool
        .try_call_tool(&client, &raw, &mut false, &mut false, &ew)
        .await
        .expect("the next call uses the rebuilt session");
    assert!(!out.is_error.unwrap_or(false));
    assert_eq!(handles.calls.load(Ordering::Relaxed), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn try_call_tool_http_mcperror_after_reconnect_surfaces_the_original_error() {
    let (url, handles) = spawn_fake_mcp(CallToolBehavior::AlwaysError { code: -32603 }).await;
    let client = fake_http_client(&url, 5);
    let tool = fake_echo_tool(&client);
    let ew = fuigo_session_events::EventWriter::noop();

    let mut reconnect = false;
    let mut is_timeout = false;
    let raw = serde_json::json!({});
    let err = tool
        .try_call_tool(&client, &raw, &mut reconnect, &mut is_timeout, &ew)
        .await
        .expect_err("the call fails");

    let msg = err.to_string();
    assert!(
        msg.contains("attempt 1"),
        "want the original error, got: {msg}"
    );
    assert!(reconnect);
    assert!(!is_timeout);
    assert_eq!(handles.calls.load(Ordering::Relaxed), 1, "no replay");
}

#[tokio::test(flavor = "multi_thread")]
async fn try_call_tool_http_invalid_params_not_recovered() {
    let (url, handles) = spawn_fake_mcp(CallToolBehavior::AlwaysError { code: -32602 }).await;
    let client = fake_http_client(&url, 5);
    let tool = fake_echo_tool(&client);
    let ew = fuigo_session_events::EventWriter::noop();

    let mut reconnect = false;
    let mut is_timeout = false;
    let raw = serde_json::json!({});
    let err = tool
        .try_call_tool(&client, &raw, &mut reconnect, &mut is_timeout, &ew)
        .await
        .expect_err("invalid params surfaced as-is");

    assert!(err.to_string().contains("attempt 1"), "got: {err}");
    assert!(!reconnect, "invalid-params must not trigger recovery");
    assert!(!is_timeout);
    assert_eq!(handles.calls.load(Ordering::Relaxed), 1, "no retry POST");
    assert_eq!(
        handles.inits.load(Ordering::Relaxed),
        1,
        "no recovery re-init"
    );
}

/// The refusal note leads the result even though the fake server's retry reports success.
#[tokio::test(flavor = "multi_thread")]
async fn mrtr_declined_elicitation_is_noted_ahead_of_the_call_result() {
    use crate::elicitation::{ElicitationRefusal, decline_result, refusal_note};
    use rmcp::model::ContentBlock;
    let (url, _handles) = spawn_fake_mcp(CallToolBehavior::FormElicitThenOk).await;
    let client = fake_http_client(&url, 5);
    let inbox = crate::elicitation::ElicitationInbox::new();
    client.set_elicitation_tx(Some(inbox.clone()));

    let decline = tokio::spawn(async move {
        let job = inbox
            .recv()
            .await
            .expect("elicitation job reaches the inbox");
        let _ = job.response_tx.send(decline_result());
    });
    let ew = fuigo_session_events::EventWriter::noop();
    let mut reconnect = false;
    let mut is_timeout = false;
    let out = fake_echo_tool(&client)
        .try_call_tool(
            &client,
            &serde_json::json!({"q": 1}),
            &mut reconnect,
            &mut is_timeout,
            &ew,
        )
        .await
        .expect("tool call completes after the MRTR round");
    decline.await.unwrap();

    assert_eq!(
        vec![
            ContentBlock::text(refusal_note("fake", ElicitationRefusal::Declined)),
            ContentBlock::text("ok"),
        ],
        out.content
    );
}

/// End-to-end SEP-2322 form flow against the wire-level fake server:
/// `tools/call` → `input_required` (form elicitation + `requestState`) → HITL accept via the
/// elicitation inbox → retried `tools/call` echoing `requestState` and carrying
/// `inputResponses` → final result.
#[tokio::test(flavor = "multi_thread")]
async fn try_call_tool_mrtr_form_elicitation_round_trip() {
    let (url, handles) = spawn_fake_mcp(CallToolBehavior::FormElicitThenOk).await;
    let client = fake_http_client(&url, 5);
    let inbox = crate::elicitation::ElicitationInbox::new();
    client.set_elicitation_tx(Some(inbox.clone()));

    let answer = tokio::spawn(async move {
        let job = inbox
            .recv()
            .await
            .expect("elicitation job reaches the inbox");
        assert_eq!(job.server_name, "fake");
        assert_eq!(job.fields.message, "Please provide your email");
        assert!(
            matches!(
                job.fields.mode,
                fuigo_tools::mcp_elicitation::McpElicitModeFields::Form {
                    requested_schema: Some(_)
                }
            ),
            "form schema must survive the bridge"
        );
        let _ = job.response_tx.send(crate::elicitation::accept_result(Some(
            serde_json::json!({"email": "user@example.com"}),
        )));
    });

    let tool = fake_echo_tool(&client);
    let ew = fuigo_session_events::EventWriter::noop();
    let mut reconnect = false;
    let mut is_timeout = false;
    let out = tool
        .try_call_tool(
            &client,
            &serde_json::json!({"q": 1}),
            &mut reconnect,
            &mut is_timeout,
            &ew,
        )
        .await
        .expect("tool call completes after the MRTR round");
    answer.await.unwrap();

    assert!(!out.is_error.unwrap_or(false));
    assert!(!reconnect, "MRTR rounds are not transport recovery");
    assert!(!is_timeout);
    assert_eq!(
        handles.calls.load(Ordering::Relaxed),
        2,
        "initial call + one retry"
    );

    let bodies = handles.call_bodies.lock().clone();
    assert_eq!(bodies.len(), 2);
    // On the classic `initialize` handshake the elicitation capability is declared at
    // initialize time (rmcp stamps per-request `_meta` capabilities only on the SEP-2575
    // session-less `discover` handshake).
    assert_eq!(
        handles.init_version.lock().as_deref(),
        Some("2026-07-28"),
        "handshake must offer the MRTR-capable protocol version"
    );
    let init_caps = handles
        .init_capabilities
        .lock()
        .clone()
        .expect("initialize captured");
    assert!(
        init_caps["elicitation"]["form"].is_object() && init_caps["elicitation"]["url"].is_object(),
        "initialize must declare form+url elicitation: {init_caps}"
    );
    assert!(
        bodies[0]["params"].get("requestState").is_none(),
        "fresh call must not carry requestState"
    );
    let retry = &bodies[1]["params"];
    assert_eq!(
        retry["requestState"], "sealed-round-1",
        "requestState must be echoed verbatim"
    );
    assert_eq!(retry["inputResponses"]["user_email"]["action"], "accept");
    assert_eq!(
        retry["inputResponses"]["user_email"]["content"]["email"],
        "user@example.com"
    );
    assert_eq!(
        retry["arguments"]["q"], 1,
        "retry must re-send the original arguments"
    );
}

/// The recovered re-send still carries the declined answer.
#[tokio::test(flavor = "multi_thread")]
async fn mrtr_declined_elicitation_is_noted_after_transport_recovery() {
    use crate::elicitation::{ElicitationRefusal, decline_result, refusal_note};
    use rmcp::model::ContentBlock;
    let (url, _handles) = spawn_fake_mcp(CallToolBehavior::FormElicitThenErrorThenOk).await;
    let client = fake_http_client(&url, 5);
    let inbox = crate::elicitation::ElicitationInbox::new();
    client.set_elicitation_tx(Some(inbox.clone()));

    let decline = tokio::spawn(async move {
        let job = inbox
            .recv()
            .await
            .expect("elicitation job reaches the inbox");
        let _ = job.response_tx.send(decline_result());
    });
    let ew = fuigo_session_events::EventWriter::noop();
    let mut reconnect = false;
    let mut is_timeout = false;
    let out = fake_echo_tool(&client)
        .try_call_tool(
            &client,
            &serde_json::json!({}),
            &mut reconnect,
            &mut is_timeout,
            &ew,
        )
        .await
        .expect("tool call completes after recovery");
    decline.await.unwrap();

    assert!(reconnect, "the failed retry must trigger recovery");
    assert_eq!(
        vec![
            ContentBlock::text(refusal_note("fake", ElicitationRefusal::Declined)),
            ContentBlock::text("ok"),
        ],
        out.content
    );
}

/// Transport recovery mid-MRTR: the retry after the elicitation round is refused unrun (HTTP 401),
/// recovery re-initializes the session, and the post-recovery retry (on the
/// fresh `RunningService`) still carries the `inputResponses` and echoed `requestState`.
#[tokio::test(flavor = "multi_thread")]
async fn try_call_tool_mrtr_round_survives_transport_recovery() {
    let (url, handles) = spawn_fake_mcp(CallToolBehavior::FormElicitThenErrorThenOk).await;
    let client = fake_http_client(&url, 5);
    let inbox = crate::elicitation::ElicitationInbox::new();
    client.set_elicitation_tx(Some(inbox.clone()));

    let answer = tokio::spawn(async move {
        let job = inbox
            .recv()
            .await
            .expect("elicitation job reaches the inbox");
        let _ = job.response_tx.send(crate::elicitation::accept_result(Some(
            serde_json::json!({"email": "user@example.com"}),
        )));
    });

    let tool = fake_echo_tool(&client);
    let ew = fuigo_session_events::EventWriter::noop();
    let mut reconnect = false;
    let mut is_timeout = false;
    let out = tool
        .try_call_tool(
            &client,
            &serde_json::json!({}),
            &mut reconnect,
            &mut is_timeout,
            &ew,
        )
        .await
        .expect("tool call completes after recovery");
    answer.await.unwrap();

    assert!(!out.is_error.unwrap_or(false));
    assert!(reconnect, "the failed retry must trigger recovery");
    assert!(!is_timeout);
    assert_eq!(
        handles.calls.load(Ordering::Relaxed),
        3,
        "initial call + failed retry + recovered retry"
    );
    assert_eq!(
        handles.inits.load(Ordering::Relaxed),
        2,
        "initial handshake + one recovery re-init"
    );
    let bodies = handles.call_bodies.lock().clone();
    let recovered_retry = &bodies[2]["params"];
    assert_eq!(
        recovered_retry["requestState"], "sealed-round-1",
        "the recovered retry must still echo requestState"
    );
    assert_eq!(
        recovered_retry["inputResponses"]["user_email"]["action"],
        "accept"
    );
}

/// SEP-2322 URL mode: consent accept → retry (echoing state) → `requestState`-only
/// `input_required` while the out-of-band interaction is pending → retry → final result.
#[tokio::test(flavor = "multi_thread")]
async fn try_call_tool_mrtr_url_elicitation_with_state_only_round() {
    let (url, handles) = spawn_fake_mcp(CallToolBehavior::UrlElicitThenStateOnlyThenOk).await;
    let client = fake_http_client(&url, 5);
    let inbox = crate::elicitation::ElicitationInbox::new();
    client.set_elicitation_tx(Some(inbox.clone()));

    let answer = tokio::spawn(async move {
        let job = inbox
            .recv()
            .await
            .expect("elicitation job reaches the inbox");
        let fuigo_tools::mcp_elicitation::McpElicitModeFields::Url {
            url,
            elicitation_id,
        } = &job.fields.mode
        else {
            panic!("expected url mode, got {:?}", job.fields.mode);
        };
        assert_eq!(url, "https://example.com/connect");
        assert_eq!(elicitation_id, "e-42");
        // URL-mode accept means "user consented to open the URL"; no content.
        let _ = job
            .response_tx
            .send(crate::elicitation::accept_result(None));
    });

    let tool = fake_echo_tool(&client);
    let ew = fuigo_session_events::EventWriter::noop();
    let mut reconnect = false;
    let mut is_timeout = false;
    let out = tool
        .try_call_tool(
            &client,
            &serde_json::json!({}),
            &mut reconnect,
            &mut is_timeout,
            &ew,
        )
        .await
        .expect("tool call completes after the pending round resolves");
    answer.await.unwrap();

    assert!(!out.is_error.unwrap_or(false));
    assert_eq!(
        handles.calls.load(Ordering::Relaxed),
        3,
        "initial call + consent retry + state-only retry"
    );

    let bodies = handles.call_bodies.lock().clone();
    let consent_retry = &bodies[1]["params"];
    assert_eq!(consent_retry["requestState"], "sealed-url-1");
    assert_eq!(
        consent_retry["inputResponses"]["user_auth"]["action"],
        "accept"
    );
    assert!(
        consent_retry["inputResponses"]["user_auth"]
            .get("content")
            .is_none_or(|c| c.is_null()),
        "url-mode accept carries no content"
    );
    let state_only_retry = &bodies[2]["params"];
    assert_eq!(state_only_retry["requestState"], "sealed-url-2");
    assert!(
        state_only_retry.get("inputResponses").is_none(),
        "state-only rounds retry without inputResponses"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn try_call_tool_http_outer_timeout_resets_transport_no_retry() {
    let (url, handles) = spawn_fake_mcp(CallToolBehavior::HangThenOk { hang_ms: 3000 }).await;
    let client = fake_http_client(&url, 1);
    let tool = fake_echo_tool(&client);
    let ew = fuigo_session_events::EventWriter::noop();

    let mut reconnect = false;
    let mut is_timeout = false;
    let raw = serde_json::json!({});
    let err = tool
        .try_call_tool(&client, &raw, &mut reconnect, &mut is_timeout, &ew)
        .await
        .expect_err("call must time out");

    assert!(err.to_string().contains("timed out"), "got: {err}");
    assert!(is_timeout, "is_timeout must be set");
    assert!(reconnect, "timeout arm flags the reconnect after resetting");
    assert_eq!(
        handles.calls.load(Ordering::Relaxed),
        1,
        "timed-out call is NOT retried"
    );
    assert!(matches!(
        client.state_kind().await,
        ClientStateKind::Pending
    ));
    assert_eq!(
        handles.inits.load(Ordering::Relaxed),
        1,
        "no re-init during the timed-out dispatch"
    );

    let mut reconnect2 = false;
    let mut is_timeout2 = false;
    let out = tool
        .try_call_tool(&client, &raw, &mut reconnect2, &mut is_timeout2, &ew)
        .await
        .expect("second dispatch should re-init and succeed");
    assert!(!out.is_error.unwrap_or(false));
    assert!(!is_timeout2);
    assert_eq!(
        handles.inits.load(Ordering::Relaxed),
        2,
        "second dispatch re-initialized the session"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn try_call_tool_http_retry_timeout_surfaces_timeout() {
    let (url, handles) =
        spawn_fake_mcp(CallToolBehavior::ChallengeThenHang { hang_ms: 3000 }).await;
    let client = fake_http_client(&url, 1);
    let tool = fake_echo_tool(&client);
    let ew = fuigo_session_events::EventWriter::noop();

    let mut reconnect = false;
    let mut is_timeout = false;
    let raw = serde_json::json!({});
    let err = tool
        .try_call_tool(&client, &raw, &mut reconnect, &mut is_timeout, &ew)
        .await
        .expect_err("the retried call must time out");

    assert!(err.to_string().contains("timed out"), "got: {err}");
    assert!(is_timeout, "retry-timeout must set is_timeout");
    assert!(reconnect, "recovery was attempted");
    assert_eq!(
        handles.calls.load(Ordering::Relaxed),
        2,
        "the retry tools/call was attempted"
    );
    assert_eq!(
        handles.inits.load(Ordering::Relaxed),
        2,
        "recovery re-initialized before the retry"
    );
}

#[test]
fn test_new_stdio_has_no_http_config() {
    let client = McpClient::stub("stdio-srv");
    assert!(client.http_config.is_none());
}

#[tokio::test]
async fn test_reset_transport_succeeds_for_http_client() {
    let config = HttpConfig {
        url: "http://127.0.0.1:9/api/mcp".to_string(),
        headers: vec![],
        local_agent_endpoint: false,
        bearer_token_file: None,
        headers_helper: None,
    };
    let client = McpClient::new_http("example-mcp".to_string(), config, None, None);
    assert!(client.reset_transport(None).await);
}

#[tokio::test]
async fn test_reset_transport_fails_for_stub() {
    let client = McpClient::stub("stdio-srv");
    assert!(!client.reset_transport(None).await);
}

#[tokio::test]
async fn test_reset_transport_is_idempotent() {
    let config = HttpConfig {
        url: "http://127.0.0.1:9/api/mcp".to_string(),
        headers: vec![],
        local_agent_endpoint: false,
        bearer_token_file: None,
        headers_helper: None,
    };
    let client = McpClient::new_http("example-mcp".to_string(), config, None, None);

    assert!(client.reset_transport(None).await);
    assert!(client.reset_transport(None).await);
    assert!(client.reset_transport(None).await);
}

#[tokio::test]
async fn test_reset_transport_makes_ensure_initialized_retry_handshake() {
    let config = HttpConfig {
        url: "http://127.0.0.1:1/unreachable".to_string(),
        headers: vec![],
        local_agent_endpoint: false,
        bearer_token_file: None,
        headers_helper: None,
    };
    let client = McpClient::new_http("test".to_string(), config, None, None);

    let err1 = client.ensure_initialized().await.unwrap_err();
    assert!(
        matches!(
            err1,
            McpError::Timeout { .. } | McpError::HandshakeFailed { .. }
        ),
        "first init should fail: {err1}"
    );

    assert!(client.reset_transport(None).await);

    let err2 = client.ensure_initialized().await.unwrap_err();
    assert!(
        matches!(
            err2,
            McpError::Timeout { .. } | McpError::HandshakeFailed { .. }
        ),
        "second init after reset should also attempt handshake: {err2}"
    );
}

#[tokio::test]
async fn recover_errors_for_client_with_no_restorable_transport() {
    let err = Arc::new(McpClient::stub("stdio"))
        .recover()
        .await
        .unwrap_err();
    assert!(matches!(err, McpError::ClientError(_)), "got {err}");
}

#[tokio::test]
async fn reset_transport_rebuilds_acp_client() {
    use crate::acp_transport::AcpReverseInvoker;
    use std::time::Duration;

    struct NoopInvoker;
    #[async_trait::async_trait]
    impl AcpReverseInvoker for NoopInvoker {
        async fn invoke(
            &self,
            _server_id: &str,
            _message: serde_json::Value,
            _timeout: Duration,
        ) -> Result<serde_json::Value, String> {
            Ok(serde_json::Value::Null)
        }
    }

    let client = McpClient::new_acp(
        "sdk-tools".to_string(),
        "srv_0".to_string(),
        Arc::new(NoopInvoker),
        None,
        None,
    );

    assert!(client.reset_transport(None).await);
    assert!(
        matches!(
            &*client.state.lock().await,
            ClientState::Pending(PendingTransport::Acp { .. })
        ),
        "reset_transport should restore the ACP transport to Pending"
    );
}

#[tokio::test]
async fn try_call_tool_reconnects_then_succeeds_after_retriable_transport_error() {
    use crate::acp_transport::AcpReverseInvoker;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    struct EchoSdkServer;
    #[async_trait::async_trait]
    impl AcpReverseInvoker for EchoSdkServer {
        async fn invoke(
            &self,
            _server_id: &str,
            message: serde_json::Value,
            _timeout: Duration,
        ) -> Result<serde_json::Value, String> {
            let id = message
                .get("id")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let method = message
                .get("method")
                .and_then(|m| m.as_str())
                .unwrap_or_default();
            let result = match method {
                "initialize" => serde_json::json!({
                    "protocolVersion": message["params"]["protocolVersion"],
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "echo", "version": "0.0.0" },
                }),
                "tools/call" => serde_json::json!({
                    "content": [{
                        "type": "text",
                        "text": message["params"]["arguments"]["text"]
                            .as_str()
                            .unwrap_or_default(),
                    }],
                    "isError": false,
                }),
                other => return Err(format!("unexpected method {other}")),
            };
            Ok(serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        }
    }

    async fn dead_service() -> McpService {
        let (client_read, server_write) = tokio::io::duplex(64 * 1024);
        let (server_read, client_write) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let mut reader = BufReader::new(server_read);
            let mut writer = server_write;
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                    continue;
                };
                if msg.get("method").and_then(|m| m.as_str()) == Some("initialize") {
                    let id = msg.get("id").cloned().unwrap_or(serde_json::Value::Null);
                    let resp = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": {
                        "protocolVersion": msg["params"]["protocolVersion"],
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "dead", "version": "0.0.0" },
                    }});
                    let mut encoded = serde_json::to_string(&resp).unwrap();
                    encoded.push('\n');
                    let _ = writer.write_all(encoded.as_bytes()).await;
                    let _ = writer.flush().await;
                    let _ = reader.read_line(&mut line).await;
                    return;
                }
            }
        });
        let handler = FuigoClientHandler {
            event_source: None,
            info: McpClient::make_client_info(
                "dead",
                /* advertise_elicitation */ true,
                REQUESTED_PROTOCOL_VERSION,
            ),
            server_name: "dead".to_string(),
            notify_tx: Arc::new(parking_lot::Mutex::new(None)),
            elicitation_tx: Arc::new(parking_lot::Mutex::new(None)),
            request_tracker: Default::default(),
            service_id: Default::default(),
            pooled: false,
            pool_runtime: None,
            progress: Default::default(),
            progress_generation: 0,
        };
        let transport = rmcp::transport::async_rw::AsyncRwTransport::<RoleClient, _, _>::new(
            client_read,
            client_write,
        );
        Arc::new(
            handler
                .serve(transport)
                .await
                .expect("dead-service handshake"),
        )
    }

    let client = Arc::new(McpClient::new_acp(
        "sdk".to_string(),
        "srv_0".to_string(),
        Arc::new(EchoSdkServer),
        None,
        None,
    ));
    let dead = dead_service().await;
    // Wait for the dead server's exit to close the session, so the call fails before it is sent.
    for _ in 0..500 {
        if dead.peer().is_transport_closed() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        dead.peer().is_transport_closed(),
        "the dead session never closed"
    );
    *client.state.lock().await = ClientState::Ready {
        service: dead,
        _connected: fuigo_telemetry::activity::MCP_SERVERS_CONNECTED.enter(),
    };

    let erased = McpErasedTool {
        tool: McpTool::new(
            "echo".to_string(),
            "echo".to_string(),
            "sdk".to_string(),
            Arc::new(Mutex::new(McpState::new(vec![]))),
            serde_json::json!({}),
            None,
        ),
    };

    let raw = serde_json::json!({ "text": "after reconnect" });
    let mut reconnect_attempted = false;
    let mut is_timeout = false;
    let ew = fuigo_session_events::EventWriter::noop();
    let result = erased
        .try_call_tool(
            &client,
            &raw,
            &mut reconnect_attempted,
            &mut is_timeout,
            &ew,
        )
        .await
        .expect("retry after reconnect should succeed");

    assert_eq!(
        result.content[0].as_text().expect("text content").text,
        "after reconnect"
    );
    assert!(
        reconnect_attempted,
        "retriable transport error must set reconnect_attempted"
    );
    assert!(
        !is_timeout,
        "successful retry must not be flagged as timeout"
    );
    assert!(matches!(
        &*client.state.lock().await,
        ClientState::Ready { .. }
    ));
    assert!(
        fuigo_telemetry::activity::MCP_SERVERS_CONNECTED.get() >= 1,
        "a Ready client must hold a connected-gauge slot"
    );
}

async fn watched_live_client(name: &str) -> Arc<McpClient> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (client_read, server_write) = tokio::io::duplex(64 * 1024);
    let (server_read, client_write) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let mut reader = BufReader::new(server_read);
        let mut writer = server_write;
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            let Ok(msg) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                continue;
            };
            if msg.get("method").and_then(|m| m.as_str()) == Some("initialize") {
                let id = msg.get("id").cloned().unwrap_or(serde_json::Value::Null);
                let resp = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": {
                    "protocolVersion": msg["params"]["protocolVersion"],
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "live", "version": "0.0.0" },
                }});
                let mut encoded = serde_json::to_string(&resp).unwrap();
                encoded.push('\n');
                let _ = writer.write_all(encoded.as_bytes()).await;
                let _ = writer.flush().await;
            }
        }
    });
    let handler = FuigoClientHandler {
        event_source: None,
        info: McpClient::make_client_info(
            name,
            /* advertise_elicitation */ true,
            REQUESTED_PROTOCOL_VERSION,
        ),
        server_name: name.to_string(),
        notify_tx: Arc::new(parking_lot::Mutex::new(None)),
        elicitation_tx: Arc::new(parking_lot::Mutex::new(None)),
        request_tracker: Default::default(),
        service_id: Default::default(),
        pooled: false,
        pool_runtime: None,
        progress: Default::default(),
        progress_generation: 0,
    };
    let transport = rmcp::transport::async_rw::AsyncRwTransport::<RoleClient, _, _>::new(
        client_read,
        client_write,
    );
    let service: McpService = Arc::new(
        handler
            .serve(transport)
            .await
            .expect("live-service handshake"),
    );

    let client = Arc::new(McpClient::new_http(
        name.to_string(),
        HttpConfig {
            url: "http://127.0.0.1:0/".to_string(),
            headers: Vec::new(),
            local_agent_endpoint: false,
            bearer_token_file: None,
            headers_helper: None,
        },
        None,
        None,
    ));
    *client.state.lock().await = ClientState::Ready {
        service,
        _connected: fuigo_telemetry::activity::MCP_SERVERS_CONNECTED.enter(),
    };
    let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
    client.set_event_tx(Some(event_tx));
    assert!(
        client
            .arm_liveness_watcher(std::time::Duration::from_secs(3600))
            .await,
        "watcher must arm on a healthy Ready client"
    );
    client
}

async fn assert_watcher_releases(weak: std::sync::Weak<McpClient>, what: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while weak.upgrade().is_some() {
        assert!(
            std::time::Instant::now() < deadline,
            "{what} must cancel the watcher and release its client Arc"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn evicting_a_watched_client_releases_the_watcher_arc() {
    let client = watched_live_client("evict").await;
    let weak = Arc::downgrade(&client);
    let mut owned = crate::owned_clients::OwnedClients::new();
    owned.insert("evict".to_string(), client);
    owned.remove("evict");
    assert_watcher_releases(weak, "eviction").await;
}

#[tokio::test]
async fn dropping_the_owned_map_releases_watched_clients() {
    let client = watched_live_client("teardown").await;
    let weak = Arc::downgrade(&client);
    let mut owned = crate::owned_clients::OwnedClients::new();
    owned.insert("teardown".to_string(), client);
    drop(owned);
    assert_watcher_releases(weak, "map teardown").await;
}

#[test]
fn is_auth_rejection_message_matches_auth_signals() {
    assert!(is_auth_rejection_message(
        "MCP server 'fuigo_com_notion' handshake failed: Auth required, when send initialize request"
    ));
    assert!(is_auth_rejection_message("401 Unauthorized"));
    assert!(is_auth_rejection_message("unauthorized"));
    assert!(is_auth_rejection_message("Authentication required"));
    assert!(is_auth_rejection_message("authentication failed"));
    assert!(is_auth_rejection_message("status: 401"));
    assert!(is_auth_rejection_message("HTTP status 401"));
    assert!(is_auth_rejection_message("server returned status code 401"));
    assert!(is_auth_rejection_message("HTTP 401"));
    assert!(is_auth_rejection_message("error 401"));
    assert!(is_auth_rejection_message(
        "worker quit with fatal: Transport channel closed, when Auth(AuthorizationRequired)"
    ));
    let auth_req = McpError::AuthRequired {
        server: "clickhouse".into(),
    };
    assert!(auth_req.is_auth_rejection());
    assert_eq!(auth_req.server_name(), Some("clickhouse"));
}

#[test]
fn auth_required_records_as_auth_not_init_failed_and_maps_category() {
    let mut state = McpState::new(vec![]);
    state.record_init_failure("oauth-srv", true, None);
    assert!(state.auth_required.contains("oauth-srv"));
    assert!(!state.init_failed.contains_key("oauth-srv"));

    let err = McpError::AuthRequired {
        server: "oauth-srv".into(),
    };
    assert!(matches!(
        err.error_category(),
        fuigo_session_events::McpErrorCategory::AuthRequired
    ));
}

#[test]
fn is_auth_rejection_message_rejects_non_auth() {
    assert!(!is_auth_rejection_message("Transport closed"));
    assert!(!is_auth_rejection_message(
        "MCP server 'x' timed out after 30s"
    ));
    assert!(!is_auth_rejection_message(
        "Failed to spawn MCP server 'x': No such file or directory"
    ));
    assert!(!is_auth_rejection_message("403 Forbidden"));
    assert!(!is_auth_rejection_message("forbidden"));
    assert!(!is_auth_rejection_message("request took 401ms"));
    assert!(!is_auth_rejection_message("connect 10.0.4.01:443"));
    assert!(!is_auth_rejection_message("read 401 bytes"));
    assert!(!is_auth_rejection_message("http 4012"));
    assert!(!is_auth_rejection_message("error 4012"));
    assert!(!is_auth_rejection_message("status: 4012"));
    assert!(!is_auth_rejection_message("http 401ms"));
    assert!(!is_auth_rejection_message("error 401ms"));
    assert!(is_auth_rejection_message("http 401."));
    assert!(is_auth_rejection_message("error 401: token expired"));
}

#[test]
fn mcp_error_is_auth_rejection_delegates() {
    assert!(McpError::ClientError("Auth required".to_string()).is_auth_rejection());
    assert!(!McpError::ClientError("Transport closed".to_string()).is_auth_rejection());
    assert!(
        !McpError::Timeout {
            server: "x".to_string(),
            timeout_secs: 30,
        }
        .is_auth_rejection()
    );
    assert!(
        !McpError::SpawnFailed {
            server: "x".to_string(),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "401 Unauthorized"),
        }
        .is_auth_rejection()
    );
    assert!(
        McpError::HandshakeFailed {
            server: "x".to_string(),
            source: Box::new(ClientInitializeError::ConnectionClosed(
                "Auth required, when send initialize request".to_string()
            )),
        }
        .is_auth_rejection()
    );
    assert!(
        !McpError::HandshakeFailed {
            server: "x".to_string(),
            source: Box::new(ClientInitializeError::ConnectionClosed(
                "transport closed".to_string()
            )),
        }
        .is_auth_rejection()
    );
}

#[test]
fn format_mcp_image_default_emits_only_data_uri() {
    let out = format_mcp_image("image/png", "AAAA", false);
    assert_eq!(out, "data:image/png;base64,AAAA");
    assert!(!out.contains("<mcp_image_base64"));
}

#[test]
fn format_mcp_image_expose_emits_data_uri_and_raw_block() {
    let out = format_mcp_image("image/png", "AAAA", true);
    assert!(out.contains("data:image/png;base64,AAAA"));
    assert!(out.contains("<mcp_image_base64 mime=\"image/png\">\nAAAA\n</mcp_image_base64>"));
}

#[test]
fn format_mcp_image_expose_raw_block_has_no_data_prefix() {
    let out = format_mcp_image("image/jpeg", "ZZZZ", true);
    assert_eq!(out.matches("data:image/").count(), 1);
}

#[test]
fn load_expose_image_base64_defaults_to_false() {
    assert!(!McpClient::load_expose_image_base64(None, None));
}

#[test]
fn load_expose_image_base64_uses_overrides_when_meta_unset() {
    let overrides = McpClientTimeoutOverrides {
        expose_image_base64: Some(true),
        ..Default::default()
    };
    assert!(McpClient::load_expose_image_base64(Some(&overrides), None));
}

#[test]
fn load_expose_image_base64_meta_wins_over_overrides() {
    let overrides = McpClientTimeoutOverrides {
        expose_image_base64: Some(true),
        ..Default::default()
    };
    let meta = McpServerMetaConfig {
        expose_image_base64: Some(false),
        ..Default::default()
    };
    assert!(!McpClient::load_expose_image_base64(
        Some(&overrides),
        Some(&meta)
    ));
}

#[test]
fn load_expose_image_base64_meta_falls_through_when_none() {
    let overrides = McpClientTimeoutOverrides {
        expose_image_base64: Some(true),
        ..Default::default()
    };
    let meta = McpServerMetaConfig::default();
    assert!(McpClient::load_expose_image_base64(
        Some(&overrides),
        Some(&meta)
    ));
}

#[test]
fn new_http_propagates_expose_image_base64_override_to_getter() {
    let config = HttpConfig {
        url: "http://localhost/api/mcp".to_string(),
        headers: vec![],
        local_agent_endpoint: false,
        bearer_token_file: None,
        headers_helper: None,
    };
    let overrides = McpClientTimeoutOverrides {
        expose_image_base64: Some(true),
        ..Default::default()
    };
    let client = McpClient::new_http(
        "grafana".to_string(),
        config.clone(),
        Some(&overrides),
        None,
    );
    assert!(client.expose_image_base64());

    let client_default = McpClient::new_http("grafana".to_string(), config, None, None);
    assert!(!client_default.expose_image_base64());
}

#[tokio::test]
async fn ensure_initialized_on_empty_client_returns_no_transport_error() {
    let client = McpClient::stub("test-server");

    let err = client.ensure_initialized().await.unwrap_err();
    let msg = err.to_string();

    assert!(
        msg.contains("no transport configured"),
        "expected clear 'no transport configured' error, got: {msg}"
    );
    assert!(
        !msg.contains("already initializing"),
        "regression: legacy fast-fail sentinel surfaced: {msg}"
    );
}

#[tokio::test]
async fn ensure_initialized_concurrent_callers_never_see_legacy_fast_fail() {
    let config = HttpConfig {
        url: "http://192.0.2.1:1/unreachable".to_string(),
        headers: vec![],
        local_agent_endpoint: false,
        bearer_token_file: None,
        headers_helper: None,
    };
    let overrides = McpClientTimeoutOverrides {
        startup_timeout_sec: Some(1),
        ..Default::default()
    };
    let client = Arc::new(McpClient::new_http(
        "test-server".to_string(),
        config,
        Some(&overrides),
        None,
    ));

    let mut handles = Vec::new();
    for _ in 0..5 {
        let c = Arc::clone(&client);
        handles.push(tokio::spawn(async move { c.ensure_initialized().await }));
    }

    for (idx, handle) in handles.into_iter().enumerate() {
        let result = handle.await.expect("task did not panic");
        let err = result.expect_err("unreachable host must fail");
        let msg = err.to_string();
        assert!(
            !msg.contains("MCP client already initializing"),
            "caller {idx}: legacy fast-fail sentinel surfaced: {msg}"
        );
        assert!(
            matches!(
                err,
                McpError::Timeout { .. } | McpError::HandshakeFailed { .. }
            ),
            "caller {idx}: expected handshake failure, got: {err}"
        );
    }
}

#[tokio::test]
async fn ensure_initialized_parked_caller_retries_after_notify() {
    let config = HttpConfig {
        url: "http://192.0.2.1:1/unreachable".to_string(),
        headers: vec![],
        local_agent_endpoint: false,
        bearer_token_file: None,
        headers_helper: None,
    };
    let overrides = McpClientTimeoutOverrides {
        startup_timeout_sec: Some(1),
        ..Default::default()
    };
    let client = Arc::new(McpClient::new_http(
        "test-server".to_string(),
        config.clone(),
        Some(&overrides),
        None,
    ));

    *client.state.lock().await = ClientState::Initializing;

    let parker_client = Arc::clone(&client);
    let parker = tokio::spawn(async move { parker_client.ensure_initialized().await });

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    *client.state.lock().await = ClientState::Pending(PendingTransport::Http(config.clone()));
    client.init_done.notify_waiters();

    let err = parker
        .await
        .expect("parker did not panic")
        .expect_err("unreachable host must fail");
    let msg = err.to_string();
    assert!(
        !msg.contains("MCP client already initializing"),
        "regression: legacy fast-fail sentinel: {msg}"
    );
    assert!(
        !msg.contains("init still in progress"),
        "parker should not hit wait-timeout when notified: {msg}"
    );
    assert!(
        matches!(
            err,
            McpError::Timeout { .. } | McpError::HandshakeFailed { .. }
        ),
        "expected handshake failure, got: {err}"
    );
}

#[tokio::test]
async fn ensure_initialized_inflight_wait_times_out_when_holder_silent() {
    let config = HttpConfig {
        url: "http://192.0.2.1:1/unreachable".to_string(),
        headers: vec![],
        local_agent_endpoint: false,
        bearer_token_file: None,
        headers_helper: None,
    };
    let overrides = McpClientTimeoutOverrides {
        startup_timeout_sec: Some(0),
        ..Default::default()
    };
    let client = McpClient::new_http("test-server".to_string(), config, Some(&overrides), None);

    *client.state.lock().await = ClientState::Initializing;

    let err = client.ensure_initialized().await.unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("init still in progress"),
        "expected wait-timeout error, got: {msg}"
    );
    assert!(
        !msg.contains("already initializing"),
        "regression: legacy fast-fail sentinel: {msg}"
    );
}

#[tokio::test]
async fn ensure_initialized_drop_guard_restores_state_after_holder_aborted() {
    // A loopback listener that accepts and then says nothing, NOT an
    // unroutable address: the holder has to still be inside `try_handshake`
    // (state `Initializing`) when this test aborts it, and a sandbox with no
    // route -- the suite runs the tests under `--network none` -- fails the
    // connect to an off-host address instantly, so the holder was already
    // finished before the poll below ever saw `Initializing`. Loopback exists
    // in every sandbox, and a silent peer parks the handshake for the whole
    // `startup_timeout_sec` on any host.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _silent_server = tokio::spawn(async move {
        let mut accepted = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            accepted.push(stream);
        }
    });
    let config = HttpConfig {
        url: format!("http://{addr}/mcp"),
        headers: vec![],
        local_agent_endpoint: false,
        bearer_token_file: None,
        headers_helper: None,
    };
    let overrides = McpClientTimeoutOverrides {
        startup_timeout_sec: Some(10),
        ..Default::default()
    };
    let client = Arc::new(McpClient::new_http(
        "test-server".to_string(),
        config,
        Some(&overrides),
        None,
    ));

    let holder_client = Arc::clone(&client);
    let holder = tokio::spawn(async move { holder_client.ensure_initialized().await });

    let started = std::time::Instant::now();
    loop {
        if matches!(&*client.state.lock().await, ClientState::Initializing) {
            break;
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "holder never reached Initializing"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    holder.abort();
    let _ = holder.await;

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    match &*client.state.lock().await {
        ClientState::Pending(_) => {}
        other => panic!(
            "expected Pending after holder abort + drop guard, found {}",
            state_label(other)
        ),
    }
}

#[test]
fn test_mcp_state_is_initialized_requires_empty_initializing_servers() {
    let mut state = McpState::new(vec![make_stdio_server("a", "/bin/a")]);

    assert!(!state.is_initialized());
    assert!(!state.is_initializing());
    assert!(!state.has_finished_init());
    assert!(matches!(state.init_progress(), InitProgress::NotStarted));

    assert!(state.try_start_init());
    state.mark_servers_initializing(["a".to_string()]);
    assert!(!state.is_initialized());
    assert!(state.is_initializing());
    assert!(!state.has_finished_init());
    assert!(matches!(
        state.init_progress(),
        InitProgress::Starting { .. }
    ));

    state.finish_init();
    assert!(
        !state.is_initialized(),
        "is_initialized() must wait for per-server handshakes"
    );
    assert!(
        state.is_initializing(),
        "is_initializing() must report in-flight per-server work"
    );
    assert!(state.has_finished_init());
    assert!(state.is_server_handshaking("a"));
    assert_eq!(state.handshaking_servers_count(), 1);

    state.mark_server_ready("a");
    assert!(state.is_initialized());
    assert!(!state.is_initializing());
    assert!(state.has_finished_init());
    assert!(!state.is_server_handshaking("a"));
    assert_eq!(state.handshaking_servers_count(), 0);
}

#[test]
fn test_init_progress_state_machine_invariants() {
    let mut state = McpState::new(vec![make_stdio_server("a", "/bin/a")]);

    assert!(state.try_start_init());
    assert!(!state.try_start_init(), "double try_start_init is rejected");

    state.mark_servers_initializing(["a".to_string(), "b".to_string()]);
    assert_eq!(state.handshaking_servers_count(), 2);
    state.mark_all_servers_ready();
    assert_eq!(state.handshaking_servers_count(), 0);
    assert!(
        matches!(state.init_progress(), InitProgress::Starting { .. }),
        "mark_all_servers_ready preserves the lifecycle variant"
    );

    state.finish_init();
    assert!(state.is_initialized());
    assert!(matches!(
        state.init_progress(),
        InitProgress::Finished { .. }
    ));

    state.cancel_init();
    assert!(matches!(state.init_progress(), InitProgress::NotStarted));
    assert!(state.try_start_init(), "cancel_init re-enables init");
}

fn state_label(s: &ClientState) -> &'static str {
    match s {
        ClientState::Empty => "Empty",
        ClientState::Pending(_) => "Pending",
        ClientState::Initializing => "Initializing",
        ClientState::Ready { .. } => "Ready",
    }
}

#[tokio::test]
async fn is_healthy_empty_returns_false() {
    let client = McpClient::stub("empty");
    assert!(matches!(*client.state.lock().await, ClientState::Empty));
    assert!(!client.is_healthy().await);
    assert_eq!(client.state_kind().await, ClientStateKind::Empty);
}

#[tokio::test]
async fn is_healthy_pending_returns_false() {
    let config = HttpConfig {
        url: "http://192.0.2.1:1/unreachable".to_string(),
        headers: vec![],
        local_agent_endpoint: false,
        bearer_token_file: None,
        headers_helper: None,
    };
    let client = McpClient::new_http("pending".to_string(), config, None, None);
    assert!(matches!(
        *client.state.lock().await,
        ClientState::Pending(_)
    ));
    assert!(!client.is_healthy().await);
    assert_eq!(client.state_kind().await, ClientStateKind::Pending);
}

#[tokio::test]
async fn is_healthy_initializing_returns_false() {
    let client = McpClient::stub("initializing");
    *client.state.lock().await = ClientState::Initializing;
    assert!(!client.is_healthy().await);
    assert_eq!(client.state_kind().await, ClientStateKind::Initializing);
}

#[tokio::test]
async fn is_healthy_pending_does_not_block_on_handshake() {
    let config = HttpConfig {
        url: "http://192.0.2.1:1/unreachable".to_string(),
        headers: vec![],
        local_agent_endpoint: false,
        bearer_token_file: None,
        headers_helper: None,
    };
    let overrides = McpClientTimeoutOverrides {
        startup_timeout_sec: Some(10),
        ..Default::default()
    };
    let client = McpClient::new_http(
        "pending-unreachable".to_string(),
        config,
        Some(&overrides),
        None,
    );
    let start = std::time::Instant::now();
    let healthy = client.is_healthy().await;
    let elapsed = start.elapsed();
    assert!(!healthy);
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "is_healthy must be a cheap state inspection, took {elapsed:?}"
    );
}

#[test]
fn make_client_info_pins_protocol_version() {
    assert_eq!(
        McpClient::make_client_info(
            "test-srv",
            /* advertise_elicitation */ true,
            REQUESTED_PROTOCOL_VERSION
        )
        .protocol_version,
        rmcp::model::ProtocolVersion::V_2026_07_28
    );
}

#[test]
fn make_client_info_advertises_form_and_url_elicitation() {
    let info = McpClient::make_client_info(
        "test-srv",
        /* advertise_elicitation */ true,
        REQUESTED_PROTOCOL_VERSION,
    );
    let elicitation = info
        .capabilities
        .elicitation
        .as_ref()
        .expect("elicitation capability advertised");
    assert!(
        elicitation.form.is_some(),
        "form elicitation must be advertised"
    );
    assert!(
        elicitation.url.is_some(),
        "url elicitation must be advertised"
    );
    assert_eq!(
        elicitation.form.as_ref().and_then(|f| f.schema_validation),
        Some(true),
        "client validates form content before Accept"
    );
}

#[test]
fn acp_zero_ipc_client_info_does_not_advertise_elicitation() {
    use crate::acp_transport::AcpReverseInvoker;
    use std::time::Duration;

    struct NoopInvoker;
    #[async_trait::async_trait]
    impl AcpReverseInvoker for NoopInvoker {
        async fn invoke(
            &self,
            _server_id: &str,
            _message: serde_json::Value,
            _timeout: Duration,
        ) -> Result<serde_json::Value, String> {
            Ok(serde_json::Value::Null)
        }
    }

    let acp = McpClient::new_acp(
        "sdk".to_string(),
        "srv_0".to_string(),
        Arc::new(NoopInvoker),
        None,
        None,
    );
    let acp_info = acp
        .make_client_handler(REQUESTED_PROTOCOL_VERSION)
        .get_info();
    assert!(
        acp_info.capabilities.elicitation.is_none(),
        "ACP zero-IPC cannot deliver elicitation/create"
    );

    let no_bridge = McpClient::stub("stdio");
    assert!(
        no_bridge
            .make_client_handler(REQUESTED_PROTOCOL_VERSION)
            .get_info()
            .capabilities
            .elicitation
            .is_none(),
        "stdio without an elicitation inbox must not advertise"
    );

    let hitl = McpClient::stub("stdio");
    hitl.set_elicitation_tx(Some(crate::elicitation::ElicitationInbox::new()));
    assert!(
        hitl.make_client_handler(REQUESTED_PROTOCOL_VERSION)
            .get_info()
            .capabilities
            .elicitation
            .is_some(),
        "stdio/HITL path with an inbox must still advertise elicitation"
    );
}

#[tokio::test]
async fn client_handler_routes_tools_changed() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<McpClientEvent>();
    let handler = FuigoClientHandler {
        event_source: None,
        info: McpClient::make_client_info(
            "test",
            /* advertise_elicitation */ true,
            REQUESTED_PROTOCOL_VERSION,
        ),
        server_name: "test".to_string(),
        notify_tx: Arc::new(parking_lot::Mutex::new(Some(tx))),
        elicitation_tx: Arc::new(parking_lot::Mutex::new(None)),
        request_tracker: Default::default(),
        service_id: Default::default(),
        pooled: false,
        pool_runtime: None,
        progress: Default::default(),
        progress_generation: 0,
    };
    handler.emit(McpClientEvent::ToolsChanged {
        server: handler.server_name.clone(),
    });
    let ev = rx.recv().await.expect("event arrived");
    match ev {
        McpClientEvent::ToolsChanged { server } => assert_eq!(server, "test"),
        other => panic!("expected ToolsChanged, got {other:?}"),
    }
}

#[tokio::test]
async fn client_handler_observes_post_handshake_set_event_tx() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<McpClientEvent>();
    let client = Arc::new(McpClient::stub("test"));

    let handler = client.make_client_handler(REQUESTED_PROTOCOL_VERSION);

    assert!(handler.notify_tx.lock().is_none());

    client.set_event_tx(Some(tx));

    handler.emit(McpClientEvent::ToolsChanged {
        server: "test".to_string(),
    });
    let ev = rx.recv().await.expect("event arrived");
    match ev {
        McpClientEvent::ToolsChanged { server } => assert_eq!(server, "test"),
        other => panic!("expected ToolsChanged, got {other:?}"),
    }
}

#[derive(Clone)]
struct FakeStreamableHttpHandles {
    post_headers: Arc<parking_lot::Mutex<Option<axum::http::HeaderMap>>>,
}

async fn spawn_fake_streamable_http(
    post_status: axum::http::StatusCode,
) -> (String, FakeStreamableHttpHandles) {
    use axum::response::IntoResponse;
    let handles = FakeStreamableHttpHandles {
        post_headers: Arc::new(parking_lot::Mutex::new(None)),
    };
    let post_handles = handles.clone();
    let app = axum::Router::new().route(
        "/mcp",
        axum::routing::get(fake_handle_get).post(
            move |headers: axum::http::HeaderMap| async move {
                *post_handles.post_headers.lock() = Some(headers);
                post_status.into_response()
            },
        ),
    );
    (spawn_test_http_server(app).await, handles)
}

fn probe_ctx<'a>(
    event_writer: &'a fuigo_session_events::EventWriter,
    mode: OauthInteractivity,
) -> McpSpawnCtx<'a> {
    crate::isolate_fuigo_home_for_tests();
    McpSpawnCtx {
        session_id: None,
        event_writer,
        mode,
        scope: None,
        discovery: McpOauthDiscovery::Network,
        send_grok_agent_id_header: false,
        deferred: HashMap::new(),
        deferred_check: None,
        server_scopes: HashMap::new(),
    }
}

fn session_test_ctx(event_writer: &fuigo_session_events::EventWriter) -> McpSpawnCtx<'_> {
    crate::isolate_fuigo_home_for_tests();
    McpSpawnCtx::for_session(
        "sess",
        event_writer,
        OauthInteractivity::NonInteractive,
        None,
    )
}

const TEST_DISCOVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(300);

async fn resolve_tokenless_with_headers(
    url: &str,
    headers: &[(String, String)],
    mode: OauthInteractivity,
) -> HttpAuthDecision {
    let event_writer = fuigo_session_events::EventWriter::noop();
    let ctx = probe_ctx(&event_writer, mode);
    decide_http_auth_over_network("fake", url, headers, &ctx, TEST_DISCOVERY_TIMEOUT).await
}

async fn resolve_tokenless(url: &str, mode: OauthInteractivity) -> HttpAuthDecision {
    resolve_tokenless_with_headers(url, &[], mode).await
}

#[tokio::test(flavor = "multi_thread")]
async fn inconclusive_oauth_probe_connects_tokenless_streamable_http_headless() {
    let (url, _handles) = spawn_fake_streamable_http(axum::http::StatusCode::OK).await;
    let decision = resolve_tokenless(&url, OauthInteractivity::NonInteractive).await;
    assert!(
        matches!(decision, HttpAuthDecision::NoOauthSupport),
        "tokenless streamable-http server must connect plain in non-interactive mode"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn anonymous_access_probe_sends_default_user_agent() {
    let (url, handles) = spawn_fake_streamable_http(axum::http::StatusCode::OK).await;
    let decision = resolve_tokenless(&url, OauthInteractivity::NonInteractive).await;
    assert!(matches!(decision, HttpAuthDecision::NoOauthSupport));

    let captured = handles
        .post_headers
        .lock()
        .take()
        .expect("probe POST must reach the fake server");
    assert_eq!(
        header_values(&captured, axum::http::header::USER_AGENT),
        vec![format!("fuigo-cli/{}", fuigo_version::VERSION)]
    );
    assert_eq!(
        header_values(&captured, axum::http::header::CONTENT_TYPE),
        vec!["application/json".to_string()]
    );
    assert_eq!(
        header_values(&captured, axum::http::header::ACCEPT),
        vec!["application/json, text/event-stream".to_string()]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn anonymous_access_probe_preserves_configured_user_agent() {
    let (url, handles) = spawn_fake_streamable_http(axum::http::StatusCode::OK).await;
    let headers = [
        ("User-Agent".to_string(), "custom-ua".to_string()),
        ("Content-Type".to_string(), "text/plain".to_string()),
        ("Accept".to_string(), "text/html".to_string()),
    ];
    let decision =
        resolve_tokenless_with_headers(&url, &headers, OauthInteractivity::NonInteractive).await;
    assert!(matches!(decision, HttpAuthDecision::NoOauthSupport));

    let captured = handles
        .post_headers
        .lock()
        .take()
        .expect("probe POST must reach the fake server");
    assert_eq!(
        header_values(&captured, axum::http::header::USER_AGENT),
        vec!["custom-ua".to_string()]
    );
    assert_eq!(
        header_values(&captured, axum::http::header::CONTENT_TYPE),
        vec!["application/json".to_string()]
    );
    assert_eq!(
        header_values(&captured, axum::http::header::ACCEPT),
        vec!["application/json, text/event-stream".to_string()]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn anonymous_access_probe_accepts_bad_request_reply() {
    let (url, _handles) = spawn_fake_streamable_http(axum::http::StatusCode::BAD_REQUEST).await;
    let decision = resolve_tokenless(&url, OauthInteractivity::NonInteractive).await;
    assert!(matches!(decision, HttpAuthDecision::NoOauthSupport));
}

#[tokio::test(flavor = "multi_thread")]
async fn inconclusive_oauth_probe_stays_fail_closed_on_auth_challenge() {
    let (url, _handles) = spawn_fake_streamable_http(axum::http::StatusCode::UNAUTHORIZED).await;
    let decision = resolve_tokenless(&url, OauthInteractivity::NonInteractive).await;
    assert!(
        matches!(decision, HttpAuthDecision::NeedsInteractiveLogin),
        "auth-challenging server must keep failing closed in non-interactive mode"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn inconclusive_oauth_probe_unreachable_fails_closed() {
    use axum::response::IntoResponse;
    let app = axum::Router::new().route(
        "/mcp",
        axum::routing::get(fake_handle_get).post(|| async {
            futures::future::pending::<()>().await;
            axum::http::StatusCode::OK.into_response()
        }),
    );
    let url = spawn_test_http_server(app).await;
    let decision = resolve_tokenless(&url, OauthInteractivity::NonInteractive).await;
    // A server nobody can reach is a connectivity verdict, not an auth one: still fails this spawn closed, but as the retryable `Unreachable`
    assert!(matches!(decision, HttpAuthDecision::Unreachable));
}

#[tokio::test(flavor = "multi_thread")]
async fn inconclusive_oauth_probe_connects_plain_interactively() {
    let (url, _handles) = spawn_fake_streamable_http(axum::http::StatusCode::UNAUTHORIZED).await;
    let decision = resolve_tokenless(&url, OauthInteractivity::Interactive).await;
    assert!(matches!(decision, HttpAuthDecision::NoOauthSupport));
}

#[tokio::test(flavor = "multi_thread")]
async fn inconclusive_oauth_probe_emits_timeout_and_verdict_events() {
    let (url, _handles) = spawn_fake_streamable_http(axum::http::StatusCode::OK).await;
    let tmp = tempfile::tempdir().unwrap();
    let event_writer = fuigo_session_events::EventWriter::open_at(tmp.path());
    let ctx = probe_ctx(&event_writer, OauthInteractivity::NonInteractive);
    let decision =
        decide_http_auth_over_network("fake", &url, &[], &ctx, TEST_DISCOVERY_TIMEOUT).await;
    assert!(matches!(decision, HttpAuthDecision::NoOauthSupport));

    let jsonl = std::fs::read_to_string(tmp.path().join("events.jsonl")).unwrap();
    let events = event_types(&jsonl);
    let types: Vec<String> = events
        .iter()
        .filter_map(|e| e.get("type").and_then(serde_json::Value::as_str))
        .map(str::to_owned)
        .collect();
    assert!(
        types.iter().any(|t| t == "mcp_oauth_discovery_timeout"),
        "missing timeout event; got {types:?}"
    );
    assert!(
        types.iter().any(|t| t == "mcp_oauth_probe_resolved"),
        "missing verdict event; got {types:?}"
    );
}

// ---- P134 (row 119): a stored, unexpired access token needs no validated authorization-server metadata ----

/// An MCP/AS host. While `healthy` is clear every discovery document fails (HTTP 500, a transient IdP blip); once set it
/// serves valid authorization-server metadata (404 for the other discovery documents). `POST /mcp` always answers 401 and `/token` counts hits and answers a
/// valid token response.
struct MetadataRig {
    url: String,
    token_hits: Arc<std::sync::atomic::AtomicUsize>,
    healthy: Arc<std::sync::atomic::AtomicBool>,
    /// While set, `POST /mcp` answers 200 (the server no longer needs auth) instead of 401.
    anonymous_ok: Arc<std::sync::atomic::AtomicBool>,
    /// While set, every discovery request stalls forever (the outer discovery timeout fires).
    stall: Arc<std::sync::atomic::AtomicBool>,
}

async fn spawn_metadata_rig() -> MetadataRig {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let token_hits = Arc::new(AtomicUsize::new(0));
    let healthy = Arc::new(AtomicBool::new(false));
    let anonymous_ok = Arc::new(AtomicBool::new(false));
    let stall = Arc::new(AtomicBool::new(false));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (counter, flag, doc_base) = (Arc::clone(&token_hits), Arc::clone(&healthy), base.clone());
    let (anon, stalled) = (Arc::clone(&anonymous_ok), Arc::clone(&stall));
    let app = axum::Router::new()
        .route(
            "/token",
            axum::routing::post(move || {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    (
                        [("content-type", "application/json")],
                        r#"{"access_token":"at-new","token_type":"Bearer","expires_in":3600,"refresh_token":"rt-new"}"#,
                    )
                }
            }),
        )
        .route(
            "/mcp",
            axum::routing::post(move || {
                let anon = Arc::clone(&anon);
                async move {
                    if anon.load(Ordering::SeqCst) {
                        axum::http::StatusCode::OK
                    } else {
                        axum::http::StatusCode::UNAUTHORIZED
                    }
                }
            }),
        )
        .fallback(move |uri: axum::http::Uri| {
            let (flag, doc_base, stalled) = (Arc::clone(&flag), doc_base.clone(), Arc::clone(&stalled));
            async move {
                use axum::response::IntoResponse as _;
                if stalled.load(Ordering::SeqCst) {
                    futures::future::pending::<()>().await;
                }
                if flag.load(Ordering::SeqCst) {
                    if !uri.path().contains("oauth-authorization-server") {
                        return axum::http::StatusCode::NOT_FOUND.into_response();
                    }
                    return axum::Json(serde_json::json!({
                        "issuer": format!("{doc_base}/mcp"),
                        "authorization_endpoint": format!("{doc_base}/authorize"),
                        "token_endpoint": format!("{doc_base}/token"),
                        "response_types_supported": ["code"],
                        "code_challenge_methods_supported": ["S256"],
                        "authorization_response_iss_parameter_supported": true,
                    }))
                    .into_response();
                }
                axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        });
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    MetadataRig {
        url: format!("{base}/mcp"),
        token_hits,
        healthy,
        anonymous_ok,
        stall,
    }
}

/// Store a token for `(name, url)` that was received `age_secs` ago and lives `expires_in` seconds.
fn store_token(name: &str, url: &str, expires_in: u64, age_secs: u64, refresh: bool) {
    crate::isolate_fuigo_home_for_tests();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let refresh = if refresh {
        r#","refresh_token":"rt-stored""#
    } else {
        ""
    };
    let creds: crate::rmcp::transport::auth::StoredCredentials = serde_json::from_str(&format!(
        r#"{{"client_id":"c","token_response":{{"access_token":"at-stored","token_type":"bearer","expires_in":{expires_in}{refresh}}},"token_received_at":{}}}"#,
        now - age_secs
    ))
    .unwrap();
    // Locked read-modify-write: the tests of this module share one fuigo home and run in parallel.
    let mut store = crate::credentials::McpCredentialStore::load_default().unwrap_or_default();
    store
        .insert_and_save(name, &url::Url::parse(url).unwrap(), creds)
        .unwrap();
}

/// Generous timeout: on a loaded host the metadata round trips and the refresh must not race it. The stalled-discovery
/// test passes its own short one.
async fn p134_decide(name: &str, url: &str, mode: OauthInteractivity) -> HttpAuthDecision {
    p134_decide_within(name, url, mode, std::time::Duration::from_secs(20)).await
}

async fn p134_decide_within(
    name: &str,
    url: &str,
    mode: OauthInteractivity,
    timeout: std::time::Duration,
) -> HttpAuthDecision {
    let event_writer = fuigo_session_events::EventWriter::noop();
    let ctx = probe_ctx(&event_writer, mode);
    decide_http_auth_over_network(name, url, &[], &ctx, timeout).await
}

fn tokens(rig: &MetadataRig) -> usize {
    rig.token_hits.load(std::sync::atomic::Ordering::SeqCst)
}

#[tokio::test(flavor = "multi_thread")]
async fn p134_stored_valid_token_is_used_when_metadata_fetch_fails_and_token_endpoint_is_never_called()
 {
    for (mode, name) in [
        (OauthInteractivity::NonInteractive, "p134-nonint"),
        (OauthInteractivity::Interactive, "p134-int"),
    ] {
        let rig = spawn_metadata_rig().await;
        store_token(name, &rig.url, 3600, 0, true);
        let HttpAuthDecision::ManagerReady { manager, .. } =
            p134_decide(name, &rig.url, mode).await
        else {
            panic!("{mode:?}: a valid stored token must connect while metadata is down");
        };
        let token = manager.lock().await.get_access_token().await;
        assert_eq!(token.as_deref().ok(), Some("at-stored"), "{mode:?}");
        assert_eq!(
            tokens(&rig),
            0,
            "{mode:?}: nothing may be sent to a guessed {{base}}/token"
        );
    }
}

/// Unexpired but inside rmcp's 30 s refresh window, metadata down: nothing is refreshed against guessed endpoints, and
/// the verdict is "retry", never "log in again" (the server's 401 on an anonymous POST must not be read that way).
#[tokio::test(flavor = "multi_thread")]
async fn p134_token_in_the_refresh_window_defers_instead_of_asking_for_a_login() {
    let rig = spawn_metadata_rig().await;
    store_token("p134-win-nonint", &rig.url, 3600, 3600 - 10, true);
    let decision = p134_decide(
        "p134-win-nonint",
        &rig.url,
        OauthInteractivity::NonInteractive,
    )
    .await;
    assert!(
        matches!(decision, HttpAuthDecision::Unreachable),
        "a stored login that only awaits metadata must be retryable"
    );
    assert_eq!(tokens(&rig), 0);

    let rig = spawn_metadata_rig().await;
    store_token("p134-win-int", &rig.url, 3600, 3600 - 10, true);
    let decision = p134_decide("p134-win-int", &rig.url, OauthInteractivity::Interactive).await;
    assert!(matches!(decision, HttpAuthDecision::ManagerReady { .. }));
    assert_eq!(tokens(&rig), 0);
}

/// An EXPIRED token needs a refresh, which needs validated metadata: deferred (no `{base}/token` request) while the
/// metadata is down, and refreshed on the next attempt once it validates.
#[tokio::test(flavor = "multi_thread")]
async fn p134_expired_token_waits_for_validated_metadata_then_refreshes() {
    let rig = spawn_metadata_rig().await;
    store_token("p134-exp", &rig.url, 60, 3600, true);
    let decision = p134_decide("p134-exp", &rig.url, OauthInteractivity::NonInteractive).await;
    assert!(
        matches!(decision, HttpAuthDecision::Unreachable),
        "expired token with a refresh token, metadata down: retryable"
    );
    assert_eq!(
        tokens(&rig),
        0,
        "the refresh token must not reach a guessed {{base}}/token"
    );

    rig.healthy.store(true, std::sync::atomic::Ordering::SeqCst);
    let decision = p134_decide("p134-exp", &rig.url, OauthInteractivity::NonInteractive).await;
    let HttpAuthDecision::ManagerReady { manager, .. } = decision else {
        panic!("with validated metadata the next attempt must refresh and connect");
    };
    assert_eq!(
        tokens(&rig),
        1,
        "exactly one refresh, to the validated token endpoint"
    );
    assert_eq!(
        manager
            .lock()
            .await
            .get_access_token()
            .await
            .as_deref()
            .ok(),
        Some("at-new")
    );
}

/// The deferral must not hide a server that stopped needing auth: discovery fails, the stored login awaits metadata,
/// but the anonymous POST is accepted, so the server connects plain (as at 15c21ddf and v1.0.20).
#[tokio::test(flavor = "multi_thread")]
async fn p134_server_that_accepts_anonymous_requests_still_connects_plain_with_a_stored_login() {
    let rig = spawn_metadata_rig().await;
    rig.anonymous_ok
        .store(true, std::sync::atomic::Ordering::SeqCst);
    store_token("p134-anon", &rig.url, 60, 3600, true);
    let decision = p134_decide("p134-anon", &rig.url, OauthInteractivity::NonInteractive).await;
    assert!(matches!(decision, HttpAuthDecision::NoOauthSupport));
    assert_eq!(tokens(&rig), 0);
}

/// Discovery that stalls past the outer timeout is the same case as one that errors: retryable, nothing refreshed.
#[tokio::test(flavor = "multi_thread")]
async fn p134_stalled_discovery_defers_a_stored_login_too() {
    let rig = spawn_metadata_rig().await;
    rig.stall.store(true, std::sync::atomic::Ordering::SeqCst);
    store_token("p134-stall", &rig.url, 3600, 3600 - 10, true);
    let decision = p134_decide_within(
        "p134-stall",
        &rig.url,
        OauthInteractivity::NonInteractive,
        TEST_DISCOVERY_TIMEOUT,
    )
    .await;
    assert!(
        matches!(decision, HttpAuthDecision::Unreachable),
        "a timed-out discovery with a stored login must be retryable, not a login prompt"
    );
    assert_eq!(tokens(&rig), 0);
}

/// No refresh token and expired: nothing awaits metadata, the login really is needed.
#[tokio::test(flavor = "multi_thread")]
async fn p134_expired_token_without_refresh_still_needs_a_login() {
    let rig = spawn_metadata_rig().await;
    store_token("p134-dead", &rig.url, 60, 3600, false);
    let decision = p134_decide("p134-dead", &rig.url, OauthInteractivity::NonInteractive).await;
    assert!(matches!(decision, HttpAuthDecision::NeedsInteractiveLogin));
    assert_eq!(tokens(&rig), 0);
}

async fn spawn_counting_http_server() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handler_counter = Arc::clone(&counter);
    let app = axum::Router::new().fallback(move || {
        let c = Arc::clone(&handler_counter);
        async move {
            c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            axum::http::StatusCode::NOT_FOUND
        }
    });
    (spawn_test_http_server(app).await, counter)
}

#[tokio::test(flavor = "multi_thread")]
async fn session_spawn_sends_zero_network_requests() {
    let (url, counter) = spawn_counting_http_server().await;
    let event_writer = fuigo_session_events::EventWriter::noop();

    let session_ctx = session_test_ctx(&event_writer);
    let client = start_mcp_server(
        make_http_server("fake", &url),
        None,
        None,
        None,
        &session_ctx,
    )
    .await
    .expect("plain HTTP client");
    assert!(!client.has_auth(), "no stored creds → plain HTTP client");
    assert_eq!(
        counter.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "session spawn must perform zero network requests"
    );

    let login_ctx =
        session_test_ctx(&event_writer).with_oauth_discovery(McpOauthDiscovery::Network);
    let _ = start_mcp_server(make_http_server("fake", &url), None, None, None, &login_ctx)
        .await
        .expect("discovery resolves no-oauth against the counting fake");
    assert!(
        counter.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "login path still runs network discovery (and proves the counter sees requests)"
    );
}

/// P70a follow-up (Astra f11): a stdio server's `env` values that name `${FUIGO_API_KEY}` are all resolved with the ONE
/// key snapshot the caller took for this server (never each from the key store), an escaped `$${FUIGO_API_KEY}` is the
/// text `${FUIGO_API_KEY}`, other values are untouched, and with no key the reference is left as written.
#[test]
fn apply_stdio_env_resolves_first_party_references_with_the_callers_one_snapshot() {
    let env = vec![
        acp::EnvVariable::new("FUIGO_API_KEY", "${FUIGO_API_KEY}"),
        acp::EnvVariable::new("P70A_BEARER", "Bearer $FUIGO_API_KEY"),
        acp::EnvVariable::new("P70A_ESCAPED", "$${FUIGO_API_KEY}"),
        acp::EnvVariable::new("P70A_OTHER", "${HOME}-$$-plain"),
    ];
    let values = |key: Option<&str>| -> std::collections::BTreeMap<String, String> {
        let mut cmd = Command::new("true");
        apply_stdio_env(&mut cmd, &env, None, key);
        cmd.as_std()
            .get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_string_lossy().into_owned(),
                    v?.to_string_lossy().into_owned(),
                ))
            })
            .filter(|(k, _)| k == "FUIGO_API_KEY" || k.starts_with("P70A_"))
            .collect()
    };
    let with = values(Some("p70a-snapshot-FAKE"));
    assert_eq!(with["FUIGO_API_KEY"], "p70a-snapshot-FAKE");
    assert_eq!(with["P70A_BEARER"], "Bearer p70a-snapshot-FAKE");
    assert_eq!(with["P70A_ESCAPED"], "${FUIGO_API_KEY}");
    assert_eq!(with["P70A_OTHER"], "${HOME}-$$-plain");
    let without = values(None);
    assert_eq!(without["FUIGO_API_KEY"], "${FUIGO_API_KEY}");
    assert_eq!(without["P70A_BEARER"], "Bearer $FUIGO_API_KEY");
}

/// Audit S11-F4: header values set in MCP config are recorded as sent, so a server or gateway that echoes one has it
/// replaced at the display, log and telemetry sinks. Plain protocol headers are not recorded.
#[test]
fn configured_mcp_header_values_are_recorded_as_sent() {
    use fuigo_telemetry::sent_credentials::scrub;
    const KEY: &str = "s11f4-config-header-FAKE-0001";
    const BEARER: &str = "s11f4-config-bearer-FAKE-0002";
    let headers = parse_config_headers(
        "srv",
        "transport",
        [
            ("X-Api-Key", KEY),
            ("X-Auth", "Bearer s11f4-config-bearer-FAKE-0002"),
            ("Accept", "application/json, text/event-stream"),
        ]
        .into_iter(),
    );
    assert_eq!(headers.len(), 3);
    for secret in [KEY, BEARER] {
        let echoed = format!("502 from gateway: bad header {secret}");
        assert_ne!(scrub(&echoed).as_ref(), echoed, "{secret} was not recorded");
    }
    let accept = "negotiation failed: application/json, text/event-stream";
    assert_eq!(
        scrub(accept).as_ref(),
        accept,
        "a protocol header was recorded"
    );
}

/// P70a x P70b (restack s28): when late binding hands an MCP server the saved key, in an HTTP header, a stdio `env`
/// value or a stdio arg, the key is recorded as a credential actually sent, so an echo of it in error or log text is
/// replaced by P70b's scrub. A value without a reference, an escaped reference and a missing key record nothing.
/// Each case uses its own fake key: the registry is process-wide.
#[test]
fn a_first_party_key_handed_to_an_mcp_server_is_recorded_as_sent() {
    use fuigo_telemetry::sent_credentials::scrub;
    let echoed = |key: &str| format!("401 from upstream: invalid key {key}");
    let scrubbed = |key: &str| scrub(&echoed(key)).into_owned();

    const UNSENT: &str = "p70a-p70b-unsent-FAKE-0000";
    assert_eq!(
        send_first_party_key_references("plain value", Some(UNSENT)),
        "plain value"
    );
    assert_eq!(
        send_first_party_key_references("$${FUIGO_API_KEY}", Some(UNSENT)),
        "${FUIGO_API_KEY}"
    );
    assert_eq!(
        send_first_party_key_references("${FUIGO_API_KEY}", None),
        "${FUIGO_API_KEY}"
    );
    assert_eq!(
        scrubbed(UNSENT),
        echoed(UNSENT),
        "a key that was not handed over was recorded"
    );

    const HEADER: &str = "p70a-p70b-header-FAKE-0001";
    let headers = http_headers_for_server(
        vec![
            acp::HttpHeader::new("Authorization", "Bearer ${FUIGO_API_KEY}"),
            acp::HttpHeader::new("X-Other", "plain"),
        ],
        None,
        Some(HEADER),
    );
    assert_eq!(headers[0].1, format!("Bearer {HEADER}"));
    assert_eq!(headers[1].1, "plain");
    assert_eq!(
        scrubbed(HEADER),
        echoed("<redacted>"),
        "a key sent in an MCP header was not recorded"
    );

    const ENV: &str = "p70a-p70b-stdio-env-FAKE-0002";
    let mut cmd = Command::new("true");
    apply_stdio_env(
        &mut cmd,
        &[acp::EnvVariable::new("TOKEN", "${FUIGO_API_KEY}")],
        None,
        Some(ENV),
    );
    assert_eq!(
        scrubbed(ENV),
        echoed("<redacted>"),
        "a key sent in a stdio env value was not recorded"
    );

    const ARG: &str = "p70a-p70b-stdio-arg-FAKE-0003";
    assert_eq!(
        send_first_party_key_references("--key=$FUIGO_API_KEY", Some(ARG)),
        format!("--key={ARG}")
    );
    assert_eq!(
        scrubbed(ARG),
        echoed("<redacted>"),
        "a key sent in a stdio arg was not recorded"
    );
}

#[test]
fn apply_stdio_env_session_id_cannot_be_shadowed() {
    let mut cmd = Command::new("true");
    let env = vec![acp::EnvVariable::new("FUIGO_SESSION_ID", "spoofed")];
    apply_stdio_env(&mut cmd, &env, Some("sess-real"), None);

    let value = cmd
        .as_std()
        .get_envs()
        .find(|(k, _)| *k == "FUIGO_SESSION_ID")
        .and_then(|(_, v)| v)
        .map(|v| v.to_string_lossy().into_owned());
    assert_eq!(value.as_deref(), Some("sess-real"));
}

#[cfg(unix)]
#[tokio::test]
async fn t05_mcp_hook_lsp_spawn_paths_mcp() {
    const NAME: &str = "t05_mcp_hook_lsp_spawn_paths_mcp";
    if std::env::var("T05_CHILD_TEST").as_deref() != Ok(NAME) {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.arg(NAME)
            .arg("--test-threads=1")
            .env("T05_CHILD_TEST", NAME)
            .env("OPENAI_API_KEY", "fake-ambient")
            .env("ANTHROPIC_API_KEY", "fake-ambient");
        let output = cmd.output().unwrap();
        let diagnostics = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .replace("fake-ambient", "[redacted]")
        .replace("fake-selected", "[redacted]");
        assert!(
            output.status.success(),
            "isolated MCP probe failed: {diagnostics}"
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let events = fuigo_session_events::EventWriter::noop();
    let ctx = session_test_ctx(&events);
    for selected in [false, true] {
        let marker = dir
            .path()
            .join(if selected { "selected" } else { "default" });
        let check = if selected {
            "test \"$OPENAI_API_KEY\" = fake-selected"
        } else {
            "test -z \"${OPENAI_API_KEY+x}\""
        };
        let script = format!(
            "{check} && test -z \"${{ANTHROPIC_API_KEY+x}}\" && /bin/sh -c '{check} && test -z \"${{ANTHROPIC_API_KEY+x}}\"' && printf 1 > \"$T05_MARKER\""
        );
        let mut server = acp::McpServerStdio::new("t05", PathBuf::from("/bin/sh"));
        server.args = vec!["-c".into(), script];
        server.env = vec![acp::EnvVariable::new(
            "T05_MARKER",
            marker.to_string_lossy().into_owned(),
        )];
        if selected {
            server
                .env
                .push(acp::EnvVariable::new("OPENAI_API_KEY", "fake-selected"));
        }
        // This entrypoint creates the transport without performing a handshake.
        // Keep it alive until the real child and grandchild record their checks.
        let client = start_mcp_server(acp::McpServer::Stdio(server), None, None, None, &ctx)
            .await
            .expect("local MCP probe should spawn");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !std::fs::read_to_string(&marker).is_ok_and(|contents| contents == "1") {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("MCP child/grandchild did not record successful credential checks");
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "1");
        drop(client);
    }
}

/// P86 (CB-1), stdio MCP servers: the credentials sit in the agent's OWN environment (a fresh
/// test process; literal names, so an emptied denylist cannot empty the test). The server and its
/// child must not see them, `P86_BENIGN` proves the parent env does reach the server, and a key
/// the user wrote into the server's `env` still arrives.
#[cfg(unix)]
#[tokio::test]
async fn p86_stdio_mcp_servers_never_see_parent_credentials() {
    const NAME: &str = "p86_stdio_mcp_servers_never_see_parent_credentials";
    if std::env::var("P86_CHILD_TEST").as_deref() != Ok(NAME) {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.arg(NAME)
            .args(["--test-threads=1", "--nocapture"])
            .env("P86_CHILD_TEST", NAME)
            .env("P86_BENIGN", "kept");
        for name in [
            "FLUX_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "FUIGO_API_KEY",
            "OPENAI_API_KEY",
            "P86_CORP_KEY",
        ] {
            cmd.env(name, "fake-p86-ambient");
        }
        let output = cmd.output().unwrap();
        let diagnostics = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .replace("fake-p86-", "[redacted]-");
        assert!(
            output.status.success(),
            "isolated P86 MCP probe failed: {diagnostics}"
        );
        assert!(
            diagnostics.contains("test result: ok. 1 passed"),
            "{diagnostics}"
        );
        return;
    }
    // What the config loader does with a user's `env_key = "P86_CORP_KEY"`.
    fuigo_tools::util::shell_env_policy::register_credential_env_names(["P86_CORP_KEY"]);
    let dir = tempfile::tempdir().unwrap();
    let events = fuigo_session_events::EventWriter::noop();
    // F2 A2: a deferred start is the same spawn, so the same rules hold for it.
    for (selected, deferred) in [(false, false), (true, false), (false, true), (true, true)] {
        let ctx = session_test_ctx(&events).with_deferred(if deferred {
            HashMap::from([("p86".to_string(), vec![])])
        } else {
            HashMap::new()
        });
        let marker = dir.path().join(format!("{selected}-{deferred}"));
        let flux = if selected {
            "test \"$FLUX_API_KEY\" = fake-p86-selected"
        } else {
            "test -z \"${FLUX_API_KEY+x}\""
        };
        let check = format!(
            "test \"$P86_BENIGN\" = kept && {flux} && test -z \"${{ANTHROPIC_AUTH_TOKEN+x}}${{FUIGO_API_KEY+x}}${{OPENAI_API_KEY+x}}${{P86_CORP_KEY+x}}\""
        );
        let script = format!("{check} && /bin/sh -c '{check}' && printf 1 > \"$P86_MARKER\"");
        let mut server = acp::McpServerStdio::new("p86", PathBuf::from("/bin/sh"));
        server.args = vec!["-c".into(), script];
        server.env = vec![acp::EnvVariable::new(
            "P86_MARKER",
            marker.to_string_lossy().into_owned(),
        )];
        if selected {
            server
                .env
                .push(acp::EnvVariable::new("FLUX_API_KEY", "fake-p86-selected"));
        }
        let client = start_mcp_server(acp::McpServer::Stdio(server), None, None, None, &ctx)
            .await
            .expect("local MCP probe should spawn");
        if deferred {
            // The probe exits without answering, so the handshake fails; only the spawn matters here.
            let _ = client.ensure_initialized().await;
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !std::fs::read_to_string(&marker).is_ok_and(|contents| contents == "1") {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("selected={selected} deferred={deferred}: the MCP child or grandchild saw a parent credential")
        });
        drop(client);
    }
}

#[test]
fn mcp_icon_from_rmcp_drops_empty_and_disallowed_src() {
    assert!(McpIcon::from_rmcp(rmcp::model::Icon::new("   ")).is_none());
    assert!(
        McpIcon::from_rmcp(rmcp::model::Icon::new("http://insecure.example/icon.png")).is_none()
    );
    assert!(McpIcon::from_rmcp(rmcp::model::Icon::new("javascript:alert(1)")).is_none());

    let icon = rmcp::model::Icon::new("https://example.com/icon.png")
        .with_mime_type("image/png")
        .with_sizes(vec!["48x48".to_string()])
        .with_theme(rmcp::model::IconTheme::Dark);
    let converted = McpIcon::from_rmcp(icon).unwrap();
    assert_eq!(converted.src, "https://example.com/icon.png");
    assert_eq!(converted.mime_type.as_deref(), Some("image/png"));
    assert_eq!(converted.sizes.as_deref(), Some(&["48x48".to_string()][..]));
    assert_eq!(converted.theme, Some(McpIconTheme::Dark));

    let padded = rmcp::model::Icon::new("  https://example.com/padded.png  ");
    assert_eq!(
        McpIcon::from_rmcp(padded).unwrap().src,
        "https://example.com/padded.png"
    );

    let data = rmcp::model::Icon::new("data:image/png;base64,aaa");
    assert!(McpIcon::from_rmcp(data).is_some());
}

#[test]
fn mcp_icon_from_rmcp_list_caps_count_and_src_bytes() {
    let many: Vec<_> = (0..20)
        .map(|i| rmcp::model::Icon::new(format!("https://example.com/{i}.png")))
        .collect();
    assert_eq!(
        McpIcon::from_rmcp_list(Some(many)).len(),
        MAX_MCP_ICONS_PER_ENTITY
    );

    let huge = format!("https://example.com/{}", "x".repeat(MAX_MCP_ICON_SRC_BYTES));
    assert!(McpIcon::from_rmcp(rmcp::model::Icon::new(huge)).is_none());
}

#[test]
fn mcp_icon_from_rmcp_caps_mime_type_and_sizes() {
    let long_mime = "a".repeat(MAX_MCP_ICON_MIME_TYPE_BYTES + 1);
    let converted = McpIcon::from_rmcp(
        rmcp::model::Icon::new("https://example.com/icon.png").with_mime_type(long_mime),
    )
    .unwrap();
    assert_eq!(converted.mime_type, None);

    let many_sizes: Vec<_> = (0..20).map(|i| format!("{i}x{i}")).collect();
    let converted = McpIcon::from_rmcp(
        rmcp::model::Icon::new("https://example.com/icon.png").with_sizes(many_sizes),
    )
    .unwrap();
    assert_eq!(
        converted.sizes.as_ref().map(|s| s.len()),
        Some(MAX_MCP_ICON_SIZES)
    );

    let long_token = "x".repeat(MAX_MCP_ICON_SIZE_TOKEN_BYTES + 1);
    let converted = McpIcon::from_rmcp(
        rmcp::model::Icon::new("https://example.com/icon.png")
            .with_sizes(vec![long_token, "48x48".to_string()]),
    )
    .unwrap();
    assert_eq!(converted.sizes.as_deref(), Some(&["48x48".to_string()][..]));
}

#[test]
fn record_tool_icons_insert_empty_removes() {
    let mut state = McpState::new(vec![]);
    let name = "server__tool".to_string();
    let icons = vec![McpIcon {
        src: "https://example.com/a.png".to_string(),
        mime_type: None,
        sizes: None,
        theme: None,
    }];
    state.record_tool_icons(name.clone(), icons);
    assert_eq!(state.mcp_tool_icons.get(&name).map(|v| v.len()), Some(1));
    state.record_tool_icons(name.clone(), Vec::new());
    assert!(!state.mcp_tool_icons.contains_key(&name));
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_the_spawn_guard_kills_grandchildren() {
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let mut cmd = Command::new("sh");
    cmd.args(["-c", "sleep 600 & echo $!; wait"])
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true);
    fuigo_tools::util::detach_command(&mut cmd);
    #[allow(clippy::disallowed_methods)]
    let mut child = cmd.spawn().expect("spawn wrapper");
    let mut group = ProcessGroup::new().expect("group");
    group.attach(&child).expect("attach");

    let stdout = child.stdout.take().expect("piped stdout");
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .await
        .expect("read grandchild pid");
    let grandchild: u32 = line.trim().parse().expect("parse grandchild pid");
    let guard = SpawnGuard::new(child, Some(Arc::new(group)));
    assert!(
        unix_process_exists(grandchild),
        "grandchild must be alive before the guard drops"
    );

    drop(guard);

    let deadline = Instant::now() + Duration::from_secs(5);
    while unix_process_exists(grandchild) {
        assert!(
            Instant::now() < deadline,
            "grandchild {grandchild} survived the guard drop"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn spawn_into_a_closed_scope_fails_fast() {
    let scope = ProcessScope::new();
    scope.kill_all();

    let mut cmd = Command::new("sleep");
    cmd.arg("600").kill_on_drop(true);
    fuigo_tools::util::detach_command(&mut cmd);
    let result = SafeTokioChildProcess::spawn(
        cmd,
        Some(&scope),
        ProcessScope::new(),
        None,
        "closed-scope".to_string(),
        fuigo_session_events::EventWriter::noop(),
    )
    .await;

    assert!(
        result.is_err(),
        "spawning into a closed scope must fail fast, not start a doomed server"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// Unreachable-spawn retry (McpError::Unreachable + McpState cooldown gating)
// ═══════════════════════════════════════════════════════════════════════════

/// `Unreachable` is a connectivity verdict: never auth, always retryable, still attributable to its server for failure recording.
#[test]
fn unreachable_error_is_retryable_not_auth() {
    let err = McpError::Unreachable {
        server: "srv".to_string(),
    };
    assert!(!err.is_auth_rejection());
    assert!(err.is_unreachable());
    assert_eq!(err.server_name(), Some("srv"));
    // AuthRequired stays the only pre-spawn auth gate.
    assert!(
        McpError::AuthRequired {
            server: "srv".to_string()
        }
        .is_auth_rejection()
    );
}

/// Candidates are returned only when the cooldown expired AND the server is still configured.
/// A taken candidate is in-flight (holding an attempt token) and is not handed to another trigger until its attempt settles.
#[test]
fn unreachable_retry_candidates_respect_cooldown_and_config() {
    let mut state = McpState::new(vec![
        make_stdio_server("due", "/bin/due"),
        make_stdio_server("cooling", "/bin/cooling"),
    ]);
    let now = std::time::Instant::now();
    state.record_unreachable_failure_at("due", "conn refused".to_string(), now);
    state.record_unreachable_failure_at(
        "cooling",
        "conn refused".to_string(),
        now + McpState::UNREACHABLE_RETRY_COOLDOWN,
    );
    // A server no longer in the config list is never a candidate.
    state.record_unreachable_failure_at("unconfigured", "conn refused".to_string(), now);

    let taken = state.take_unreachable_retry_candidates();
    assert_eq!(taken.len(), 1);
    let (name, token) = taken[0].clone();
    assert_eq!(name, "due");
    // Both failures land in init_failed (Unavailable in status snapshots)
    assert!(state.init_failed.contains_key("due"));
    assert!(state.init_failed.contains_key("cooling"));

    // In-flight: no other trigger can take the same server, even though the attempt may outlive any fixed cooldown
    assert!(state.take_unreachable_retry_candidates().is_empty());
    // Recording from the init path never demotes an in-flight attempt.
    state.record_unreachable_failure_at("due", "racing".to_string(), now);
    assert!(state.take_unreachable_retry_candidates().is_empty());

    // A failed settle restarts the cooldown from settle time (still cooling now), refreshing the detail
    state.settle_unreachable_attempt_failed("due", token, "still down".to_string());
    assert_eq!(
        state.init_failed.get("due").map(String::as_str),
        Some("still down")
    );
    assert!(state.take_unreachable_retry_candidates().is_empty());

    // Success path: finish requires the token and clears the failure record.
    state.record_unreachable_failure_at("due", "again".to_string(), now);
    let (name, token) = state.take_unreachable_retry_candidates()[0].clone();
    assert!(state.finish_unreachable_attempt(&name, token));
    assert!(!state.init_failed.contains_key("due"));
    // Settling twice (or with a stale token) is a no-op.
    assert!(!state.finish_unreachable_attempt(&name, token));
}

/// Config teardown mid-attempt invalidates the attempt token.
/// A stale attempt can neither install (finish returns false) nor re-pollute the records its teardown cleaned (failed/unretryable settles no-op).
#[test]
fn unreachable_attempt_token_invalidated_by_config_teardown() {
    let mut state = McpState::new(vec![
        make_stdio_server("keep", "/bin/keep"),
        make_stdio_server("gone", "/bin/gone"),
    ]);
    let now = std::time::Instant::now();
    state.record_unreachable_failure_at("gone", "down".to_string(), now);
    let (name, token) = state.take_unreachable_retry_candidates()[0].clone();
    assert_eq!(name, "gone");

    // The server is removed from config while the attempt is in flight.
    state
        .update_configs_diff(vec![make_stdio_server("keep", "/bin/keep")])
        .expect("should detect change");
    assert!(!state.init_failed.contains_key("gone"));

    assert!(!state.finish_unreachable_attempt("gone", token));
    assert!(!state.settle_unreachable_attempt_unretryable("gone", token));
    state.settle_unreachable_attempt_failed("gone", token, "stale".to_string());
    assert!(!state.init_failed.contains_key("gone"));
    assert!(state.take_unreachable_retry_candidates().is_empty());
}

/// Config updates must not leave a stale unreachable schedule behind: the diff path forgets removed servers, the full-replace path clears everything.
#[test]
fn unreachable_schedule_cleared_on_config_updates() {
    let mut state = McpState::new(vec![
        make_stdio_server("keep", "/bin/keep"),
        make_stdio_server("remove", "/bin/remove"),
    ]);
    let now = std::time::Instant::now();
    state.record_unreachable_failure_at("keep", "down".to_string(), now);
    state.record_unreachable_failure_at("remove", "down".to_string(), now);

    let diff = state
        .update_configs_diff(vec![make_stdio_server("keep", "/bin/keep")])
        .expect("should detect change");
    assert_eq!(diff.removed, vec!["remove"]);
    assert!(!state.init_failed.contains_key("remove"));
    // The removed server is no longer scheduled; the kept server still is
    let taken: Vec<McpServerName> = state
        .take_unreachable_retry_candidates()
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(taken, vec!["keep".to_string()]);

    // A full replace clears the whole schedule (including in-flight attempts)
    assert!(state.update_configs(vec![make_stdio_server("keep", "/bin/keep2")]));
    assert!(state.take_unreachable_retry_candidates().is_empty());
    assert!(state.init_failed.is_empty());
}

/// A fresh init attempt (`mark_servers_initializing`) supersedes any pending unreachable-respawn schedule.
/// The attempt itself re-records on failure, so a server recovered by a full re-init cannot be respawned over later.
#[test]
fn fresh_init_attempt_clears_unreachable_schedule() {
    let mut state = McpState::new(vec![make_stdio_server("srv", "/bin/srv")]);
    state.record_unreachable_failure_at("srv", "down".to_string(), std::time::Instant::now());

    state.mark_servers_initializing(vec!["srv".to_string()]);
    assert!(!state.init_failed.contains_key("srv"));
    assert!(state.take_unreachable_retry_candidates().is_empty());
}

/// An attempt whose future was cancelled never settles.
/// After the lease expires the server is takeable again with a fresh token and the zombie attempt's old token no-ops.
#[test]
fn unreachable_attempt_lease_reclaims_cancelled_attempts() {
    let mut state = McpState::new(vec![make_stdio_server("srv", "/bin/srv")]);
    let now = std::time::Instant::now();
    state.record_unreachable_failure_at("srv", "down".to_string(), now);
    let (_, old_token) = state.take_unreachable_retry_candidates_at(now)[0].clone();

    // Within the lease the attempt is exclusive.
    assert!(
        state
            .take_unreachable_retry_candidates_at(now + McpState::UNREACHABLE_ATTEMPT_LEASE)
            .is_empty()
    );

    // Past the lease the server is handed out again with a new token…
    let later = now + McpState::UNREACHABLE_ATTEMPT_LEASE + std::time::Duration::from_secs(1);
    let taken = state.take_unreachable_retry_candidates_at(later);
    assert_eq!(taken.len(), 1);
    let (name, new_token) = taken[0].clone();
    assert_eq!(name, "srv");
    assert_ne!(new_token, old_token);

    // …and the zombie attempt's token is dead: it cannot install or settle.
    assert!(!state.finish_unreachable_attempt("srv", old_token));
    state.settle_unreachable_attempt_failed("srv", old_token, "stale".to_string());
    // The server is still owned by the new attempt (settle with the new token works)
    assert!(state.finish_unreachable_attempt("srv", new_token));
}

/// Typed verdicts and transport-level handshake/client errors are retryable; protocol junk and auth are not.
#[test]
fn transient_connectivity_classification() {
    assert!(
        McpError::Unreachable {
            server: "srv".to_string()
        }
        .is_transient_connectivity()
    );
    assert!(
        McpError::Timeout {
            server: "srv".to_string(),
            timeout_secs: 65
        }
        .is_transient_connectivity()
    );
    assert!(
        McpError::ClientError("transport error: Connection reset by peer (os error 104)".into())
            .is_transient_connectivity()
    );
    assert!(
        McpError::ClientError("error sending request for url (http://x/mcp)".into())
            .is_transient_connectivity()
    );
    // Protocol-level and auth failures stay non-retryable.
    assert!(
        !McpError::ClientError("invalid params: missing field `tools`".into())
            .is_transient_connectivity()
    );
    assert!(
        !McpError::AuthRequired {
            server: "srv".to_string()
        }
        .is_transient_connectivity()
    );
    // The connect-failure subset excludes timeouts and mid-stream drops.
    assert!(
        McpError::Unreachable {
            server: "srv".to_string()
        }
        .is_connect_failure()
    );
    assert!(
        McpError::ClientError("tcp connect error: Connection refused (os error 61)".into())
            .is_connect_failure()
    );
    assert!(
        !McpError::Timeout {
            server: "srv".to_string(),
            timeout_secs: 65
        }
        .is_connect_failure()
    );
    assert!(
        !McpError::ClientError("transport error: Connection reset by peer (os error 104)".into())
            .is_connect_failure()
    );
    assert!(
        !McpError::ClientError("request timed out awaiting the server response".into())
            .is_connect_failure(),
        "post-connect timeouts stay out of the connect-phase class"
    );
}

/// A connect-phase probe failure means the server was never reached; a legacy
/// retry against the same endpoint would only double the time-to-error, so the
/// probe surfaces the failure instead of returning a legacy verdict.
#[tokio::test(flavor = "multi_thread")]
async fn probe_connect_failure_surfaces_instead_of_legacy_fallback() {
    // A port that just stopped listening: connection refused at connect phase.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    drop(listener);

    let client = fake_http_client_probing(&url, 5);
    let config = HttpConfig {
        url: url.clone(),
        headers: vec![],
        local_agent_endpoint: false,
        bearer_token_file: None,
        headers_helper: None,
    };
    let http_client = McpClient::build_http_client(
        &config,
        "fake",
        crate::mcp_http_client::WarnBudget::default(),
        &mut None,
    )
    .await
    .expect("client builds");
    let transport = StreamableHttpClientTransport::with_client(
        http_client,
        StreamableHttpClientTransportConfig::with_uri(url.as_str()),
    );

    let err = match client.probe_modern(transport).await {
        Err(err) => err,
        Ok(ProbeVerdict::Modern(_)) => panic!("no server is listening"),
        Ok(ProbeVerdict::Legacy { probe_error }) => {
            panic!("connect failures must not become a legacy verdict: {probe_error}")
        }
    };
    assert!(
        err.is_connect_failure(),
        "the surfaced error must classify as a connect failure: {err}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_connect_handshake_classifies_connect_phase() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    drop(listener);

    let event_writer = fuigo_session_events::EventWriter::noop();
    let ctx = session_test_ctx(&event_writer);
    let client = start_mcp_server(make_http_server("refused", &url), None, None, None, &ctx)
        .await
        .expect("a plain HTTP client builds without network");
    let err = client
        .ensure_initialized()
        .await
        .expect_err("a refused port must fail the handshake");
    assert!(
        err.is_connect_failure(),
        "a real refused-connect handshake must classify connect-phase: {err}"
    );
}

#[tokio::test]
async fn grok_agent_id_header_rejects_invalid_session_id() {
    let writer = fuigo_session_events::EventWriter::noop();
    let ctx = McpSpawnCtx::for_session(
        "bad\nsession",
        &writer,
        OauthInteractivity::Interactive,
        None,
    )
    .with_grok_agent_id_header();
    let server = acp::McpServer::Http(
        acp::McpServerHttp::new("local", "http://127.0.0.1:9/mcp").headers(vec![]),
    );

    let error = match start_mcp_server(server, None, None, None, &ctx).await {
        Ok(_) => panic!("invalid header value must fail closed"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("invalid X-Grok-Agent-ID value"));
}

mod tool_name_admission {
    use super::*;

    const SERVER: &str = "io-github-taylorwilsdon-google-workspace-mcp";

    /// A reverse-DNS server plus a descriptive tool name (79 chars qualified) is admitted
    /// verbatim: the registry key, the `Tool::id` and the registration name all agree on the
    /// full `server__tool` key, and nothing is shortened.
    #[test]
    fn registration_and_tool_id_agree_on_the_qualified_name() {
        let tool = McpTool::new(
            "batch_modify_gmail_message_labels".to_string(),
            "desc".to_string(),
            SERVER.to_string(),
            Arc::new(Mutex::new(McpState::new(vec![]))),
            serde_json::json!({"type": "object"}),
            None,
        );
        let qualified = format!("{SERVER}__batch_modify_gmail_message_labels");
        assert_eq!(qualified.len(), 79);
        assert!(validate_tool_name(&qualified).is_err());
        let erased = McpErasedTool { tool: tool.clone() };
        assert_eq!(fuigo_tool_runtime::Tool::id(&erased).as_str(), qualified);
        let registration = tool
            .into_registration()
            .expect("registers under the full qualified name");
        assert_eq!(registration.name, qualified);
        let (_id, server, name) =
            parse_mcp_qualified_name(&registration.name).expect("parses as server__tool");
        assert_eq!(server, SERVER);
        assert_eq!(name, "batch_modify_gmail_message_labels");
    }
}

mod server_name_sanitizing {
    use super::*;

    #[test]
    fn identity_for_well_formed_names() {
        // Every name a known host sends today, verbatim: Murage's four and a few common shapes.
        for name in [
            "agents",
            "browser",
            "composio",
            "computer",
            "github",
            "chrome-devtools",
            "my_server-2",
            "A1",
        ] {
            assert_eq!(
                sanitize_mcp_server_name(name),
                name,
                "{name} must pass through unchanged"
            );
        }
    }

    #[test]
    fn reverse_dns_ids_become_tool_id_safe() {
        assert_eq!(
            sanitize_mcp_server_name("com.microsoft-playwright-mcp"),
            "com-microsoft-playwright-mcp"
        );
        assert_eq!(
            sanitize_mcp_server_name("com.notion-notion-mcp"),
            "com-notion-notion-mcp"
        );
        assert_eq!(
            sanitize_mcp_server_name("com.github-github-mcp-server"),
            "com-github-github-mcp-server"
        );
    }

    #[test]
    fn delimiter_runs_collapse_and_edges_trim() {
        assert_eq!(sanitize_mcp_server_name("a__b"), "a_b");
        assert_eq!(sanitize_mcp_server_name("a___b"), "a_b");
        assert_eq!(sanitize_mcp_server_name(".hidden."), "hidden");
        assert_eq!(sanitize_mcp_server_name("a b/c"), "a-b-c");
        assert_eq!(sanitize_mcp_server_name("caf\u{e9}"), "caf");
        assert_eq!(sanitize_mcp_server_name("..."), "mcp");
        assert_eq!(sanitize_mcp_server_name(""), "mcp");
        // An edge `_` would fuse with the `__` delimiter into `___`, an ambiguous qualified name.
        assert_eq!(sanitize_mcp_server_name("com.foo_"), "com-foo");
        assert_eq!(sanitize_mcp_server_name("_lead"), "lead");
        assert_eq!(sanitize_mcp_server_name("_-_"), "mcp");
        assert!(parse_mcp_qualified_name("com-foo___tool").is_none());
        assert!(
            parse_mcp_qualified_name(&format!("{}__tool", sanitize_mcp_server_name("com.foo_")))
                .is_some()
        );
    }

    #[test]
    fn sanitized_name_yields_a_registrable_qualified_name() {
        let raw = "com.microsoft-playwright-mcp";
        let broken = format!("{raw}{MCP_TOOL_NAME_DELIMITER}browser_click");
        assert!(
            parse_mcp_qualified_name(&broken).is_none(),
            "the raw reverse-DNS name is rejected by the tool-id charset; that is the defect"
        );
        let fixed = format!(
            "{}{MCP_TOOL_NAME_DELIMITER}browser_click",
            sanitize_mcp_server_name(raw)
        );
        let (_, server, tool) = parse_mcp_qualified_name(&fixed).expect("sanitized name registers");
        assert_eq!(server, "com-microsoft-playwright-mcp");
        assert_eq!(tool, "browser_click");
        assert!(validate_tool_name(&fixed).is_ok());
    }

    #[test]
    fn set_name_round_trips_through_every_variant() {
        let mut stdio = acp::McpServer::Stdio(acp::McpServerStdio::new(
            "x".to_string(),
            PathBuf::from("cmd"),
        ));
        set_mcp_server_name(&mut stdio, "y".to_string());
        assert_eq!(mcp_server_name(&stdio), "y");
        let mut http = acp::McpServer::Http(acp::McpServerHttp::new(
            "x".to_string(),
            "https://e/".to_string(),
        ));
        set_mcp_server_name(&mut http, "y".to_string());
        assert_eq!(mcp_server_name(&http), "y");
        let mut sse = acp::McpServer::Sse(acp::McpServerSse::new(
            "x".to_string(),
            "https://e/".to_string(),
        ));
        set_mcp_server_name(&mut sse, "y".to_string());
        assert_eq!(mcp_server_name(&sse), "y");
    }
}

#[tokio::test]
async fn undecodable_stdio_output_is_skipped_without_copying_it_to_events() {
    const KEY: &str = "p113-FAKE-explicit-mcp-key-7f3c9a1e5b";
    let resolved = send_first_party_key_references("--key=${FUIGO_API_KEY}", Some(KEY));
    assert_eq!(
        resolved,
        format!("--key={KEY}"),
        "control: the server is handed the key"
    );
    // An exported key is expanded at config load, so the text arrives already holding it.
    const EXPORTED: &str = "p113-FAKE-exported-mcp-key-3b9d0c";
    let expanded = format!("--key={EXPORTED}");
    let resolved = send_first_party_key_references(&expanded, Some(EXPORTED));
    assert_eq!(resolved, expanded, "control: the text is handed on as is");

    let dir = tempfile::tempdir().unwrap();
    let events = fuigo_session_events::EventWriter::open_at(dir.path());
    let (mut server_out, client_in) = tokio::io::duplex(64 * 1024);
    let mut transport =
        ResilientRwTransport::new(client_in, tokio::io::sink(), "p113".to_string(), events);

    let valid = r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#;
    let whole = format!("debug: starting with key {KEY} on stdio, and also {EXPORTED}");
    let straddling = format!("{}{KEY} trailing text", "x".repeat(190));
    server_out
        .write_all(format!("{whole}\n{straddling}\n{valid}\n").as_bytes())
        .await
        .unwrap();
    drop(server_out);
    assert!(
        transport.receive().await.is_some(),
        "both undecodable lines are skipped"
    );

    let persisted = std::fs::read_to_string(dir.path().join("events.jsonl")).unwrap();
    let samples: Vec<String> = persisted
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|v| v["type"] == "mcp_transport_decode_error")
        .map(|v| v["sample"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(samples.len(), 2, "two decode-error events: {persisted}");
    assert!(samples.iter().all(String::is_empty));
    assert!(!persisted.contains("debug: starting"));
    assert!(!persisted.contains("trailing text"));
    // No eight-character run of either key survives anywhere in the file.
    for key in [KEY, EXPORTED] {
        let chars: Vec<char> = key.chars().collect();
        for window in chars.windows(8) {
            let fragment: String = window.iter().collect();
            assert!(
                !persisted.contains(&fragment),
                "events.jsonl holds {fragment:?} of a key"
            );
        }
    }
}

/// P113 (CIE-02): Fuigo's own secret variables, planted in the PARENT by the P113 child-environment probes. Literal on
/// purpose (a probe that read the denylist would plant nothing once it was emptied). `FUIGO_AGENT_SECRET` authenticates
/// an ACP connection to `fuigo agent serve`; `FUIGO_AUTH` is the whole saved login.
#[cfg(unix)]
const P113_INTERNAL_SECRETS: &[&str] = &[
    "FUIGO_AGENT_SECRET",
    "FUIGO_AUTH",
    "FUIGO_AUTH_PATH",
    "FUIGO_SUBSCRIPTIONS_PATH",
    "FUIGO_CHATGPT_PLAN",
    "FUIGO_DEPLOYMENT_KEY",
    "FUIGO_EXTRA_AUTH_KEY",
    "FUIGO_TRACE_UPLOAD_CREDENTIALS_FILE",
    "FUIGO_INTERNAL_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
    "FUIGO_TELEMETRY_EVENTS_API_KEY",
    "FUIGO_TELEMETRY_MIXPANEL_TOKEN",
];

/// The shell test a P113 probe child runs: the benign parent variable arrived, none of [`P113_INTERNAL_SECRETS`]
/// did, except `FUIGO_AGENT_SECRET` when the server's own `env` names it (`explicit`).
#[cfg(unix)]
fn p113_child_check(explicit: bool) -> String {
    let absent: String = P113_INTERNAL_SECRETS
        .iter()
        .filter(|name| !(explicit && **name == "FUIGO_AGENT_SECRET"))
        .map(|name| format!("${{{name}+x}}"))
        .collect();
    let agent = if explicit {
        " && test \"$FUIGO_AGENT_SECRET\" = fake-p113-explicit"
    } else {
        ""
    };
    format!("test \"$P113_BENIGN\" = kept{agent} && test -z \"{absent}\"")
}

/// Re-run `test_name` in a fresh test process whose own environment holds every [`P113_INTERNAL_SECRETS`] entry and
/// `P113_BENIGN=kept`. Returns `true` in the parent (which then returns), `false` in the child (which runs the body).
#[cfg(unix)]
fn p113_parent_env(test_name: &str) -> bool {
    if std::env::var("P113_CHILD_TEST").as_deref() == Ok(test_name) {
        return false;
    }
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.arg(test_name)
        .args(["--test-threads=1", "--nocapture"])
        .env("P113_CHILD_TEST", test_name)
        .env("P113_BENIGN", "kept");
    for name in P113_INTERNAL_SECRETS {
        cmd.env(name, "fake-p113-ambient");
    }
    let output = cmd.output().unwrap();
    let diagnostics = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
    .replace("fake-p113-", "[redacted]-");
    assert!(
        output.status.success(),
        "isolated P113 probe failed: {diagnostics}"
    );
    assert!(
        diagnostics.contains("test result: ok. 1 passed"),
        "the P113 child must run exactly one test: {diagnostics}"
    );
    true
}

/// P113 (CIE-02), stdio MCP servers: Fuigo's own secret variables (the `fuigo agent serve` secret, the saved login,
/// the deployment and telemetry keys) sit in the agent's environment; the server and its child see none of them, and
/// `FUIGO_AGENT_SECRET` written into the server's `env` still arrives.
#[cfg(unix)]
#[tokio::test]
async fn p113_stdio_mcp_servers_never_see_fuigo_internal_secrets() {
    if p113_parent_env("p113_stdio_mcp_servers_never_see_fuigo_internal_secrets") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let events = fuigo_session_events::EventWriter::noop();
    let ctx = session_test_ctx(&events);
    for explicit in [false, true] {
        let marker = dir
            .path()
            .join(if explicit { "explicit" } else { "default" });
        let check = p113_child_check(explicit);
        let script = format!("{check} && /bin/sh -c '{check}' && printf 1 > \"$P113_MARKER\"");
        let mut server = acp::McpServerStdio::new("p113", PathBuf::from("/bin/sh"));
        server.args = vec!["-c".into(), script];
        server.env = vec![acp::EnvVariable::new(
            "P113_MARKER",
            marker.to_string_lossy().into_owned(),
        )];
        if explicit {
            server.env.push(acp::EnvVariable::new(
                "FUIGO_AGENT_SECRET",
                "fake-p113-explicit",
            ));
        }
        let client = start_mcp_server(acp::McpServer::Stdio(server), None, None, None, &ctx)
            .await
            .expect("local MCP probe should spawn");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !std::fs::read_to_string(&marker).is_ok_and(|contents| contents == "1") {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "explicit={explicit}: the MCP child saw a Fuigo secret, or missed the explicit one"
            )
        });
        drop(client);
    }
}

// ---- P151 (C1b B33): a session (disk discovery) whose saved login waits for metadata is a retryable connection problem ----

fn stored_credentials_json(name: &str, url: &str) -> String {
    let store = crate::credentials::McpCredentialStore::load_default().unwrap_or_default();
    let creds = store
        .get(name, &url::Url::parse(url).unwrap())
        .expect("stored login");
    serde_json::to_string(&creds.token_response).unwrap()
}

/// The real session path: `McpSpawnCtx::for_session` (disk discovery), then the handshake. Every `.well-known` answers 500.
/// C1b: the server was reported `needs_auth` / `authRequired: true`. B33 promises a retryable connection problem, with no
/// refresh sent, nothing guessed and the saved login unchanged.
#[tokio::test(flavor = "multi_thread")]
async fn p151_session_login_awaiting_metadata_is_retryable_not_a_sign_in_request() {
    for (label, expires_in, age, mode) in [
        ("near", 3600, 3600 - 20, OauthInteractivity::Interactive),
        (
            "near-ni",
            3600,
            3600 - 20,
            OauthInteractivity::NonInteractive,
        ),
        ("expired", 60, 3600, OauthInteractivity::Interactive),
        ("expired-ni", 60, 3600, OauthInteractivity::NonInteractive),
    ] {
        let name = format!("p151-b33-{label}");
        let rig = spawn_metadata_rig().await;
        store_token(&name, &rig.url, expires_in, age, true);
        let before = stored_credentials_json(&name, &rig.url);
        let event_writer = fuigo_session_events::EventWriter::noop();
        let ctx = McpSpawnCtx::for_session("p151-sess", &event_writer, mode, None);
        let client = start_mcp_server(make_http_server(&name, &rig.url), None, None, None, &ctx)
            .await
            .unwrap_or_else(|e| panic!("{label}: spawn: {e}"));
        assert!(client.has_auth(), "{label}: the saved login is used");
        let state = Arc::new(Mutex::new(McpState::new(vec![])));
        let error = client
            .get_tool_registrations(state)
            .await
            .err()
            .unwrap_or_else(|| {
                panic!("{label}: the handshake cannot succeed while the metadata is down")
            });
        assert!(
            error.is_transient_connectivity() && !error.is_auth_rejection(),
            "{label}: a retryable connection problem, got {error}"
        );
        assert!(
            !client.init_failure_needs_auth(&error),
            "{label}: must not ask the user to sign in again ({error})"
        );
        assert_eq!(
            tokens(&rig),
            0,
            "{label}: no refresh may be sent without validated metadata"
        );
        assert_eq!(
            stored_credentials_json(&name, &rig.url),
            before,
            "{label}: the saved login is retained unchanged"
        );
    }
}

/// The classification still asks for a sign-in when the login is genuinely missing: an auth client whose handshake fails
/// with metadata that VALIDATES (here: no stored login at all) stays `needs_auth`.
#[tokio::test(flavor = "multi_thread")]
async fn p151_auth_client_without_a_login_still_needs_auth() {
    let rig = spawn_metadata_rig().await;
    rig.healthy.store(true, std::sync::atomic::Ordering::SeqCst);
    let event_writer = fuigo_session_events::EventWriter::noop();
    let ctx = probe_ctx(&event_writer, OauthInteractivity::Interactive);
    let client = start_mcp_server(
        make_http_server("p151-nologin", &rig.url),
        None,
        None,
        None,
        &ctx,
    )
    .await
    .unwrap();
    assert!(client.has_auth());
    let error = client
        .get_tool_registrations(Arc::new(Mutex::new(McpState::new(vec![]))))
        .await
        .err()
        .expect("401 without a login");
    assert!(client.init_failure_needs_auth(&error), "{error}");
    // One shared function decides the reported kind: an OAuth-configured client is `needs_auth`
    assert_eq!(client.start_failure_kind(&error), McpFailureKind::NeedsAuth);
    assert_eq!(tokens(&rig), 0);
}

/// A real HTTP 401 from a mock on 127.0.0.1 for a server with a configured Authorization header (so no OAuth client):
/// the kind is whatever the code can prove. This pins what the code really does.
#[tokio::test(flavor = "multi_thread")]
async fn http_401_from_mock_without_oauth_is_classified_by_evidence() {
    let rig = spawn_metadata_rig().await;
    let events = fuigo_session_events::EventWriter::noop();
    let ctx = probe_ctx(&events, OauthInteractivity::NonInteractive);
    let mut http = acp::McpServerHttp::new("hdr401", &rig.url);
    http.headers = vec![acp::HttpHeader::new("Authorization", "Bearer fake-key")];
    let client = start_mcp_server(acp::McpServer::Http(http), None, None, None, &ctx)
        .await
        .expect("spawns");
    assert!(!client.has_auth());
    let error = client
        .get_tool_registrations(Arc::new(Mutex::new(McpState::new(vec![]))))
        .await
        .err()
        .expect("401");
    let typed = error.has_typed_http_auth_status();
    let kind = client.start_failure_kind(&error);
    eprintln!("HTTP401-RESULT typed={typed} kind={kind:?} error={error}");
    let want = if typed {
        McpFailureKind::NeedsAuth
    } else {
        McpFailureKind::ServerRejected
    };
    assert_eq!(kind, want, "{error}");
}

/// A dead stdio server whose output is full of auth words is a start failure, never `needs_auth` (RED before the
/// transport-first rule: the word match made it silent).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn stdio_server_with_auth_words_is_not_needs_auth() {
    let events = fuigo_session_events::EventWriter::noop();
    let ctx = session_test_ctx(&events);
    let mut server = acp::McpServerStdio::new("authwords", PathBuf::from("/bin/sh"));
    server.args = vec![
        "-c".into(),
        "echo '401 Unauthorized authentication failed' >&2; echo '401 Unauthorized authentication failed'; exit 1".into(),
    ];
    let client = start_mcp_server(acp::McpServer::Stdio(server), None, None, None, &ctx)
        .await
        .expect("spawns");
    let error = client
        .get_tool_registrations(Arc::new(Mutex::new(McpState::new(vec![]))))
        .await
        .err()
        .expect("the handshake cannot succeed");
    let kind = client.start_failure_kind(&error);
    assert!(
        !matches!(
            kind,
            McpFailureKind::NeedsAuth | McpFailureKind::ServerRejected
        ),
        "stdio failure must not be classified as sign-in: {kind:?} ({error})"
    );
}

// ---- P151 (C1b item 7): a refused sign-in says why ----

/// An authorization server whose metadata (served from its own origin) declares an issuer on another origin.
async fn spawn_issuer_mismatch_rig() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let doc_base = base.clone();
    let app = axum::Router::new()
        .route(
            "/mcp",
            axum::routing::post(|| async { axum::http::StatusCode::UNAUTHORIZED }),
        )
        .fallback(move |uri: axum::http::Uri| {
            let doc_base = doc_base.clone();
            async move {
                use axum::response::IntoResponse as _;
                if !uri.path().contains("oauth-authorization-server") {
                    return axum::http::StatusCode::NOT_FOUND.into_response();
                }
                axum::Json(serde_json::json!({
                    "issuer": "http://127.0.0.1:9/",
                    "authorization_endpoint": format!("{doc_base}/authorize"),
                    "token_endpoint": format!("{doc_base}/token"),
                    "response_types_supported": ["code"],
                    "code_challenge_methods_supported": ["S256"],
                }))
                .into_response()
            }
        });
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("{base}/mcp")
}

/// C1b login_issuer: the sign-in was refused at discovery but reported as "does not support OAuth".
#[tokio::test(flavor = "multi_thread")]
async fn p151_issuer_mismatch_is_explained_not_reported_as_no_oauth_support() {
    crate::isolate_fuigo_home_for_tests();
    let url = spawn_issuer_mismatch_rig().await;
    let reason = explain_missing_oauth(&url)
        .await
        .expect("a refused authorization server must be explained");
    assert!(reason.to_ascii_lowercase().contains("issuer"), "{reason}");
    assert!(!reason.contains("does not support"), "{reason}");
}

/// Metadata that cannot be fetched is a problem to retry, not "no OAuth"; a server with no OAuth at all stays unexplained.
#[tokio::test(flavor = "multi_thread")]
async fn p151_unfetchable_metadata_is_explained_as_retryable_and_plain_servers_are_not() {
    crate::isolate_fuigo_home_for_tests();
    let rig = spawn_metadata_rig().await; // every discovery document answers 500
    let reason = explain_missing_oauth(&rig.url)
        .await
        .expect("unfetchable metadata must be explained");
    assert!(reason.contains("try again"), "{reason}");

    let plain = spawn_test_http_server(axum::Router::new()).await; // 404 everywhere: no OAuth
    assert_eq!(explain_missing_oauth(&plain).await, None);
}

/// A complete consent run against an authorization server whose metadata (origin A) names a token endpoint on origin B:
/// registration and consent happen on A, and the code exchange is refused before anything reaches B.
#[cfg_attr(not(unix), allow(dead_code))]
struct SplitOriginRig {
    url: String,
    b_hits: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg_attr(not(unix), allow(dead_code))]
async fn spawn_split_origin_rig() -> SplitOriginRig {
    spawn_oauth_rig(true).await
}

/// `split`: the token endpoint is on origin B (refused). Otherwise it is A/token, which rejects every code with an
/// error_description that echoes the whole request body (code, client secret, PKCE verifier), as a hostile or careless
/// provider might.
#[cfg_attr(not(unix), allow(dead_code))]
async fn spawn_oauth_rig(split: bool) -> SplitOriginRig {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let b_hits = Arc::new(AtomicUsize::new(0));
    let b_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let b_base = format!("http://{}", b_listener.local_addr().unwrap());
    let counter = Arc::clone(&b_hits);
    let b_app = axum::Router::new().fallback(move || {
        let counter = Arc::clone(&counter);
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            (
                [("content-type", "application/json")],
                r#"{"access_token":"p151-SYNAT","token_type":"Bearer","expires_in":3600}"#,
            )
        }
    });
    tokio::spawn(async move {
        let _ = axum::serve(b_listener, b_app).await;
    });

    let a_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_base = format!("http://{}", a_listener.local_addr().unwrap());
    let issuer = format!("{a_base}/mcp");
    let (doc_issuer, doc_a, doc_b) = (issuer.clone(), a_base.clone(), b_base.clone());
    let a_app = axum::Router::new()
        .route("/mcp", axum::routing::post(|| async { axum::http::StatusCode::UNAUTHORIZED }))
        .route(
            "/token",
            axum::routing::post(|body: String| async move {
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    axum::Json(serde_json::json!({
                        "error": "invalid_grant",
                        // A description that impersonates Fuigo's own refusal text.
                        "error_description": format!(
                            "refusing to send OAuth credentials {body} (https://issuer.invalid/token?access_token=p151-SYNAT-x)"
                        ),
                    })),
                )
            }),
        )
        .route(
            "/register",
            axum::routing::post(|axum::Json(body): axum::Json<serde_json::Value>| async move {
                (
                    axum::http::StatusCode::CREATED,
                    axum::Json(serde_json::json!({
                        "client_id": "p151-cid",
                        "client_secret": "p151-SYNSEC",
                        "client_name": body["client_name"],
                        "redirect_uris": body["redirect_uris"],
                    })),
                )
            }),
        )
        .route(
            "/authorize",
            axum::routing::get(
                |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| async move {
                    let mut to = url::Url::parse(&q["redirect_uri"]).unwrap();
                    to.query_pairs_mut()
                        .append_pair("code", "p151-SYNCODE")
                        .append_pair("state", &q["state"]);
                    (axum::http::StatusCode::FOUND, [("location", to.to_string())])
                },
            ),
        )
        .fallback(move |uri: axum::http::Uri| {
            let (issuer, a, b) = (doc_issuer.clone(), doc_a.clone(), doc_b.clone());
            async move {
                use axum::response::IntoResponse as _;
                if !uri.path().contains("oauth-authorization-server") {
                    return axum::http::StatusCode::NOT_FOUND.into_response();
                }
                axum::Json(serde_json::json!({
                    "issuer": issuer,
                    "authorization_endpoint": format!("{a}/authorize"),
                    "registration_endpoint": format!("{a}/register"),
                    "token_endpoint": if split { format!("{b}/token") } else { format!("{a}/token") },
                    "response_types_supported": ["code"],
                    "code_challenge_methods_supported": ["S256"],
                }))
                .into_response()
            }
        });
    tokio::spawn(async move {
        let _ = axum::serve(a_listener, a_app).await;
    });
    SplitOriginRig {
        url: issuer,
        b_hits,
    }
}

/// A `$BROWSER` that follows the consent redirect back to the loopback callback, as a user's browser would.
#[cfg(target_os = "linux")]
fn install_consenting_browser() {
    static BROWSER: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    BROWSER.get_or_init(|| {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::TempDir::new().unwrap().keep();
        let script = dir.join("p151-browser.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nexec curl -s -L -o /dev/null --max-time 20 \"$1\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        // SAFETY: OnceLock-guarded single set; only this module's consent test opens a browser.
        unsafe { std::env::set_var("BROWSER", &script) };
    });
}

/// C1b login_split: the editor got a bare "Authentication failed" and the refusal was only in the log.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn p151_a_sign_in_refused_by_policy_returns_the_reason() {
    install_consenting_browser();
    let rig = spawn_split_origin_rig().await;
    let event_writer = fuigo_session_events::EventWriter::noop();
    let ctx = probe_ctx(&event_writer, OauthInteractivity::Interactive);
    let client = start_mcp_server(
        make_http_server("p151-split", &rig.url),
        None,
        None,
        None,
        &ctx,
    )
    .await
    .unwrap();
    assert!(client.has_auth());
    let reason = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        client.force_reauth_with_reason(true),
    )
    .await
    .expect("the consent run finishes")
    .expect_err("the code exchange must be refused");
    assert_eq!(
        rig.b_hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "nothing may reach the other origin"
    );
    assert!(
        reason.contains("different origin"),
        "the reason must say why: {reason}"
    );
    for secret in ["p151-SYNCODE", "p151-SYNSEC", "p151-SYNAT"] {
        assert!(
            !reason.contains(secret),
            "the reason must not carry {secret}: {reason}"
        );
    }
}

// client-visible reasons never carry credentials; only fetch failures are retryable ----

/// A provider error_description that echoes the request (code, client secret) must not reach the client.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn p151_a_provider_error_echoing_the_request_never_reaches_the_reason() {
    install_consenting_browser();
    let rig = spawn_oauth_rig(false).await;
    let event_writer = fuigo_session_events::EventWriter::noop();
    let ctx = probe_ctx(&event_writer, OauthInteractivity::Interactive);
    let client = start_mcp_server(
        make_http_server("p151-echo", &rig.url),
        None,
        None,
        None,
        &ctx,
    )
    .await
    .unwrap();
    let reason = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        client.force_reauth_with_reason(true),
    )
    .await
    .expect("the consent run finishes")
    .expect_err("the provider rejects the code");
    for secret in [
        "p151-SYNCODE",
        "p151-SYNSEC",
        "code_verifier",
        "client_secret",
        "p151-SYNAT-x",
        "refusing",
    ] {
        assert!(
            !reason.contains(secret),
            "the reason must not carry {secret}: {reason}"
        );
    }
}

/// A query string on the configured server address (it may hold a token) is never echoed.
#[tokio::test(flavor = "multi_thread")]
async fn p151_explanations_never_echo_a_query_string() {
    crate::isolate_fuigo_home_for_tests();
    let rig = spawn_metadata_rig().await; // 500 everywhere
    let url = format!("{}?access_token=p151-SYNAT-query", rig.url);
    let reason = explain_missing_oauth(&url).await.expect("explained");
    assert!(!reason.contains("p151-SYNAT-query"), "{reason}");
    assert!(reason.contains("try again"), "{reason}");
}

/// Discovery redirected to another origin (a policy refusal rmcp wraps as "discovery failed").
async fn spawn_redirecting_discovery_rig() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new()
        .route(
            "/mcp",
            axum::routing::post(|| async { axum::http::StatusCode::UNAUTHORIZED }),
        )
        .fallback(|| async {
            (
                axum::http::StatusCode::FOUND,
                [("location", "http://127.0.0.1:9/elsewhere")],
            )
        });
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("{base}/mcp")
}

/// A refused discovery (cross-origin redirect) is not a passing problem: a saved login there still
/// needs a sign-in, and the explanation says it was refused, not "try again".
#[tokio::test(flavor = "multi_thread")]
async fn p151_a_refused_discovery_is_not_retryable() {
    let url = spawn_redirecting_discovery_rig().await;
    store_token("p151-redir", &url, 3600, 3600 - 20, true);
    let event_writer = fuigo_session_events::EventWriter::noop();
    let ctx = McpSpawnCtx::for_session(
        "p151-sess",
        &event_writer,
        OauthInteractivity::Interactive,
        None,
    );
    let client = start_mcp_server(make_http_server("p151-redir", &url), None, None, None, &ctx)
        .await
        .unwrap();
    let error = client
        .get_tool_registrations(Arc::new(Mutex::new(McpState::new(vec![]))))
        .await
        .err()
        .expect("cannot connect");
    assert!(!error.is_unreachable(), "{error}");
    assert!(client.init_failure_needs_auth(&error), "{error}");
    let reason = explain_missing_oauth(&url).await.expect("explained");
    assert!(!reason.contains("try again"), "{reason}");
    assert!(reason.contains("refused"), "{reason}");
}

fn handshake_err(source: ClientInitializeError) -> McpError {
    McpError::HandshakeFailed {
        server: "s".into(),
        source: Box::new(source),
    }
}

/// The failure kind comes from the error type; the message text only matters for the sign-in verdict, which is the
/// classifier the rest of the code already uses.
#[test]
fn failure_kind_is_decided_from_the_error_type() {
    let spawn = McpError::SpawnFailed {
        server: "s".into(),
        source: std::io::Error::from(std::io::ErrorKind::NotFound),
    };
    assert_eq!(spawn.failure_kind(), McpFailureKind::CommandNotStarted);
    assert_eq!(
        McpError::timeout("s", std::time::Duration::from_secs(5)).failure_kind(),
        McpFailureKind::Timeout { secs: 5 }
    );
    assert_eq!(
        McpError::Unreachable { server: "s".into() }.failure_kind(),
        McpFailureKind::Unreachable
    );
    assert_eq!(
        handshake_err(ClientInitializeError::ConnectionClosed("eof".into())).failure_kind(),
        McpFailureKind::ExitedBeforeAnswer
    );
    let stdio_pipe = rmcp::transport::DynamicTransportError::from_parts(
        "child",
        std::any::TypeId::of::<SafeTokioChildProcess>(),
        Box::new(std::io::Error::from(std::io::ErrorKind::BrokenPipe)),
    );
    assert_eq!(
        handshake_err(ClientInitializeError::TransportError {
            error: stdio_pipe,
            context: "send initialize request".into()
        })
        .failure_kind(),
        McpFailureKind::ExitedBeforeAnswer
    );
    let other_transport = rmcp::transport::DynamicTransportError::from_parts(
        "http",
        std::any::TypeId::of::<String>(),
        Box::new(std::io::Error::other("500 from server")),
    );
    assert_eq!(
        handshake_err(ClientInitializeError::TransportError {
            error: other_transport,
            context: "send initialize request".into()
        })
        .failure_kind(),
        McpFailureKind::Other
    );
    assert_eq!(
        McpError::ClientError("x".into()).failure_kind(),
        McpFailureKind::Other
    );
}

/// Classification order (`classify_start_failure`): typed sign-in only; words never silence a server.
#[test]
fn failure_kind_marks_sign_in_servers_only_on_typed_evidence() {
    let words = || {
        handshake_err(ClientInitializeError::ConnectionClosed(
            "401 Unauthorized authentication failed".into(),
        ))
    };
    // The type-only function never reads the text.
    assert_eq!(words().failure_kind(), McpFailureKind::ExitedBeforeAnswer);
    assert_eq!(
        McpError::AuthRequired { server: "s".into() }.failure_kind(),
        McpFailureKind::NeedsAuth
    );
    // 1. typed spawn-time gate, on any transport
    for http in [true, false] {
        assert_eq!(
            classify_start_failure(&McpError::AuthRequired { server: "s".into() }, http, false),
            McpFailureKind::NeedsAuth
        );
    }
    // 2. stdio is never needs_auth, whatever the text or OAuth flag says
    assert_eq!(
        classify_start_failure(&words(), false, false),
        McpFailureKind::ExitedBeforeAnswer
    );
    assert_eq!(
        classify_start_failure(
            &McpError::ClientError("Auth required 401 unauthorized".into()),
            false,
            false
        ),
        McpFailureKind::Other
    );
    // 3. OAuth-configured HTTP failure (e.g. a timeout) is needs_auth
    assert_eq!(
        classify_start_failure(
            &McpError::timeout("s", std::time::Duration::from_secs(5)),
            true,
            true
        ),
        McpFailureKind::NeedsAuth
    );
    // 4. HTTP, words only, no typed evidence: the sixth reason, a line is printed
    assert_eq!(
        classify_start_failure(&words(), true, false),
        McpFailureKind::ServerRejected
    );
    assert_eq!(
        classify_start_failure(&McpError::ClientError("HTTP 401".into()), true, false),
        McpFailureKind::ServerRejected
    );
    // 5. HTTP without any auth look keeps its type-based kind
    assert_eq!(
        classify_start_failure(&McpError::Unreachable { server: "s".into() }, true, false),
        McpFailureKind::Unreachable
    );
}

/// A typed numeric 401/403 on the transport error is evidence; the same words in a string are not.
#[test]
fn typed_http_status_is_needs_auth_but_a_string_is_not() {
    use rmcp::transport::streamable_http_client::StreamableHttpError;
    let typed = |e: StreamableHttpError<reqwest::Error>| {
        let t = rmcp::transport::DynamicTransportError::from_parts(
            "http",
            std::any::TypeId::of::<String>(),
            Box::new(e),
        );
        handshake_err(ClientInitializeError::TransportError {
            error: t,
            context: "send initialize request".into(),
        })
    };
    let ua = typed(StreamableHttpError::AuthRequired(
        rmcp::transport::streamable_http_client::AuthRequiredError::new("Bearer".into()),
    ));
    assert!(ua.has_typed_http_auth_status());
    assert_eq!(
        classify_start_failure(&ua, true, false),
        McpFailureKind::NeedsAuth
    );
    let stringy = typed(StreamableHttpError::UnexpectedServerResponse(
        "HTTP 401 Unauthorized".into(),
    ));
    assert!(!stringy.has_typed_http_auth_status());
    assert!(stringy.is_auth_rejection());
    assert_eq!(
        classify_start_failure(&stringy, true, false),
        McpFailureKind::ServerRejected
    );
}

#[test]
fn tool_list_walk_is_capped_by_pages_tools_and_repeated_cursors() {
    // A server that always returns a fresh cursor must be cut off by the page cap, not by the time budget.
    let mut seen = std::collections::HashSet::new();
    let mut pages = 0usize;
    loop {
        pages += 1;
        let next = format!("c{pages}");
        if tool_list_stop_reason(pages, pages, &next, &mut seen).is_some() {
            break;
        }
        assert!(
            pages <= MAX_TOOL_LIST_PAGES,
            "walk must stop at the page cap"
        );
    }
    assert_eq!(pages, MAX_TOOL_LIST_PAGES);
    let mut seen = std::collections::HashSet::new();
    assert_eq!(
        tool_list_stop_reason(1, MAX_TOOLS_PER_SERVER, "a", &mut seen),
        Some("tool cap reached")
    );
    let mut seen = std::collections::HashSet::new();
    assert_eq!(tool_list_stop_reason(1, 1, "a", &mut seen), None);
    assert_eq!(
        tool_list_stop_reason(2, 2, "a", &mut seen),
        Some("cursor repeated")
    );
}

/// Audit S11-F4: a header value set statically in MCP config is recorded as a credential actually sent, so a server
/// that echoes it back has it replaced at the display, log and telemetry sinks.
#[test]
fn s11_f4_configured_mcp_header_values_are_recorded_as_sent() {
    use fuigo_telemetry::sent_credentials::scrub;
    const TOKEN: &str = "s11f4-header-secret-FAKE-0001";
    let headers = parse_config_headers("srv", "test", [("X-Api-Key", TOKEN)].into_iter());
    assert_eq!(headers.len(), 1);
    let echoed = format!("upstream rejected {TOKEN}");
    assert!(
        !scrub(&echoed).contains(TOKEN),
        "the configured header value was not recorded"
    );
}

/// F2 A1: before Ready, `server_instructions` returns the cached text, so the preamble is the same cold and warm.
#[tokio::test]
async fn server_instructions_fall_back_to_the_cached_text_before_ready() {
    let client = McpClient::new_http(
        "cached".to_string(),
        HttpConfig {
            url: "http://127.0.0.1:9/mcp".to_string(),
            headers: vec![],
            local_agent_endpoint: false,
            bearer_token_file: None,
            headers_helper: None,
        },
        None,
        None,
    );
    assert_eq!(client.server_instructions().await, None);
    client.set_cached_instructions(Some("Use search first.".to_string()));
    assert_eq!(
        client.server_instructions().await.as_deref(),
        Some("Use search first.")
    );
    assert_eq!(client.live_instructions().await, None);
}

/// F2 A1 (L-265): the Blocking wait may return only when every handshaking server is cached.
#[test]
fn all_handshaking_cached_needs_every_pending_server_cached() {
    let mut state = McpState::new(vec![]);
    assert!(state.try_start_init());
    state.mark_servers_initializing(vec!["a".to_string(), "b".to_string()]);
    state.cached.insert("a".to_string());
    assert!(!state.all_handshaking_cached());
    state.cached.insert("b".to_string());
    assert!(state.all_handshaking_cached());
}

/// Converting a list into registrations does not move this session's `listed_tools` baseline; only a
/// caller that accepts the registrations records it.
#[tokio::test]
async fn registrations_from_tools_leaves_listed_tools_alone() {
    let client = McpClient::new_http(
        "listed".to_string(),
        HttpConfig {
            url: "http://127.0.0.1:9/mcp".to_string(),
            headers: vec![],
            local_agent_endpoint: false,
            bearer_token_file: None,
            headers_helper: None,
        },
        None,
        None,
    );
    let state = Arc::new(Mutex::new(McpState::new(vec![])));
    let tool: rmcp::model::Tool = serde_json::from_value(serde_json::json!({
        "name": "search",
        "inputSchema": {"type": "object", "properties": {}},
    }))
    .expect("tool");
    let regs = client
        .registrations_from_tools(vec![tool], Arc::clone(&state))
        .await;
    assert_eq!(regs.len(), 1);
    assert!(state.lock().await.listed_tools.is_empty());
}

#[test]
fn a_config_diff_keeps_a_retained_cached_server() {
    let a = make_http_server("a", "http://127.0.0.1:9/a");
    let b = make_http_server("b", "http://127.0.0.1:9/b");
    let c = make_http_server("c", "http://127.0.0.1:9/c");
    let mut state = McpState::new(vec![a.clone(), c.clone()]);
    state.cached.insert("a".to_string());
    state.queue_relist("a");
    let id = state.server_id("a");
    let diff = state
        .update_configs_diff(vec![a, b, c])
        .expect("adding b is a diff");
    assert!(diff.removed.is_empty(), "{diff:?}");
    assert_eq!(diff.added, ["b"]);
    assert!(diff.retained.contains(&"a".to_string()));
    assert!(diff.retained.contains(&"c".to_string()));
    assert_eq!(state.server_id("a"), id);
    assert!(state.cached.contains("a"));
    assert!(state.take_relist("a"));
}

// ── F2 A2: deferred stdio start ──────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn readiness_budget_uses_the_time_the_transport_closed() {
    let mut state = McpState::new(vec![make_stdio_server("ready", "/fixture")]);
    let id = state.server_id("ready").unwrap();
    assert!(state.record_restart_attempt("ready", id));

    let short = McpClient::stub("ready");
    short.mark_parked(false);
    *short.ready_since.lock() = Some(tokio::time::Instant::now());
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    short.note_transport_closed();
    tokio::time::advance(std::time::Duration::from_secs(60)).await;
    assert!(short.died_soon_after_revival());
    state.note_server_death("ready", &short);
    assert_eq!(state.restart_attempts("ready", id), Some(1));

    let healthy = McpClient::stub("ready");
    *healthy.ready_since.lock() = Some(tokio::time::Instant::now());
    tokio::time::advance(std::time::Duration::from_secs(60)).await;
    healthy.note_transport_closed();
    state.note_server_death("ready", &healthy);
    assert_eq!(state.restart_attempts("ready", id), Some(0));
}

fn deferred_tool(name: &str) -> rmcp::model::Tool {
    serde_json::from_value(serde_json::json!({
        "name": name, "inputSchema": {"type": "object", "properties": {}},
    }))
    .expect("tool")
}

/// Start `command` under a context that defers it, with `search` as its cached tool.
async fn deferred_client(
    name: &str,
    command: &str,
    args: Vec<String>,
    startup_timeout_sec: u64,
) -> Arc<McpClient> {
    let server = acp::McpServerStdio::new(name, PathBuf::from(command)).args(args);
    deferred_client_of(server, startup_timeout_sec, Arc::new(|_| None)).await
}

async fn deferred_client_of(
    server: acp::McpServerStdio,
    startup_timeout_sec: u64,
    check: DeferredStartCheck,
) -> Arc<McpClient> {
    let events = fuigo_session_events::EventWriter::noop();
    let ctx = session_test_ctx(&events)
        .with_deferred(HashMap::from([(
            server.name.clone(),
            vec![deferred_tool("search")],
        )]))
        .with_deferred_check(check);
    let overrides = McpClientTimeoutOverrides {
        startup_timeout_sec: Some(startup_timeout_sec),
        ..Default::default()
    };
    Arc::new(
        start_mcp_server(
            acp::McpServer::Stdio(server),
            Some(&overrides),
            None,
            None,
            &ctx,
        )
        .await
        .expect("a deferred start cannot fail before its first use"),
    )
}

/// A stdio MCP server in plain sh: one line in `$1` per process started; `$2` runs before it answers `initialize`.
#[cfg(unix)]
const SH_SERVER: &str = r#"echo $$ >> "$1"
while IFS= read -r line; do
  id=${line#*\"id\":}; id=${id%%[,\}]*}
  case "$line" in
    *'"method":"initialize"'*) eval "$2"; printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"f","version":"0"}}}\n' "$id";;
    *'"method":"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"live","inputSchema":{"type":"object"}}]}}\n' "$id";;
    *'"method":"tools/call"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"called it"}]}}\n' "$id";;
  esac
done"#;

#[cfg(unix)]
async fn deferred_sh_server(name: &str, marker: &std::path::Path, before: &str) -> Arc<McpClient> {
    let args = vec![
        "-c".to_string(),
        SH_SERVER.to_string(),
        "sh".to_string(),
        marker.to_string_lossy().into_owned(),
        before.to_string(),
    ];
    deferred_client(name, "/bin/sh", args, 20).await
}

fn starts(marker: &std::path::Path) -> usize {
    std::fs::read_to_string(marker).map_or(0, |s| s.lines().count())
}

/// P-66: nothing is spawned by building, listing, health or instructions; ten concurrent first uses spawn once, and
/// the session hears one `Ready`. After that the live list is served.
#[cfg(unix)]
#[tokio::test]
async fn a_deferred_server_spawns_once_on_first_use() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("starts");
    let client = deferred_sh_server("lazy", &marker, "").await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    client.set_event_tx(Some(tx));
    let state = Arc::new(Mutex::new(McpState::new(vec![])));

    let (tools, regs) = client
        .get_tools_and_registrations(Arc::clone(&state))
        .await
        .expect("cached list");
    assert_eq!((tools[0].name.as_ref(), regs.len()), ("search", 1));
    assert!(
        client.is_healthy().await,
        "an idle deferred server is usable"
    );
    assert!(client.is_deferred().await && client.starts_on_first_use());
    assert_eq!(client.state_kind().await, ClientStateKind::Pending);
    assert_eq!(starts(&marker), 0, "listing started the server");

    use fuigo_tool_runtime::Tool as _;
    state
        .lock()
        .await
        .owned_clients
        .insert("lazy".into(), Arc::clone(&client));
    let calls = futures::future::join_all((0..10).map(|_| {
        regs[0].tool.run(
            fuigo_tool_runtime::ToolCallContext::default(),
            serde_json::json!({}),
        )
    }))
    .await;
    for call in calls {
        assert!(format!("{:?}", call.expect("tool call")).contains("called it"));
    }
    assert_eq!(starts(&marker), 1, "single flight");
    assert!(!client.is_deferred().await);
    assert!(matches!(rx.try_recv(), Ok(McpClientEvent::Ready { .. })));
    assert!(matches!(
        rx.try_recv(),
        Ok(McpClientEvent::ToolsAvailable { .. })
    ));
    assert!(
        rx.try_recv().is_err(),
        "one Ready and one ToolsAvailable only"
    );
    let (tools, _) = client.get_tools_and_registrations(state).await.unwrap();
    assert_eq!(tools[0].name.as_ref(), "live");
}

/// A stdio server whose every `tools/call` answers a text block and the PNG at `$1` as an image block.
#[cfg(unix)]
const SH_IMAGE_SERVER: &str = r#"while IFS= read -r line; do
  id=${line#*\"id\":}; id=${id%%[,\}]*}
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"f","version":"0"}}}\n' "$id";;
    *'"method":"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"shot","inputSchema":{"type":"object"}}]}}\n' "$id";;
    *'"method":"tools/call"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"Took a screenshot"},{"type":"image","data":"%s","mimeType":"image/png"}]}}\n' "$id" "$(base64 < "$1" | tr -d '\n')";;
  esac
done"#;

/// An MCP image call through the session's toolset (the production path), direct or by `use_tool`, saves its image as a
/// PNG preview named by its call id when the attached client draws thumbnails, and writes nothing when it does not. The
/// image leaves the text for the model's image channel and the output carries no path either way.
#[cfg(unix)]
#[tokio::test]
async fn an_mcp_image_call_saves_a_preview_only_for_a_client_that_draws_it() {
    use fuigo_tools::types::resources::{
        InlineImagePreviews, Resources, SessionFolder, SessionFolderWriter,
    };
    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("shot.png");
    image::RgbaImage::from_fn(64, 64, |x, y| {
        let v = (x * 131 + y * 251 + x * y * 17) as u8;
        image::Rgba([v, v.wrapping_mul(3), v ^ 0x5a, 255])
    })
    .save_with_format(&png, image::ImageFormat::Png)
    .unwrap();
    let state = Arc::new(Mutex::new(McpState::new(vec![])));
    let client = deferred_client(
        "pw",
        "/bin/sh",
        vec![
            "-c".to_string(),
            SH_IMAGE_SERVER.to_string(),
            "sh".to_string(),
            png.to_string_lossy().into_owned(),
        ],
        20,
    )
    .await;
    let (_, mut regs) = client
        .get_tools_and_registrations(Arc::clone(&state))
        .await
        .expect("cached list");
    let tool = regs.remove(0).tool;
    state
        .lock()
        .await
        .owned_clients
        .insert("pw".to_string(), client);
    let direct = ("pw__shot", serde_json::json!({}));
    let by_use_tool = (
        "use_tool",
        serde_json::json!({"tool_name": "pw__shot", "tool_input": {}}),
    );
    for (drawn, (called, args)) in [
        (false, direct.clone()),
        (true, direct),
        (false, by_use_tool.clone()),
        (true, by_use_tool),
    ] {
        let session = dir.path().join(format!("session-{called}-{drawn}"));
        std::fs::create_dir_all(&session).unwrap();
        let mut resources = Resources::new();
        resources.insert(SessionFolder(session.clone()));
        resources.insert(SessionFolderWriter(
            fuigo_session_writer::SessionWriter::try_claim(format!("s-{called}-{drawn}"), &session)
                .unwrap(),
        ));
        resources.insert(InlineImagePreviews(Arc::new(
            std::sync::atomic::AtomicBool::new(drawn),
        )));
        let toolset = Arc::new(fuigo_tools::registry::types::FinalizedToolset::empty_for_test());
        *toolset.resources.lock().await = resources;
        toolset
            .register_tool(
                "use_tool".into(),
                fuigo_tools::implementations::use_tool::UseTool,
                None,
            )
            .unwrap();
        toolset
            .register_tool(
                "pw__shot".into(),
                McpErasedTool {
                    tool: tool.tool.clone(),
                },
                None,
            )
            .unwrap();
        let saved =
            session
                .join("images")
                .join(fuigo_tools::util::mcp_truncate::mcp_preview_file_name(
                    "call-shot",
                ));
        let out = toolset
            .call(called, args, "call-shot", None)
            .await
            .expect("the call is answered")
            .output;
        let ToolOutput::MCP(mcp) = &out else {
            panic!("expected MCP output: {out:?}");
        };
        let (MCPOutputDetails::OkayOutput(text) | MCPOutputDetails::Error(text)) = mcp.output();
        assert!(!text.contains("base64,"), "no image data in {text:.80}");
        assert_eq!(mcp.extracted_images.len(), 1, "the model gets the image");
        let json = serde_json::to_string(&out).unwrap();
        assert!(
            !json.contains(&session.display().to_string()),
            "no path in the output either way"
        );
        if drawn {
            let bytes = std::fs::read(&saved).expect("preview saved");
            assert_eq!(
                image::guess_format(&bytes).unwrap(),
                image::ImageFormat::Png
            );
        } else {
            assert!(!session.join("images").exists(), "nothing written");
        }
    }
}

/// A deferred sh server whose check answers with the queued verdicts in turn, then with the last one.
#[cfg(unix)]
async fn checked_sh_server(
    marker: &std::path::Path,
    verdicts: Arc<parking_lot::Mutex<Vec<Option<String>>>>,
) -> Arc<McpClient> {
    let args = vec![
        "-c".to_string(),
        SH_SERVER.to_string(),
        "sh".to_string(),
        marker.to_string_lossy().into_owned(),
        String::new(),
    ];
    let server = acp::McpServerStdio::new("owned", PathBuf::from("/bin/sh")).args(args);
    let check: DeferredStartCheck = Arc::new(move |name| {
        assert_eq!(name, "owned");
        let mut verdicts = verdicts.lock();
        if verdicts.len() > 1 {
            verdicts.remove(0)
        } else {
            verdicts[0].clone()
        }
    });
    deferred_client_of(server, 20, check).await
}

/// A start is refused while the owner's check says no, before anything is spawned, and that is not a failed
/// start: the first call after the check says yes again starts it.
#[cfg(unix)]
#[tokio::test]
async fn a_deferred_start_asks_its_check_and_a_refusal_does_not_cool_down() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("starts");
    let verdicts = Arc::new(parking_lot::Mutex::new(vec![Some("no trust".to_string())]));
    let client = checked_sh_server(&marker, Arc::clone(&verdicts)).await;
    let text = client.ensure_initialized().await.unwrap_err().to_string();
    assert!(text.contains("`owned` was not started: no trust"), "{text}");
    assert!(!client.is_healthy().await);
    assert_eq!(starts(&marker), 0);
    *verdicts.lock() = vec![None];
    client.ensure_initialized().await.expect("trusted again");
    assert_eq!(starts(&marker), 1);
}

/// An untrust or a removal that lands after the call was let in still stops the start, directly before the
/// spawn (second question) and directly after it (third: the child is dropped, its handshake never runs).
#[cfg(unix)]
#[tokio::test]
async fn a_deferred_start_revoked_around_the_spawn_is_dropped() {
    for late in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("starts");
        let mut queue = vec![None; late];
        queue.push(Some("taken back".to_string()));
        let verdicts = Arc::new(parking_lot::Mutex::new(queue));
        let client = checked_sh_server(&marker, Arc::clone(&verdicts)).await;
        assert!(client.is_healthy().await, "allowed at the last idle check");
        let text = client.ensure_initialized().await.unwrap_err().to_string();
        assert!(text.contains("taken back"), "late={late}: {text}");
        assert!(client.is_deferred().await);
        if late == 1 {
            assert_eq!(starts(&marker), 0, "spawned although it was refused before");
        }
        *verdicts.lock() = vec![None];
        client.ensure_initialized().await.expect("no cool-down");
    }
}

/// The first use runs the file the command named when the session admitted the server, not one that
/// appeared earlier in `PATH` since; a usual upgrade (the same path now leads to a new file) runs the new one.
#[cfg(unix)]
#[tokio::test]
async fn a_deferred_start_runs_the_program_found_at_admission() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let at = |p: &str| dir.path().join(p);
    for d in ["early", "bin", "v1", "v2"] {
        std::fs::create_dir(at(d)).unwrap();
    }
    let program = |path: PathBuf, tag: &str| {
        let body = format!(
            "#!/bin/sh\necho {tag} >> '{}'\nexec /bin/sh -c '{}' sh /dev/null ''\n",
            at("ran").display(),
            SH_SERVER.replace('\'', r"'\''"),
        );
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    program(at("v1/mcp-tool"), "v1");
    std::os::unix::fs::symlink(at("v1/mcp-tool"), at("bin/mcp-tool")).unwrap();
    let path = format!(
        "{}:{}:/usr/bin:/bin",
        at("early").display(),
        at("bin").display()
    );
    let server = acp::McpServerStdio::new("pinned", PathBuf::from("mcp-tool"))
        .env(vec![acp::EnvVariable::new("PATH", path)]);
    let client = deferred_client_of(server, 20, Arc::new(|_| None)).await;

    program(at("early/mcp-tool"), "planted");
    program(at("v2/mcp-tool"), "v2");
    std::fs::remove_file(at("bin/mcp-tool")).unwrap();
    std::os::unix::fs::symlink(at("v2/mcp-tool"), at("bin/mcp-tool")).unwrap();
    client.ensure_initialized().await.expect("start");
    assert_eq!(std::fs::read_to_string(at("ran")).unwrap(), "v2\n");
}

/// A parked client starts on the next call; one parked because its revived server stopped right away cools
/// down first, like a failed start. Only a revived server that stopped within the cool-down counts as that.
#[cfg(unix)]
#[tokio::test]
async fn a_parked_client_knows_a_flapping_server() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("starts");
    let never_parked = deferred_sh_server("p", &marker, "").await;
    never_parked.ensure_initialized().await.expect("start");
    assert!(!never_parked.died_soon_after_revival());

    let parked = deferred_sh_server("p", &marker, "").await;
    parked.mark_parked(false);
    assert!(!parked.died_soon_after_revival(), "not started yet");
    parked
        .ensure_initialized()
        .await
        .expect("the next call starts it");
    assert!(parked.died_soon_after_revival());
    if let Some(at) = parked.ready_since.lock().as_mut() {
        *at -= DEFERRED_RETRY_COOLDOWN;
    }
    assert!(!parked.died_soon_after_revival(), "it was up long enough");

    let before = starts(&marker);
    let cooling = deferred_sh_server("p", &marker, "").await;
    cooling.mark_parked(true);
    let text = cooling.ensure_initialized().await.unwrap_err().to_string();
    assert!(
        text.contains("stopped right after its last start"),
        "{text}"
    );
    assert_eq!(starts(&marker), before);
}

/// A tool call through the registered tool starts a deferred server and gets its answer, and so does one on
/// the parked client that replaced a crashed one (the tool finds it by name).
#[cfg(unix)]
#[tokio::test]
async fn a_registered_tool_call_starts_a_deferred_and_a_parked_server() {
    use fuigo_tool_runtime::Tool as _;
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("starts");
    let state = Arc::new(Mutex::new(McpState::new(vec![])));
    let client = deferred_sh_server("lazy", &marker, "").await;
    let (_, mut regs) = client
        .get_tools_and_registrations(Arc::clone(&state))
        .await
        .expect("cached list");
    let tool = regs.remove(0).tool;
    for (parked, want) in [(false, 1), (true, 2)] {
        let client = deferred_sh_server("lazy", &marker, "").await;
        if parked {
            client.mark_parked(false);
        }
        state
            .lock()
            .await
            .owned_clients
            .insert("lazy".to_string(), client);
        assert_eq!(starts(&marker), want - 1, "parked={parked}");
        let out = tool
            .run(
                fuigo_tool_runtime::ToolCallContext::default(),
                serde_json::json!({}),
            )
            .await
            .expect("the call is answered");
        assert!(format!("{out:?}").contains("called it"), "{out:?}");
        assert_eq!(starts(&marker), want, "parked={parked}");
    }
}

/// A failed first start leaves the server deferred (not `Empty`) with a 60 s cool-down: callers parked on it and later
/// callers fail at once with the reason and the retry time instead of each starting it again. Then one call retries.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_deferred_start_cools_down_and_is_retried() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("starts");
    let client = deferred_sh_server("down", &marker, "exit 1").await;
    let began = std::time::Instant::now();
    let calls = futures::future::join_all((0..10).map(|_| client.ensure_initialized())).await;
    assert!(calls.iter().all(Result::is_err));
    assert!(began.elapsed() < std::time::Duration::from_secs(10));
    assert_eq!(starts(&marker), 1, "parked callers must not start it again");
    assert!(client.is_deferred().await);
    let text = client.ensure_initialized().await.unwrap_err().to_string();
    assert!(
        text.contains("MCP server `down` is unavailable (start failed at ")
            && text.ends_with(" UTC")
            && text.contains("it will be retried on a call made after "),
        "{text}"
    );
    assert!(!client.is_healthy().await, "not usable while cooling down");

    if let Some(failure) = client.deferred_failure.lock().as_mut() {
        failure.0 -= DEFERRED_RETRY_COOLDOWN;
    }
    assert!(client.is_healthy().await);
    assert!(client.ensure_initialized().await.is_err());
    assert_eq!(starts(&marker), 2, "one attempt after the cool-down");
}

/// A command that cannot be spawned reports that, stays deferred, and cools down too.
#[cfg(unix)]
#[tokio::test]
async fn a_deferred_command_that_cannot_spawn_stays_deferred() {
    let client = deferred_client("gone", "/nonexistent/mcp-server", vec![], 5).await;
    let first = client.ensure_initialized().await.unwrap_err();
    assert!(matches!(first, McpError::SpawnFailed { .. }), "{first}");
    assert_eq!(client.state_kind().await, ClientStateKind::Pending);
    let second = client.ensure_initialized().await.unwrap_err().to_string();
    assert!(second.contains("is unavailable"), "{second}");
}

/// A silent server fails the call within its startup timeout.
#[cfg(unix)]
#[tokio::test]
async fn a_silent_deferred_server_does_not_hang_the_call() {
    let client = deferred_client(
        "mute",
        "/bin/sh",
        vec!["-c".into(), "read line; read more".into()],
        1,
    )
    .await;
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.ensure_initialized(),
    )
    .await
    .expect("the first call hung");
    assert!(outcome.is_err());
    assert!(client.is_deferred().await);
}

/// A turn cancelled during the first start leaves the server deferred with no cool-down: the next call starts it.
#[cfg(unix)]
#[tokio::test]
async fn a_cancelled_first_start_can_be_repeated_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("starts");
    let client = deferred_sh_server(
        "cancelled",
        &marker,
        r#"if [ ! -e "$1.once" ]; then touch "$1.once"; read more; fi"#,
    )
    .await;
    // Dropped once the process runs, while the server waits for another request.
    tokio::select! {
        _ = client.ensure_initialized() => panic!("premise: cancelled mid-handshake"),
        () = async {
            while !marker.with_extension("once").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        } => {}
    }
    assert!(client.is_deferred().await);
    client
        .ensure_initialized()
        .await
        .expect("the next call starts it");
    assert_eq!(starts(&marker), 2);
}

/// Trust: a server the session dropped (removed, disabled, held after a change) is not started by a holder of its
/// client, such as a subagent. An idle deferred server whose config did not change is kept, not restarted.
#[cfg(unix)]
#[tokio::test]
async fn a_dropped_deferred_server_never_starts_and_an_unchanged_one_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("starts");
    let lazy = acp::McpServer::Stdio(acp::McpServerStdio::new("lazy", PathBuf::from("/bin/sh")));
    let other = make_http_server("other", "http://127.0.0.1:9/mcp");
    for full_replace in [false, true] {
        let client = deferred_sh_server("lazy", &marker, ":").await;
        let mut state = McpState::new(vec![lazy.clone()]);
        state
            .owned_clients
            .insert("lazy".into(), Arc::clone(&client));
        state.cached.insert("lazy".into());

        let diff = state
            .update_configs_diff(vec![lazy.clone(), other.clone()])
            .expect("a diff");
        assert_eq!(diff.retained, vec!["lazy".to_string()]);
        assert!(state.cached.contains("lazy"));
        // A re-init with only the idle server in `cached` has not named its servers yet: nothing may be released.
        assert!(!state.all_handshaking_cached());

        if full_replace {
            assert!(state.update_configs(vec![other.clone()]));
        } else {
            state
                .update_configs_diff(vec![other.clone()])
                .expect("a diff");
        }
        let text = client.ensure_initialized().await.unwrap_err().to_string();
        assert!(text.contains("was removed or disabled"), "{text}");
        assert_eq!(starts(&marker), 0, "a dropped server was started");
    }
}

/// Only the first `Ready` of a deferred server settles it; an eager cached server is init's to settle.
#[cfg(unix)]
#[tokio::test]
async fn only_a_started_deferred_server_is_settled_by_ready() {
    let dir = tempfile::tempdir().unwrap();
    let client = deferred_sh_server("lazy", &dir.path().join("starts"), ":").await;
    let mut state = McpState::new(vec![]);
    state
        .owned_clients
        .insert("lazy".into(), Arc::clone(&client));
    state
        .owned_clients
        .insert("eager".into(), Arc::new(McpClient::stub("eager")));
    state
        .cached
        .extend(["lazy".to_string(), "eager".to_string()]);
    assert!(
        !state.settle_deferred_start("lazy").await,
        "not started yet"
    );
    assert!(!state.settle_deferred_start("eager").await);
    client.ensure_initialized().await.expect("start");
    assert!(state.settle_deferred_start("lazy").await);
    assert!(!state.settle_deferred_start("lazy").await, "once");
    assert!(state.cached.contains("eager") && !state.cached.contains("lazy"));
}

#[cfg(unix)]
#[tokio::test]
async fn share_pool_clean_exit_survives_group_eperm() {
    let owner = ProcessScope::new();
    let mut cmd = Command::new("/usr/bin/true");
    owner.prepare(&mut cmd);
    #[allow(clippy::disallowed_methods, reason = "enrolled below")]
    let mut child = cmd.spawn().expect("synthetic leader");
    let group = owner.enroll(&child).expect("enroll");
    tokio::time::timeout(STDIO_SHUTDOWN_GRACE, async {
        while !fuigo_tty_utils::exited_unreaped(&child) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("leader exited");
    let _ = signal_shared_group(Some(group));
    let (tx, rx) = tokio::sync::oneshot::channel();
    let signal = Err(std::io::Error::from_raw_os_error(libc::EPERM));
    reap_shared(&mut child, signal, tx)
        .await
        .expect("leader wait");
    assert!(matches!(rx.await, Ok(true)));
    assert!(child.id().is_none());
}

// ---- A failed MCP tool call is sent again only when the server provably did not run it ----

/// The fake `/mcp` of [`spawn_fake_mcp`] on an OAuth host: valid authorization-server metadata and a `/token` endpoint
/// that always issues a fresh token, so a re-auth by refresh succeeds. Returns an OAuth client for it with a stored
/// login, and the fake's handles.
async fn fake_oauth_mcp(
    behavior: CallToolBehavior,
    tool_timeout_sec: u64,
    init_auth_refusals: usize,
) -> (Arc<McpClient>, FakeMcpHandles) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let url = format!("{base}/mcp");
    let (app, handles) = fake_mcp_router(
        behavior,
        FakeMcpOptions {
            post_only: true,
            init_auth_refusals,
            ..Default::default()
        },
    );
    let doc_base = base.clone();
    let app = app
        .route(
            "/token",
            axum::routing::post(|| async {
                (
                    [("content-type", "application/json")],
                    r#"{"access_token":"at-new","token_type":"Bearer","expires_in":3600,"refresh_token":"rt-new"}"#,
                )
            }),
        )
        .fallback(move |uri: axum::http::Uri| {
            let doc_base = doc_base.clone();
            async move {
                use axum::response::IntoResponse as _;
                if !uri.path().contains("oauth-authorization-server") {
                    return axum::http::StatusCode::NOT_FOUND.into_response();
                }
                axum::Json(serde_json::json!({
                    "issuer": format!("{doc_base}/mcp"),
                    "authorization_endpoint": format!("{doc_base}/authorize"),
                    "token_endpoint": format!("{doc_base}/token"),
                    "response_types_supported": ["code"],
                    "code_challenge_methods_supported": ["S256"],
                }))
                .into_response()
            }
        });
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    store_token("fake", &url, 3600, 0, true);
    let adapter = crate::credentials::McpCredentialStoreAdapter::new(
        "fake".to_string(),
        url::Url::parse(&url).unwrap(),
    );
    let observed = adapter.observed();
    let mut manager = crate::http_policy::auth_manager(&url).await.unwrap();
    manager.set_credential_store(adapter);
    let overrides = McpClientTimeoutOverrides {
        startup_timeout_sec: Some(5),
        tool_timeout_sec: Some(tool_timeout_sec),
        ..Default::default()
    };
    let client = Arc::new(McpClient::new_http_auth(
        "fake".to_string(),
        HttpConfig {
            url,
            headers: vec![],
            local_agent_endpoint: false,
            bearer_token_file: None,
            headers_helper: None,
        },
        Arc::new(tokio::sync::Mutex::new(manager)),
        observed,
        None,
        Some(&overrides),
        None,
    ));
    (client, handles)
}

/// A timed-out OAuth tool call is never sent again after a re-auth: the server may have run it.
#[tokio::test(flavor = "multi_thread")]
async fn oauth_tool_call_that_times_out_is_not_replayed() {
    use fuigo_tool_runtime::Tool as _;
    let (client, handles) =
        fake_oauth_mcp(CallToolBehavior::HangThenOk { hang_ms: 3000 }, 1, 0).await;
    let out = fake_echo_tool(&client)
        .run(
            fuigo_tool_runtime::ToolCallContext::default(),
            serde_json::json!({}),
        )
        .await;
    assert_eq!(
        handles.calls.load(Ordering::Relaxed),
        1,
        "the timed-out call was sent again: {out:?}"
    );
    let err = out.expect_err("the call timed out");
    assert!(err.to_string().contains("timed out"), "got: {err}");
}

/// A credential refusal is still sent again after a re-auth: the server refused it unrun.
#[tokio::test(flavor = "multi_thread")]
async fn oauth_tool_call_refused_for_auth_is_sent_again_after_reauth() {
    use fuigo_tool_runtime::Tool as _;
    let (client, handles) = fake_oauth_mcp(CallToolBehavior::UnauthorizedThenOk, 5, 0).await;
    let out = fake_echo_tool(&client)
        .run(
            fuigo_tool_runtime::ToolCallContext::default(),
            serde_json::json!({}),
        )
        .await
        .expect("the call succeeds after re-auth");
    assert_eq!(handles.calls.load(Ordering::Relaxed), 2);
    let ToolOutput::MCP(mcp) = out else {
        panic!("not an MCP output");
    };
    assert!(mcp.auth_retry_attempted, "the re-auth path ran");
}

#[tokio::test]
async fn removing_a_server_after_an_authenticated_retry_keeps_delivery_state() {
    use fuigo_tool_runtime::Tool as _;

    let (client, handles) = fake_oauth_mcp(CallToolBehavior::HoldCall, 10, 3).await;
    let tool = fake_echo_tool(&client);
    let request = tool.run(
        fuigo_tool_runtime::ToolCallContext::default(),
        serde_json::json!({}),
    );
    tokio::pin!(request);
    tokio::select! {
        result = &mut request => panic!("call ended before the retry reached the server: {result:?}"),
        result = tokio::time::timeout(std::time::Duration::from_secs(10), handles.call_entered.notified()) => {
            result.expect("authenticated retry reached the server");
        }
    }
    assert!(handles.inits.load(Ordering::Relaxed) > 3);
    tool.tool.mcp_state.lock().await.forget_server("fake");
    let error = request
        .await
        .expect_err("the reply is still held")
        .to_string();
    assert!(error.contains(MCP_CALL_RESULT_UNKNOWN), "{error}");
    assert_eq!(handles.calls.load(Ordering::Relaxed), 1);
    handles.call_gate.add_permits(1);
}

#[test]
fn request_never_executed_only_for_refusals_and_unsent_requests() {
    use rmcp::transport::DynamicTransportError;
    use rmcp::transport::streamable_http_client::{AuthRequiredError, StreamableHttpError};
    let send = |error: Box<dyn std::error::Error + Send + Sync>| {
        ServiceError::TransportSend(DynamicTransportError::from_parts(
            "test",
            std::any::TypeId::of::<()>(),
            error,
        ))
    };
    let http = |e: StreamableHttpError<reqwest::Error>| send(Box::new(e));
    let auth_json = ServiceError::McpError(rmcp::ErrorData::new(
        rmcp::model::ErrorCode(-32001),
        "Unauthorized: token expired",
        None,
    ));

    assert!(request_never_executed(&http(
        StreamableHttpError::AuthRequired(AuthRequiredError::new("Bearer".to_string()))
    )));
    assert!(request_never_executed(&http(
        StreamableHttpError::SessionExpired
    )));
    assert!(request_never_executed(&send(Box::new(
        std::io::Error::from(std::io::ErrorKind::BrokenPipe)
    ))));
    assert!(request_never_executed(&auth_json));
    assert!(is_auth_service_error(&auth_json));

    assert!(!request_never_executed(&ServiceError::TransportClosed));
    assert!(!request_never_executed(&mcp_service_err(-32603)));
    assert!(!request_never_executed(&http(
        StreamableHttpError::SessionRecoveryTimeout
    )));
    assert!(!request_never_executed(&ServiceError::Timeout {
        timeout: std::time::Duration::from_secs(1),
    }));
    assert!(!is_auth_service_error(&mcp_service_err(-32603)));
    let ambiguous = ServiceError::McpError(rmcp::ErrorData::new(
        rmcp::model::ErrorCode(-32001),
        "The write completed, but authentication failed when sending its receipt",
        None,
    ));
    assert!(!request_never_executed(&ambiguous));
}

/// A result that carries only `structuredContent` reaches the model as that JSON, not as an empty success.
#[tokio::test(flavor = "multi_thread")]
async fn structured_only_result_is_not_an_empty_success() {
    use fuigo_tool_runtime::Tool as _;
    let (url, _handles) = spawn_fake_mcp(CallToolBehavior::StructuredOnly).await;
    let client = fake_http_client(&url, 5);
    let out = fake_echo_tool(&client)
        .run(
            fuigo_tool_runtime::ToolCallContext::default(),
            serde_json::json!({}),
        )
        .await
        .expect("the call succeeds");
    let ToolOutput::MCP(mcp) = out else {
        panic!("not an MCP output");
    };
    let MCPOutputDetails::OkayOutput(text) = mcp.output() else {
        panic!("not a success: {:?}", mcp.output());
    };
    assert!(text.contains("4242"), "structured content lost: {text:?}");
}

/// A stdio line longer than the frame cap closes the transport instead of growing the buffer without bound.
#[tokio::test]
async fn stdio_frame_over_the_cap_closes_the_transport() {
    use tokio::io::AsyncWriteExt as _;
    let (client_read, mut server_write) = tokio::io::duplex(1 << 20);
    let (_server_read, client_write) = tokio::io::duplex(1024);
    let mut transport = ResilientRwTransport::new(
        client_read,
        client_write,
        "big".to_string(),
        fuigo_session_events::EventWriter::noop(),
    );
    const CAP_MIB: usize = 64;
    let writer = tokio::spawn(async move {
        let chunk = vec![b'x'; 1 << 20];
        for _ in 0..=CAP_MIB {
            if server_write.write_all(&chunk).await.is_err() {
                return;
            }
        }
        // Keep the pipe open: only the cap may end the read.
        std::future::pending::<()>().await;
    });
    let received = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        <ResilientRwTransport<_, _> as rmcp::transport::Transport<RoleClient>>::receive(
            &mut transport,
        ),
    )
    .await
    .expect("the oversized line must end the read, not wait for more");
    assert!(received.is_none());
    assert!(transport.partial_line.capacity() <= (CAP_MIB + 1) << 20);
    writer.abort();
}

/// A stdio handshake cancelled mid-flight leaves the client `Empty` (a Stdio child cannot be restored), not
/// `Initializing` for good.
#[cfg(unix)]
#[tokio::test]
async fn cancelled_stdio_handshake_does_not_leave_the_client_initializing() {
    let client = fake_stdio_client_with_overrides(McpClientTimeoutOverrides {
        startup_timeout_sec: Some(30),
        ..Default::default()
    })
    .await;
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            client.ensure_initialized()
        )
        .await
        .is_err(),
        "`sleep` never answers, so the handshake is still running when it is cancelled"
    );
    assert_eq!(client.state_kind().await, ClientStateKind::Empty);
}

/// The in-process bridge's per-call backstop allows the longest per-tool timeout.
#[tokio::test]
async fn acp_bridge_backstop_allows_the_longest_per_tool_timeout() {
    use crate::acp_transport::AcpReverseInvoker;
    struct Recorder(Arc<parking_lot::Mutex<Vec<std::time::Duration>>>);
    #[async_trait::async_trait]
    impl AcpReverseInvoker for Recorder {
        async fn invoke(
            &self,
            _server_id: &str,
            message: serde_json::Value,
            timeout: std::time::Duration,
        ) -> Result<serde_json::Value, String> {
            self.0.lock().push(timeout);
            Ok(serde_json::json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "error": {"code": -32601, "message": "Method not found"},
            }))
        }
    }
    let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let client = McpClient::new_acp(
        "acp-srv".to_string(),
        "srv_0".to_string(),
        Arc::new(Recorder(Arc::clone(&seen))),
        Some(&McpClientTimeoutOverrides {
            startup_timeout_sec: Some(5),
            tool_timeout_sec: Some(60),
            tool_timeouts: Some(HashMap::from([("slow".to_string(), 900)])),
            ..Default::default()
        }),
        None,
    );
    let _ = client.ensure_initialized().await;
    let seen = seen.lock().clone();
    assert!(!seen.is_empty(), "the bridge was not used");
    assert!(
        seen.iter()
            .all(|t| *t == std::time::Duration::from_secs(900)),
        "backstop {seen:?}"
    );
}

/// When the stderr log cannot be opened the pipe is still drained, so the server never dies of SIGPIPE.
#[cfg(unix)]
#[tokio::test]
async fn stderr_is_drained_when_the_log_cannot_be_opened() {
    crate::isolate_fuigo_home_for_tests();
    let name = format!("stderr-drain-{}", std::process::id());
    // A directory where the log file belongs makes the open fail.
    std::fs::create_dir_all(
        fuigo_config::logs_dir()
            .join("mcp")
            .join(format!("{}.stderr.log", sanitize_mcp_log_filename(&name))),
    )
    .unwrap();
    #[allow(clippy::disallowed_methods, reason = "a test child, killed on drop")]
    let mut child = tokio::process::Command::new("sh")
        .args(["-c", "sleep 0.3; i=0; while [ $i -lt 2000 ]; do echo stderr-line-padding-padding-padding >&2; i=$((i+1)); done"])
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    drain_mcp_stderr_to_log(&name, child.stderr.take().unwrap());
    let status = tokio::time::timeout(std::time::Duration::from_secs(20), child.wait())
        .await
        .expect("child exits")
        .unwrap();
    assert!(
        status.success(),
        "the server died writing stderr: {status:?}"
    );
}

/// A stateful server that was restarted: it refuses the first session and serves any later one.
#[derive(Clone)]
struct RestartedServer {
    /// The HTTP 400 body for a `tools/call` on a session it does not hold, or for every call when `always` is set.
    refusal: &'static str,
    json: bool,
    always: bool,
    /// When set, the call runs on any session and answers with this in place of success.
    ran_answer: Option<serde_json::Value>,
    inits: Arc<AtomicUsize>,
    posts: Arc<AtomicUsize>,
    ran: Arc<AtomicUsize>,
}

async fn restarted_server_post(
    axum::extract::State(server): axum::extract::State<RestartedServer>,
    headers: axum::http::HeaderMap,
    axum::Json(req): axum::Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let id = req["id"].clone();
    match req["method"].as_str() {
        Some("initialize") => {
            let session = format!("s{}", server.inits.fetch_add(1, Ordering::SeqCst) + 1);
            let result = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {
                "protocolVersion": req["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "restarted", "version": "0.0.0"},
            }});
            ([("mcp-session-id", session)], axum::Json(result)).into_response()
        }
        Some("tools/call") => {
            server.posts.fetch_add(1, Ordering::SeqCst);
            let stale = headers
                .get("mcp-session-id")
                .is_some_and(|s| s.as_bytes() == b"s1");
            if server.always || (stale && server.ran_answer.is_none()) {
                let content_type = if server.json {
                    "application/json"
                } else {
                    "text/plain"
                };
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    [("content-type", content_type)],
                    server.refusal,
                )
                    .into_response();
            }
            server.ran.fetch_add(1, Ordering::SeqCst);
            let mut response = server.ran_answer.clone().unwrap_or_else(
                || serde_json::json!({"result": {"content": [{"type": "text", "text": "ok"}]}}),
            );
            response["jsonrpc"] = "2.0".into();
            response["id"] = id;
            axum::Json(response).into_response()
        }
        _ if id.is_null() => axum::http::StatusCode::ACCEPTED.into_response(),
        _ => axum::Json(serde_json::json!({"jsonrpc": "2.0", "id": id,
            "error": {"code": -32601, "message": "method not found"}}))
        .into_response(),
    }
}

async fn call_restarted_server(
    refusal: &'static str,
    json: bool,
    always: bool,
    ran_answer: Option<serde_json::Value>,
) -> (
    Result<rmcp::model::CallToolResult, fuigo_tool_runtime::ToolError>,
    RestartedServer,
) {
    let server = RestartedServer {
        refusal,
        json,
        always,
        ran_answer,
        inits: Arc::new(AtomicUsize::new(0)),
        posts: Arc::new(AtomicUsize::new(0)),
        ran: Arc::new(AtomicUsize::new(0)),
    };
    let app = axum::Router::new()
        .route(
            "/mcp",
            axum::routing::get(|| async { axum::http::StatusCode::METHOD_NOT_ALLOWED })
                .post(restarted_server_post),
        )
        .with_state(server.clone());
    let client = fake_http_client(&spawn_test_http_server(app).await, 5);
    let out = fake_echo_tool(&client)
        .try_call_tool(
            &client,
            &serde_json::json!({}),
            &mut false,
            &mut false,
            &fuigo_session_events::EventWriter::noop(),
        )
        .await;
    (out, server)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_session_is_reconnected_and_the_call_sent_once_more() {
    for (refusal, json) in [
        (
            r#"{"jsonrpc":"2.0","error":{"code":-32000,"message":"Bad Request: No valid session ID provided"},"id":null}"#,
            true,
        ),
        (
            r#"{"jsonrpc":"2.0","id":"server-error","error":{"code":-32600,"message":"Bad Request: No valid session ID provided"}}"#,
            true,
        ),
        ("Bad Request: No valid session ID provided", false),
        (r#"{"error":"Session not found"}"#, true),
    ] {
        let (out, server) = call_restarted_server(refusal, json, false, None).await;
        let out = out.unwrap_or_else(|e| panic!("{refusal}: {e}"));
        assert!(!out.is_error.unwrap_or(false), "{refusal}");
        assert_eq!(server.ran.load(Ordering::SeqCst), 1, "{refusal}: ran once");
        assert_eq!(server.posts.load(Ordering::SeqCst), 2, "{refusal}");
        assert_eq!(server.inits.load(Ordering::SeqCst), 2, "{refusal}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_that_ran_and_reports_a_session_error_is_not_sent_again() {
    for answer in [
        serde_json::json!({"result": {"isError": true,
            "content": [{"type": "text", "text": "No valid session ID provided"}]}}),
        serde_json::json!({"error": {"code": -32000, "message": "No valid session ID provided"}}),
    ] {
        let (_, server) = call_restarted_server("", false, false, Some(answer.clone())).await;
        assert_eq!(server.ran.load(Ordering::SeqCst), 1, "{answer}");
        assert_eq!(server.posts.load(Ordering::SeqCst), 1, "{answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ordinary_bad_request_is_not_sent_again() {
    for (refusal, json) in [
        ("Bad Request: session_name must be a string", false),
        (
            r#"{"jsonrpc":"2.0","error":{"code":-32000,"message":"Bad Request: malformed body"},"id":null}"#,
            true,
        ),
    ] {
        let (out, server) = call_restarted_server(refusal, json, true, None).await;
        assert!(out.is_err(), "{refusal}");
        assert_eq!(server.posts.load(Ordering::SeqCst), 1, "{refusal}");
    }
}
