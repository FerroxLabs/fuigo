//! Drives a real in-process `MvpAgent` over ACP on duplex pipes.
//! This lives outside `tests/common/` because that compiles into every integration binary and would pull the transport stack into all of them.

use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::{self as acp, Agent as _};
use fuigo_acp_lib::{
    AcpAgentGatewayReceiver as GatewayReceiver, AcpAgentGatewaySender as GatewaySender,
    LineBufferedRead,
};
use fuigo_shell::agent::config::Config as AgentConfig;
use fuigo_shell::agent::mvp_agent::MvpAgent;
use serde_json::json;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

/// Matches production's `MAX_BUFFER_SIZE` in `agent::app`.
pub const DUPLEX_BUFFER_BYTES: usize = 8 * 1024 * 1024;

pub const RPC_TIMEOUT: Duration = Duration::from_secs(60);

/// This is compiled into each including binary, so a client only one uses is dead code in the others.
#[allow(dead_code)]
pub struct AutoApproveClient;

#[async_trait::async_trait(?Send)]
impl acp::Client for AutoApproveClient {
    async fn request_permission(
        &self,
        args: acp::RequestPermissionRequest,
    ) -> acp::Result<acp::RequestPermissionResponse> {
        Ok(acp::RequestPermissionResponse::new(allow_once(&args)))
    }

    async fn session_notification(&self, _args: acp::SessionNotification) -> acp::Result<()> {
        Ok(())
    }
}

pub fn allow_once(args: &acp::RequestPermissionRequest) -> acp::RequestPermissionOutcome {
    args.options
        .iter()
        .find(|o| o.kind == acp::PermissionOptionKind::AllowOnce)
        .or(args.options.first())
        .map(|o| {
            acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(
                o.option_id.clone(),
            ))
        })
        .unwrap_or(acp::RequestPermissionOutcome::Cancelled)
}

/// Client-half ends of the duplex pair linking a client to a stood-up agent.
pub struct AgentPipes {
    pub to_agent: tokio::io::DuplexStream,
    pub from_agent: tokio::io::DuplexStream,
}

/// Stand up `MvpAgent` plus its ACP connection and IO tasks on the current `LocalSet`.
/// Callers wanting another topology build the same pieces elsewhere and hand [`connect_client`] the pipes.
pub fn spawn_agent_local() -> AgentPipes {
    spawn_agent_local_with_config(AgentConfig::default())
}

