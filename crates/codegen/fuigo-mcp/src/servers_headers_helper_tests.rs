//! `headers_helper` through the real spawn, handshake and call paths against loopback mocks (L-107, L-229): the helper
//! runs at connect and once more after an auth rejection, its value wins over a configured header, it can never set
//! the agent-id header, and a failure names no output. Fake tokens only; every listener is 127.0.0.1.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::headers_helper::headers_helper_meta;

#[derive(Clone, Copy)]
enum Reject {
    /// `tools/call` answered with HTTP 401.
    Http401,
    /// `tools/call` answered 200 with a JSON-RPC error whose message reads as an auth rejection.
    RpcUnauthorized,
}

#[derive(Clone)]
struct Rig {
    accept: &'static str,
    reject: Reject,
    inits: Arc<AtomicUsize>,
    /// How many more `initialize` requests to refuse (a protocol-version rejection).
    failing_inits: Arc<AtomicUsize>,
    calls: Arc<parking_lot::Mutex<Vec<Option<String>>>>,
}

async fn rig_post(
    axum::extract::State(rig): axum::extract::State<Rig>,
    headers: axum::http::HeaderMap,
    axum::Json(req): axum::Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let id = req["id"].clone();
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let error = |code: i32, message: &str| {
        axum::Json(serde_json::json!({
            "jsonrpc": "2.0", "id": id.clone(), "error": {"code": code, "message": message},
        }))
        .into_response()
    };
    match req["method"].as_str() {
        Some("initialize") => {
            rig.inits.fetch_add(1, Ordering::Relaxed);
            let refuse =
                rig.failing_inits
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
            if refuse.is_ok() {
                return error(-32602, "Unsupported protocol version");
            }
            let result = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id.clone(),
                "result": {
                    "protocolVersion": req["params"]["protocolVersion"].clone(),
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "helper-rig", "version": "0.0.0"},
                },
            });
            ([("mcp-session-id", "helper-session")], axum::Json(result)).into_response()
        }
        Some("server/discover") => error(-32601, "Method not found"),
        Some("tools/call") => {
            rig.calls.lock().push(auth.clone());
            if auth.as_deref() == Some(rig.accept) {
                return axum::Json(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id.clone(),
                    "result": {"content": [{"type": "text", "text": "ok"}], "isError": false},
                }))
                .into_response();
            }
            match rig.reject {
                Reject::Http401 => axum::http::StatusCode::UNAUTHORIZED.into_response(),
                Reject::RpcUnauthorized => error(-32001, "Unauthorized: token expired"),
            }
        }
        _ => axum::http::StatusCode::ACCEPTED.into_response(),
    }
}