pub fn spawn_agent_local_with_config(agent_config: AgentConfig) -> AgentPipes {
    let (c2a_a, c2a_b) = tokio::io::duplex(DUPLEX_BUFFER_BYTES);
    let (a2c_a, a2c_b) = tokio::io::duplex(DUPLEX_BUFFER_BYTES);

    let auth_manager = Arc::new(agent_config.create_auth_manager());
    let (gw_tx, gw_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut agent = MvpAgent::new(GatewaySender::new(gw_tx), &agent_config, auth_manager, None)
        .expect("valid config");
    if let Some(memory) = agent_config.memory_config.clone() {
        agent.set_memory_config(memory);
    }

    // The production wiring (`agent_side_connection`), so a test sees what a client of the real binary sees.
    let (agent_conn, agent_io) = fuigo_shell::agent::credential_scrub::agent_side_connection(
        agent,
        a2c_a.compat_write(),
        c2a_b.compat(),
    );
    tokio::task::spawn_local(
        GatewayReceiver::new(gw_rx, agent_conn)
            .with_on_meta(fuigo_file_utils::trace_context::span_from_meta_traceparent)
            .run(),
    );
    tokio::task::spawn_local(agent_io);

    AgentPipes {
        to_agent: c2a_a,
        from_agent: a2c_b,
    }
}

/// IO tasks spawn on the current `LocalSet`.
pub async fn connect_and_auth<C>(
    client: C,
    client_type: &str,
) -> (acp::ClientSideConnection, acp::InitializeResponse)
where
    C: acp::Client + 'static,
{
    let pipes = spawn_agent_local();
    connect_client(client, client_type, pipes).await
}

/// Initialize plus API-key auth over `pipes`; the one handshake every harness topology shares.
pub async fn connect_client<C>(
    client: C,
    client_type: &str,
    pipes: AgentPipes,
) -> (acp::ClientSideConnection, acp::InitializeResponse)
where
    C: acp::Client + 'static,
{
    connect_client_with_meta(client, client_type, pipes, serde_json::Map::new()).await
}

/// [`connect_client`] with extra top-level `initialize` `_meta` keys (a capability a test declares).
pub async fn connect_client_with_meta<C>(
    client: C,
    client_type: &str,
    pipes: AgentPipes,
    extra_meta: serde_json::Map<String, serde_json::Value>,
) -> (acp::ClientSideConnection, acp::InitializeResponse)
where
    C: acp::Client + 'static,
{
    connect_client_with_terminal(client, client_type, pipes, extra_meta, false).await
}

pub async fn connect_client_with_terminal<C>(
    client: C,
    client_type: &str,
    pipes: AgentPipes,
    extra_meta: serde_json::Map<String, serde_json::Value>,
    terminal: bool,
) -> (acp::ClientSideConnection, acp::InitializeResponse)
where
    C: acp::Client + 'static,
{
    let AgentPipes {
        to_agent,
        from_agent,
    } = pipes;
    let client_incoming = LineBufferedRead::spawn_local(from_agent.compat());
    let (client_conn, client_io) =
        acp::ClientSideConnection::new(client, to_agent.compat_write(), client_incoming, |fut| {
            tokio::task::spawn_local(fut);
        });
    tokio::task::spawn_local(client_io);

    let init = tokio::time::timeout(
        RPC_TIMEOUT,
        client_conn.initialize(
            acp::InitializeRequest::new(acp::ProtocolVersion::V1)
                .client_capabilities(
                    acp::ClientCapabilities::new()
                        .fs(acp::FileSystemCapabilities::new())
                        .terminal(terminal),
                )
                .meta(
                    json!({
                        "startupHints": {
                            "nonInteractive": true,
                            "skipGitStatus": true,
                            "skipProjectLayout": true,
                        },
                        "clientType": client_type,
                        "clientVersion": "0.0-test",
                    })
                    .as_object()
                    .cloned()
                    .map(|mut meta| {
                        meta.extend(extra_meta);
                        meta
                    }),
                ),
        ),
    )
    .await
    .expect("initialize timed out")
    .expect("initialize failed");

    // API-key auth so sessions resolve the mock's `test-model`.
    let method = init
        .auth_methods
        .iter()
        .find(|m| &*m.id().0 == "fuigo.api_key")
        .expect("fuigo.api_key auth method not advertised");
    tokio::time::timeout(
        RPC_TIMEOUT,
        client_conn.authenticate(
            acp::AuthenticateRequest::new(method.id().clone())
                .meta(json!({ "headless": true }).as_object().cloned()),
        ),
    )
    .await
    .expect("authenticate timed out")
    .expect("authenticate failed");

    (client_conn, init)
}

/// Declares one MCP server in the calling test's isolated `FUIGO_HOME` so the
/// session advertises the MCP meta-tools `search_tool` and `use_tool`.
///
/// `fuigo-agent`'s toolset builder drops both tools from every toolset when no MCP
/// server is configured at session spawn (commit 82f6596, "feat(tools): content grep
/// for codex, headless tool gating, MCP-less toolsets"; `fuigo-agent/src/builder.rs`,
/// pinned there by `mcp_meta_tools_follow_the_configured_signal`). Both presentation
/// modes run through that pair: `search_tool` is also the native discovery channel
/// (`scope=native`), and the adaptive projection in `turn.rs` is only enabled when
/// `search_tool` is advertised. A presentation fixture with no MCP server therefore
/// measures presentation switched off.
///
/// Only the declaration is read at spawn (`spawn_session_actor` counts servers through
/// `mcp_meta_tools_reachable`), so the command deliberately does not exist: nothing is
/// spawned, nothing connects, and no MCP tool can reach the advertised list or perturb
/// the assertions. `set_test_env` isolates `HOME`, so this declaration is the session's
/// only MCP source - a `~/.claude.json` on the machine running the suite is not one.
///
/// Call before the first `session/new`; `FUIGO_HOME` must already point at the test's
/// temp dir (`run_agent_test` and `sweep_env_init` both set it).
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[allow(dead_code)]
pub fn declare_fixture_mcp_server() {
    let fuigo_home = std::path::PathBuf::from(
        std::env::var_os("FUIGO_HOME").expect("test harness sets FUIGO_HOME"),
    );
    std::fs::create_dir_all(&fuigo_home).expect("fuigo home");
    std::fs::write(
        fuigo_home.join("config.toml"),
        "[mcp_servers.presentation-fixture]\n\
         command = \"/nonexistent/fuigo-presentation-fixture-mcp\"\n\
         args = []\n\
         startup_timeout_sec = 1\n",
    )
    .expect("write fixture MCP declaration");
}

// Dead-code allows below: same per-binary compilation as `AutoApproveClient` above; each helper is used by some including test binaries, not all
/// Ends `sessions` in the agent behind `conn` and waits until each one's session writer has let go.
///
/// A dropped connection leaves this process's session actors running (the in-process agent is never torn down), and a
/// cold load in another agent claims the session's writer first (design F5 §5.5), so it would wait and then refuse
/// with "still closing". The process a second agent's load stands for (one that exited or crashed) holds nothing.
#[allow(dead_code)]
pub async fn close_and_release(conn: &acp::ClientSideConnection, sessions: &[&acp::SessionId]) {
    for session in sessions {
        ext_method(
            conn,
            "fuigo/session/close",
            serde_json::json!({ "sessionId": session.to_string() }),
        )
        .await;
    }
    let deadline = tokio::time::Instant::now() + RPC_TIMEOUT;
    for session in sessions {
        while !fuigo_session_writer::SessionWriter::is_free(&session.0) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the agent never released session {}",
                session.0
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[allow(dead_code)]
pub async fn ext_method(
    conn: &acp::ClientSideConnection,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    let params_json =
        serde_json::value::RawValue::from_string(params.to_string()).expect("serialize ext params");
    let resp = tokio::time::timeout(
        RPC_TIMEOUT,
        conn.ext_method(acp::ExtRequest::new(method, Arc::from(params_json))),
    )
    .await
    .unwrap_or_else(|_| panic!("{method} timed out"))
    .unwrap_or_else(|e| panic!("{method} failed: {e}"));
    serde_json::from_str(resp.0.get()).unwrap_or_else(|e| panic!("{method}: bad response: {e}"))
}

#[allow(dead_code)]
pub async fn new_session(
    conn: &acp::ClientSideConnection,
    cwd: &std::path::Path,
) -> acp::SessionId {
    tokio::time::timeout(
        RPC_TIMEOUT,
        conn.new_session(
            acp::NewSessionRequest::new(cwd.to_path_buf())
                .meta(json!({ "modelId": "test-model" }).as_object().cloned()),
        ),
    )
    .await
    .expect("session/new timed out")
    .expect("session/new failed")
    .session_id
}

pub async fn prompt_turn(
    conn: &acp::ClientSideConnection,
    session_id: &acp::SessionId,
    text: &str,
) {
    let resp = tokio::time::timeout(
        RPC_TIMEOUT,
        conn.prompt(acp::PromptRequest::new(
            session_id.clone(),
            vec![acp::ContentBlock::Text(acp::TextContent::new(
                text.to_owned(),
            ))],
        )),
    )
    .await
    .unwrap_or_else(|_| panic!("prompt on {} timed out", session_id.0))
    .unwrap_or_else(|e| panic!("prompt on {} failed: {e}", session_id.0));
    assert!(
        matches!(resp.stop_reason, acp::StopReason::EndTurn),
        "expected EndTurn on {}, got {:?}",
        session_id.0,
        resp.stop_reason
    );
}

fn set_test_env(fuigo_home: &std::path::Path, home: &std::path::Path, server_url: &str) {
    // SAFETY: the only live threads are the mock's HTTP workers, which never read env.
    unsafe {
        // `FUIGO_HOME` does not cover the home directory itself. `fuigo_dirs::home_dir()`
        // is `std::env::home_dir()` (`HOME` on Unix, `USERPROFILE` on Windows), and the
        // session MCP merge reads `$HOME/.claude.json` and `$HOME/.cursor/mcp.json` with
        // the Claude and Cursor compat cells defaulting on (`util::config::mcp`,
        // `VendorCompat::default`). Left alone, every fixture inherits whatever MCP
        // servers the machine running it happens to have - which flips `mcp_configured`
        // in `spawn_session_actor` and with it the advertised tool list, so the same
        // assertion can pass on a workstation and fail in a clean container, or vice
        // versa. `home_isolation_acp` pins that this is set.
        std::env::set_var("HOME", home);
        std::env::set_var("USERPROFILE", home);
        std::env::set_var("FUIGO_HOME", fuigo_home);
        std::env::set_var("FUIGO_CLI_CHAT_PROXY_BASE_URL", server_url);
        std::env::set_var("FUIGO_API_BASE_URL", server_url);
        std::env::set_var("FUIGO_API_KEY", "test-key-for-ci");
        std::env::set_var("FUIGO_TELEMETRY_ENABLED", "false");
        std::env::set_var("FUIGO_FEEDBACK_ENABLED", "false");
        std::env::set_var("FUIGO_TRACE_UPLOAD", "false");
        // Turn summaries fire one more request to the same mock endpoint after the turn, on a spawned task
        // The race makes request-count assertions flaky
        std::env::set_var("FUIGO_TURN_SUMMARY", "false");
    }
}

/// Runs `body` against a mock inference server with `FUIGO_HOME` and the home
/// directory itself both isolated to temp dirs (see [`set_test_env`]).
/// `body` gets the cwd and the mock, and opens its own connection, since each test wants a different `acp::Client`.
/// One `#[test]` per binary: the env is global.
pub fn run_agent_test<F, Fut>(body: F)
where
    F: FnOnce(std::path::PathBuf, std::rc::Rc<fuigo_test_support::MockInferenceServer>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    fuigo_extra_ca::ensure_default_crypto_provider();

    // Own thread: agent startup blocks on a models prefetch and would starve the mock.
    let mock_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("mock runtime");
    let server = std::rc::Rc::new(
        mock_rt
            .block_on(fuigo_test_support::MockInferenceServer::start())
            .expect("mock server"),
    );
    let fuigo_home = tempfile::TempDir::new().expect("fuigo home");
    // Separate from `fuigo_home` on purpose: a fixture that writes into `FUIGO_HOME`
    // must not be able to plant a `~/.claude.json` for itself by accident.
    let home = tempfile::TempDir::new().expect("home");
    let workdir = tempfile::TempDir::new().expect("workdir");
    set_test_env(fuigo_home.path(), home.path(), &server.url());

    let agent_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("agent runtime");
    let local = tokio::task::LocalSet::new();
    agent_rt.block_on(local.run_until(body(
        workdir.path().to_path_buf(),
        std::rc::Rc::clone(&server),
    )));
}