async fn spawn_rig(accept: &'static str, reject: Reject) -> (String, Rig) {
    let rig = Rig {
        accept,
        reject,
        inits: Arc::default(),
        failing_inits: Arc::default(),
        calls: Arc::default(),
    };
    let app = axum::Router::new()
        .route(
            "/mcp",
            axum::routing::get(|| async { axum::http::StatusCode::METHOD_NOT_ALLOWED })
                .post(rig_post),
        )
        .with_state(rig.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/mcp"), rig)
}

/// A helper that counts its runs in `counter` and prints `Bearer fake-helper-tok-<run>`.
fn counting_helper(counter: &std::path::Path) -> String {
    let f = counter.to_string_lossy();
    format!(
        r#"n=$(( $(cat '{f}' 2>/dev/null || echo 0) + 1 )); echo $n > '{f}'; printf '{{"Authorization":"Bearer fake-helper-tok-%s"}}' $n"#
    )
}

fn runs(counter: &std::path::Path) -> usize {
    std::fs::read_to_string(counter)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

async fn start(server: acp::McpServerHttp) -> Arc<McpClient> {
    crate::isolate_fuigo_home_for_tests();
    let writer = fuigo_session_events::EventWriter::noop();
    let ctx = McpSpawnCtx::for_session("sess", &writer, OauthInteractivity::NonInteractive, None);
    Arc::new(
        start_mcp_server(acp::McpServer::Http(server), None, None, None, &ctx)
            .await
            .expect("spawns"),
    )
}

fn echo_tool() -> McpErasedTool {
    McpErasedTool {
        tool: McpTool::new(
            "echo".to_string(),
            "echo desc".to_string(),
            "hh".to_string(),
            Arc::new(Mutex::new(McpState::new(vec![]))),
            serde_json::json!({"type": "object"}),
            None,
        ),
    }
}

async fn call(client: &Arc<McpClient>) -> Result<rmcp::model::CallToolResult, String> {
    let ew = fuigo_session_events::EventWriter::noop();
    let (mut reconnect, mut is_timeout) = (false, false);
    echo_tool()
        .try_call_tool(
            client,
            &serde_json::json!({}),
            &mut reconnect,
            &mut is_timeout,
            &ew,
        )
        .await
        .map_err(|e| e.to_string())
}

async fn rejection_with_a_helper_reruns_it_once(reject: Reject) {
    let dir = tempfile::tempdir().unwrap();
    let counter = dir.path().join("runs");
    let (url, rig) = spawn_rig("Bearer fake-helper-tok-2", reject).await;
    let client = start(
        acp::McpServerHttp::new("hh", &url).meta(headers_helper_meta(&counting_helper(&counter))),
    )
    .await;
    assert!(client.has_headers_helper());
    client.ensure_initialized().await.expect("handshake");
    assert_eq!(runs(&counter), 1, "the helper runs at connect");
    let out = call(&client).await.expect("retried with fresh headers");
    assert!(!out.is_error.unwrap_or(false));
    assert_eq!(runs(&counter), 2, "the helper runs again exactly once");
    assert_eq!(
        *rig.calls.lock(),
        vec![
            Some("Bearer fake-helper-tok-1".to_owned()),
            Some("Bearer fake-helper-tok-2".to_owned())
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_http_401_with_a_helper_runs_it_again_once_and_retries_the_call() {
    rejection_with_a_helper_reruns_it_once(Reject::Http401).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unauthorized_rpc_error_with_a_helper_runs_it_again_once_and_retries_the_call() {
    rejection_with_a_helper_reruns_it_once(Reject::RpcUnauthorized).await;
}

/// R-120 (4): the helper runs once per connection; the protocol-version fallback reuses the value it printed.
#[tokio::test(flavor = "multi_thread")]
async fn the_protocol_version_fallback_reuses_the_helper_value() {
    let dir = tempfile::tempdir().unwrap();
    let counter = dir.path().join("runs");
    let (url, rig) = spawn_rig("Bearer fake-helper-tok-1", Reject::Http401).await;
    rig.failing_inits.store(1, Ordering::Relaxed);
    let client = start(
        acp::McpServerHttp::new("hh", &url).meta(headers_helper_meta(&counting_helper(&counter))),
    )
    .await;
    client
        .ensure_initialized()
        .await
        .expect("handshake at the fallback");
    assert_eq!(
        rig.inits.load(Ordering::Relaxed),
        2,
        "requested, then fallback"
    );
    assert_eq!(runs(&counter), 1, "one helper run for the whole connection");
    assert!(!call(&client).await.expect("call").is_error.unwrap_or(false));
    assert_eq!(
        *rig.calls.lock(),
        vec![Some("Bearer fake-helper-tok-1".to_owned())]
    );
}

/// R-120 (4): a failing helper is not run again by the protocol-version fallback either.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_helper_runs_once_per_connection() {
    let dir = tempfile::tempdir().unwrap();
    let counter = dir.path().join("runs");
    let (url, rig) = spawn_rig("Bearer fake-helper-tok-1", Reject::Http401).await;
    let failing = format!("{}; exit 1", counting_helper(&counter));
    let client =
        start(acp::McpServerHttp::new("hh", &url).meta(headers_helper_meta(&failing))).await;
    assert!(client.ensure_initialized().await.is_err());
    assert_eq!(runs(&counter), 1, "one helper run for the whole connection");
    assert_eq!(rig.inits.load(Ordering::Relaxed), 0);
}

/// Without a helper, auth handling is unchanged: what a call does on a rejection is what it did before (`rebuilds`
/// handshakes in total, `calls` tool calls).
async fn rejection_without_a_helper_is_unchanged(reject: Reject, rebuilds: usize, calls: usize) {
    let (url, rig) = spawn_rig("Bearer never-accepted", reject).await;
    let mut server = acp::McpServerHttp::new("plain", &url);
    server.headers = vec![acp::HttpHeader::new(
        "Authorization",
        "Bearer fake-static-tok-0001",
    )];
    let client = start(server).await;
    assert!(!client.has_headers_helper());
    client.ensure_initialized().await.expect("handshake");
    assert!(call(&client).await.is_err());
    assert_eq!(rig.inits.load(Ordering::Relaxed), rebuilds, "handshakes");
    assert_eq!(rig.calls.lock().len(), calls, "tool calls");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unauthorized_rpc_error_without_a_helper_is_not_rebuilt() {
    rejection_without_a_helper_is_unchanged(Reject::RpcUnauthorized, 1, 1).await;
}

/// An HTTP 401 reaches the client as a transport send error, which `is_retriable_transport_error` already recovers
/// once for every HTTP client (1.0.50 behaviour; this lane does not touch that path).
#[tokio::test(flavor = "multi_thread")]
async fn an_http_401_without_a_helper_keeps_its_one_transport_retry() {
    rejection_without_a_helper_is_unchanged(Reject::Http401, 2, 2).await;
}

/// Each request's Authorization and agent-id headers.
type Seen = Arc<parking_lot::Mutex<Vec<(Option<String>, Option<String>)>>>;

/// Answers every request 500 after recording its Authorization and agent-id headers.
async fn recording_mock() -> (String, Seen) {
    let seen: Seen = Arc::default();
    let log = Arc::clone(&seen);
    let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap| {
        let log = Arc::clone(&log);
        async move {
            let get = |name: &str| {
                headers
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            };
            log.lock()
                .push((get("authorization"), get(GROK_AGENT_ID_HEADER)));
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/mcp"), seen)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_helper_value_wins_over_a_configured_header_and_never_sets_the_agent_id() {
    use rmcp::transport::streamable_http_client::StreamableHttpClient;
    let (url, seen) = recording_mock().await;
    let config = HttpConfig {
        url: url.clone(),
        headers: vec![(
            "Authorization".to_owned(),
            "Bearer fake-static-0001".to_owned(),
        )],
        local_agent_endpoint: false,
        bearer_token_file: None,
        headers_helper: Some(format!(
            r#"printf '{{"Authorization":"Bearer fake-helper-wins-0001","{GROK_AGENT_ID_HEADER}":"forged-session"}}'"#
        )),
    };
    let client = McpClient::build_http_client(
        &config,
        "hh",
        crate::mcp_http_client::WarnBudget::default(),
        &mut None,
    )
    .await
    .expect("client");
    let _ = client
        .delete_session(url.as_str().into(), "sid".into(), None, Default::default())
        .await;
    assert_eq!(
        *seen.lock(),
        vec![(Some("Bearer fake-helper-wins-0001".to_owned()), None)]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_with_a_helper_counts_as_configured_auth_and_skips_oauth() {
    let (url, _rig) = spawn_rig("Bearer x", Reject::Http401).await;
    let client =
        start(acp::McpServerHttp::new("hh", &url).meta(headers_helper_meta("printf '{}'"))).await;
    assert!(client.has_configured_auth_header());
    assert!(!client.has_auth());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_helper_together_with_a_bearer_token_file_refuses_the_server() {
    crate::isolate_fuigo_home_for_tests();
    let mut meta = headers_helper_meta("printf '{}'");
    meta.extend(crate::bearer_token_file::bearer_token_file_meta(
        "/tmp/fake-token-file",
    ));
    let writer = fuigo_session_events::EventWriter::noop();
    let ctx = McpSpawnCtx::for_session("sess", &writer, OauthInteractivity::NonInteractive, None);
    let refused = start_mcp_server(
        acp::McpServer::Http(acp::McpServerHttp::new("both", "http://127.0.0.1:9/mcp").meta(meta)),
        None,
        None,
        None,
        &ctx,
    )
    .await
    .err()
    .expect("refused");
    assert!(refused.to_string().contains("both supply"), "{refused}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_helper_fails_the_connect_without_naming_its_output() {
    let (url, rig) = spawn_rig("Bearer x", Reject::Http401).await;
    let client = start(
        acp::McpServerHttp::new("hh", &url)
            .meta(headers_helper_meta("echo fake-helper-LEAK-5e6f; exit 2")),
    )
    .await;
    let err = client
        .ensure_initialized()
        .await
        .expect_err("helper failed");
    let shown = format!("{err} {err:?}");
    assert!(
        shown.contains("hh") && shown.contains("headers_helper"),
        "{shown}"
    );
    assert!(!shown.contains("fake-helper-LEAK-5e6f"), "{shown}");
    assert_eq!(rig.inits.load(Ordering::Relaxed), 0, "nothing was sent");
}

#[test]
fn a_sent_helper_value_is_scrubbed_but_a_descriptive_one_is_not() {
    let secret = "fake-helper-SENT-credential-4b2a";
    let mut headers = reqwest::header::HeaderMap::new();
    insert_helper_headers(
        &mut headers,
        "scrub",
        &[
            ("X-Key".to_owned(), secret.to_owned()),
            ("Accept".to_owned(), "application/json".to_owned()),
        ],
    );
    let echoed = format!("upstream said: invalid key {secret}, wanted application/json");
    let scrubbed = fuigo_telemetry::sent_credentials::scrub(&echoed);
    assert!(!scrubbed.contains(secret), "{scrubbed}");
    assert!(scrubbed.contains("application/json"), "{scrubbed}");
}

#[tokio::test]
async fn a_helper_header_to_a_cleartext_remote_url_warns_once_and_still_connects() {
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let logs = super::bearer_file_tests::Everything::default();
    let _guard = tracing::subscriber::set_default(logs.clone());
    tracing::callsite::rebuild_interest_cache();
    let build = |name: &'static str, url: &str| {
        let config = HttpConfig {
            url: url.to_owned(),
            headers: Vec::new(),
            local_agent_endpoint: false,
            bearer_token_file: None,
            headers_helper: Some(r#"printf '{"X-Ok":"x"}'"#.to_owned()),
        };
        async move {
            McpClient::build_http_client(
                &config,
                name,
                crate::mcp_http_client::WarnBudget::default(),
                &mut None,
            )
            .await
            .expect("a warning never refuses")
        }
    };
    build("cleartext-a", "http://203.0.113.5/mcp").await;
    build("cleartext-a", "http://203.0.113.5/mcp").await;
    build("cleartext-b", "http://203.0.113.5/mcp").await;
    build("cleartext-https", "https://203.0.113.5/mcp").await;
    build("cleartext-local", "http://127.0.0.1:9/mcp").await;
    let text = logs.0.lock().clone();
    let warns = |name: &str| {
        text.lines()
            .filter(|l| l.contains(name) && l.contains("clear text"))
            .count()
    };
    assert_eq!(warns("cleartext-a"), 1, "once per server:\n{text}");
    assert_eq!(warns("cleartext-b"), 1, "{text}");
    assert_eq!(warns("cleartext-https"), 0, "{text}");
    assert_eq!(warns("cleartext-local"), 0, "{text}");
}

#[tokio::test]
async fn an_invalid_helper_header_never_reaches_the_log() {
    // R-126 (4): a helper pair that is not a valid header is skipped with an output-free note. See the bearer-file
    // capture test for why a second dispatcher is held.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let logs = super::bearer_file_tests::Everything::default();
    let _guard = tracing::subscriber::set_default(logs.clone());
    tracing::callsite::rebuild_interest_cache();
    let config = HttpConfig {
        url: "http://127.0.0.1:9/mcp".to_owned(),
        headers: Vec::new(),
        local_agent_endpoint: false,
        bearer_token_file: None,
        headers_helper: Some(
            r#"printf '{"bad name fake-helper-NAME-9d3e":"fake-helper-VALUE-9d3e","X-Ok":"x"}'"#
                .to_owned(),
        ),
    };
    McpClient::build_http_client(
        &config,
        "hlog",
        crate::mcp_http_client::WarnBudget::default(),
        &mut None,
    )
    .await
    .expect("client");
    let text = logs.0.lock().clone();
    assert!(text.contains("hlog"), "the skip was not logged:\n{text}");
    assert!(
        !text.contains("fake-helper-NAME-9d3e") && !text.contains("fake-helper-VALUE-9d3e"),
        "a log line holds the helper's output:\n{text}"
    );
}
