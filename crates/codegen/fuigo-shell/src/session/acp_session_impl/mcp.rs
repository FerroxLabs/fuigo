use super::mcp_failed_reminder::{classify_failed_servers, render_failed_section};
use super::*;
use crate::session::mcp_servers::McpOauthDiscovery;
use fuigo_mcp::servers::McpClientEvent;
use fuigo_telemetry::instrument_task;
use fuigo_telemetry::region::Parent;
/// Wire the session's elicitation inbox into a freshly built client so its `elicitation/create` requests reach the coordinator.
/// Takes the already-locked `McpState` so each caller keeps its own lock scope.
fn attach_elicitation_tx(
    state: &crate::session::mcp_servers::McpState,
    client: &crate::session::mcp_servers::McpClient,
) {
    if let Some(tx) = state.elicitation_tx() {
        client.set_elicitation_tx(Some(tx));
    }
}
/// Push `fuigo/mcp/server_status` (`unavailable`, `handshake_failed`) for a server whose start failed.
/// `detail` is the short cause already capped for the model-facing reminder.
fn push_start_failed_status(
    gateway: &fuigo_acp_lib::AcpAgentGatewaySender,
    session_id: &str,
    server_name: &str,
    detail: Option<&str>,
    failure_kind: fuigo_mcp::servers::McpFailureKind,
) {
    use crate::session::mcp_dispatcher::{
        McpServerStatus, McpServerStatusPayload, McpServerStatusReason, SERVER_STATUS_METHOD,
        classify_source,
    };
    let payload = McpServerStatusPayload {
        session_id: session_id.to_string(),
        name: server_name.to_string(),
        source: classify_source(server_name),
        status: McpServerStatus::Unavailable,
        reason: McpServerStatusReason::HandshakeFailed,
        detail: detail.map(str::to_string),
        failure_kind: Some(failure_kind),
        auth_url: None,
        request_id: None,
        deferred: false,
        tools: None,
    };
    if let Ok(raw) = serde_json::value::to_raw_value(&payload) {
        gateway
            .forward_fire_and_forget(acp::ExtNotification::new(SERVER_STATUS_METHOD, raw.into()));
    }
}
/// Push the consent URL of a running `/mcps` sign-in (L-260): the browser may have failed to open, or the user may be
/// on another machine. `detail` stays empty: it is the failure-reason field.
fn push_auth_url_status(
    gateway: &fuigo_acp_lib::AcpAgentGatewaySender,
    session_id: &str,
    server_name: &str,
    auth_url: &str,
    request_id: uuid::Uuid,
) {
    use crate::session::mcp_dispatcher::{
        McpServerStatus, McpServerStatusPayload, McpServerStatusReason, SERVER_STATUS_METHOD,
        classify_source,
    };
    let payload = McpServerStatusPayload {
        session_id: session_id.to_string(),
        name: server_name.to_string(),
        source: classify_source(server_name),
        status: McpServerStatus::NeedsAuth,
        reason: McpServerStatusReason::AuthExpired,
        detail: None,
        failure_kind: None,
        auth_url: Some(auth_url.to_string()),
        request_id: Some(request_id),
        deferred: false,
        tools: None,
    };
    if let Ok(raw) = serde_json::value::to_raw_value(&payload) {
        gateway
            .forward_fire_and_forget(acp::ExtNotification::new(SERVER_STATUS_METHOD, raw.into()));
    }
}

/// F2 A2: tell the client a server is ready but idle: its first tool call starts it.
fn push_deferred_status(
    gateway: &fuigo_acp_lib::AcpAgentGatewaySender,
    session_id: &str,
    server_name: &str,
) {
    use crate::session::mcp_dispatcher::{
        McpServerStatus, McpServerStatusPayload, McpServerStatusReason, classify_source,
    };
    crate::session::mcp_restart::forward_status(
        gateway,
        &McpServerStatusPayload {
            session_id: session_id.to_string(),
            name: server_name.to_string(),
            source: classify_source(server_name),
            status: McpServerStatus::Ready,
            reason: McpServerStatusReason::Initialized,
            detail: None,
            failure_kind: None,
            auth_url: None,
            request_id: None,
            deferred: true,
            tools: None,
        },
    );
}

/// Register one server's tools (icons, meta, UI-tool entries, the disabled stash, then the bridge). Shared by the
/// init task's live registration and the F2 A1 cache pre-registration; the same steps as `register_mcp_tool`.
async fn register_server_tools(
    server_name: &str,
    registrations: Vec<crate::session::mcp_servers::McpToolRegistration>,
    mcp_state: &mut crate::session::mcp_servers::McpState,
    tool_bridge: &fuigo_tools::bridge::ToolBridge,
    event_writer: &fuigo_session_events::EventWriter,
    ui_tools_by_server: &mut std::collections::HashMap<
        String,
        Vec<crate::extensions::mcp::McpToolEntry>,
    >,
) {
    for mut reg in registrations {
        reg.tool.bind_server(mcp_state.server_id(server_name));
        let qualified_name = reg.name.clone();
        let prefix = format!(
            "{}{}",
            server_name,
            crate::session::mcp_servers::MCP_TOOL_NAME_DELIMITER
        );
        let unqualified = qualified_name
            .strip_prefix(&prefix)
            .unwrap_or(&qualified_name)
            .to_string();

        mcp_state.record_tool_icons(qualified_name.clone(), reg.icons.clone());
        if let Some(meta) = reg.meta.as_ref() {
            mcp_state
                .mcp_tool_meta
                .insert(qualified_name.clone(), meta.clone());

            if meta
                .get("ui")
                .and_then(|ui| ui.get("resourceUri"))
                .is_some()
            {
                ui_tools_by_server
                    .entry(server_name.to_string())
                    .or_default()
                    .push(crate::extensions::mcp::McpToolEntry {
                        name: unqualified.clone(),
                        display_name: None,
                        description: Some(reg.description.clone()),
                        meta: Some(meta.clone()),
                        icons: reg.icons.clone(),
                        enabled: !mcp_state.is_tool_disabled(server_name, &unqualified),
                    });
            }
        }

        if mcp_state.is_tool_disabled(server_name, &unqualified) {
            tracing::info!(
                "Stashing disabled MCP tool '{}' from '{}'",
                qualified_name,
                server_name
            );
            mcp_state
                .disabled_tool_registrations
                .insert(qualified_name, reg);
            continue;
        }

        if reg.model_visible {
            if let Err(e) = tool_bridge
                .register_mcp_tools(reg.name, reg.tool, Some(reg.input_schema))
                .await
            {
                tracing::warn!(
                    "Failed to register tool '{}' from MCP server '{}': {}",
                    qualified_name,
                    server_name,
                    e
                );
                event_writer.emit(fuigo_session_events::Event::McpToolRegistrationFailed {
                    server_name: server_name.to_string(),
                    tool_name: qualified_name.clone(),
                    error: e.to_string(),
                });
            } else {
                tracing::debug!(
                    "Registered MCP tool '{}' from server '{}'",
                    qualified_name,
                    server_name
                );
            }
        }
    }
}

fn withdraw_ui_tools(
    server_name: &str,
    state: &crate::session::mcp_servers::McpState,
    changes: &mut std::collections::HashMap<String, Vec<crate::extensions::mcp::McpToolEntry>>,
) {
    let prefix = format!(
        "{server_name}{}",
        fuigo_mcp::servers::MCP_TOOL_NAME_DELIMITER
    );
    if state.mcp_tool_meta.iter().any(|(name, meta)| {
        name.starts_with(&prefix)
            && meta
                .get("ui")
                .and_then(|ui| ui.get("resourceUri"))
                .is_some()
    }) {
        changes.entry(server_name.to_owned()).or_default();
    }
}

/// F2 A1: remove a server's cached tools before its live list replaces them (or after its handshake failed).
pub(super) fn drop_server_tools(
    server_name: &str,
    mcp_state: &mut crate::session::mcp_servers::McpState,
    tool_bridge: &fuigo_tools::bridge::ToolBridge,
) {
    let prefix = format!(
        "{}{}",
        server_name,
        crate::session::mcp_servers::MCP_TOOL_NAME_DELIMITER
    );
    tool_bridge.unregister_tools_by_prefix(&prefix);
    mcp_state.invalidate_tool_snapshot();
    mcp_state
        .mcp_tool_icons
        .retain(|k, _| !k.starts_with(&prefix));
    mcp_state
        .mcp_tool_meta
        .retain(|k, _| !k.starts_with(&prefix));
    mcp_state
        .disabled_tool_registrations
        .retain(|k, _| !k.starts_with(&prefix));
}

/// `[mcp] tool_cache` (default `true`): a requirements pin first (an admin `false` wins), then the merged user and
/// managed config (no project tier, conflict 11).
pub(crate) fn tool_cache_enabled() -> bool {
    McpLayers::load().tool_cache()
}

/// The config layers the `[mcp]` booleans come from, each read at most once (session init asks for two keys
/// and one value per server).
struct McpLayers {
    requirements: Option<toml::Value>,
    /// The merged user and managed config.
    config: std::cell::OnceCell<Option<toml::Value>>,
}

impl McpLayers {
    fn load() -> Self {
        Self {
            requirements: crate::config::load_merged_requirements(),
            config: std::cell::OnceCell::new(),
        }
    }

    fn config(&self) -> Option<&toml::Value> {
        self.config
            .get_or_init(|| crate::util::config::load_effective_config().ok())
            .as_ref()
    }

    fn flag(layer: Option<&toml::Value>, key: &str) -> Option<bool> {
        layer?.get("mcp")?.get(key)?.as_bool()
    }

    /// See [`tool_cache_enabled`].
    fn tool_cache(&self) -> bool {
        #[cfg(test)]
        if cache_init_tests::TOOL_CACHE_OFF.with(std::cell::Cell::get) {
            return false;
        }
        tool_cache_precedence(Self::flag(self.requirements.as_ref(), "tool_cache"), || {
            Self::flag(self.config(), "tool_cache")
        })
    }
}

fn tool_cache_precedence(
    requirements: Option<bool>,
    config: impl FnOnce() -> Option<bool>,
) -> bool {
    requirements.or_else(config).unwrap_or(true)
}

/// F2 A2: whether a server starts on first use: an `[mcp] lazy_start` requirements pin, then its own `lazy`, then the
/// configured `[mcp] lazy_start` (same layers as [`tool_cache_enabled`]), then `false`.
fn starts_lazily(layers: &McpLayers) -> impl Fn(Option<bool>) -> bool {
    #[cfg(test)]
    cache_init_tests::LAZY_READS.with(|reads| reads.set(reads.get() + 1));
    let pin = McpLayers::flag(layers.requirements.as_ref(), "lazy_start");
    let config = McpLayers::flag(layers.config(), "lazy_start");
    move |own| {
        #[cfg(test)]
        if let Some(lazy) = cache_init_tests::LAZY_START.with(std::cell::Cell::get) {
            return lazy;
        }
        lazy_precedence(pin, own, config)
    }
}

fn lazy_precedence(pin: Option<bool>, server: Option<bool>, config: Option<bool>) -> bool {
    pin.or(server).or(config).unwrap_or(false)
}

type CacheKeys =
    std::collections::HashMap<String, crate::util::config::mcp_approvals::AdmissionStamp>;

/// F2 A1: what a cache hit registered before the handshake: the cached tools and instructions.
type CacheHits =
    std::collections::HashMap<String, (Vec<fuigo_mcp::tool_cache::Tool>, Option<String>)>;

fn cache_write_stamp(
    server: &acp::McpServer,
) -> Option<crate::util::config::mcp_approvals::AdmissionStamp> {
    use crate::util::config::mcp_approvals::{read_stamp, read_tool_cache_stamp};
    if matches!(server, acp::McpServer::Stdio(_)) {
        read_stamp(server)
    } else {
        read_tool_cache_stamp(server)
    }
}

/// F2 A1 step 6: seal first, then write the file only if the seal write succeeded, so a failed seal never leaves a
/// good entry replaced by unsealed bytes. Every failure is non-fatal (a Linux sandbox cannot write the store).
pub(crate) fn write_tool_cache(
    key: &str,
    digest: &str,
    server: &str,
    tools: Vec<fuigo_mcp::tool_cache::Tool>,
    instructions: Option<String>,
) {
    write_sealed_tool_cache(key, key, digest, server, tools, instructions);
}

fn write_sealed_tool_cache(
    key: &str,
    cache_key: &str,
    digest: &str,
    server: &str,
    tools: Vec<fuigo_mcp::tool_cache::Tool>,
    instructions: Option<String>,
) {
    let entry = fuigo_mcp::tool_cache::ToolCacheEntry {
        v: fuigo_mcp::tool_cache::TOOL_CACHE_VERSION,
        digest: digest.to_string(),
        server: server.to_string(),
        tools,
        instructions,
    };
    let Some((bytes, seal)) = fuigo_mcp::tool_cache::encode(&entry) else {
        return;
    };
    // Nothing is written when the sealed entry on disk already holds these bytes.
    let store = crate::util::config::mcp_approvals::load_store();
    if store.tool_cache_seal(cache_key) == Some(seal.as_str())
        && fuigo_mcp::tool_cache::load(cache_key, digest, Some(&seal)).is_some()
    {
        return;
    }
    match crate::util::config::mcp_approvals::seal_tool_cache(key, cache_key, digest, &seal) {
        Ok(_) => fuigo_mcp::tool_cache::write(cache_key, &bytes),
        Err(e) => tracing::info!(server, error = %e, "MCP tool cache not written"),
    }
}

/// How long init waits for the inherited servers' lists before it leaves them to the background task (the bound a
/// relist of an inherited server has in `reconcile_inherited_servers`).
const INHERITED_REGISTER_BOUND: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(test)]
thread_local! {
    /// Test seam: the tool-cache writes queued on this thread that nobody awaits (see `settle_cache_writes`).
    static QUEUED_CACHE_WRITES: std::cell::RefCell<Vec<tokio::task::JoinHandle<()>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// One tool-cache write at a time, in the order asked for (process-wide).
static TOOL_CACHE_ORDER: std::sync::LazyLock<Arc<tokio::sync::Mutex<()>>> =
    std::sync::LazyLock::new(Arc::default);

/// [`write_tool_cache`] on the blocking pool, for a caller on the session thread: the seal waits for the approvals-store
/// lock (up to 10 s for each writer ahead) and syncs the file. Writes run one at a time, in the order they were asked for.
/// A write that waited for its turn is dropped when this session's server was removed, disabled or redefined meanwhile, or
/// listed other tools (a newer write follows or none is owed). `fuigo mcp remove` in another process is not visible here.
async fn write_tool_cache_off_reactor(
    state: &tokio::sync::Mutex<crate::session::mcp_servers::McpState>,
    key: String,
    digest: String,
    server: String,
    tools: Vec<fuigo_mcp::tool_cache::Tool>,
    instructions: Option<String>,
    owner: (Option<u64>, u64, Option<u64>),
) {
    let turn = Arc::clone(&TOOL_CACHE_ORDER).lock_owned().await;
    let timing_only = {
        // The state lock is released before the blocking write starts.
        let st = state.lock().await;
        let current = st.configs.iter().find(|c| mcp_server_name(c) == server);
        let valid = current
            .and_then(cache_write_stamp)
            .is_some_and(|s| s.key == key && s.digest == digest);
        let client = st.get_client(&server);
        let live_owner = (
            st.server_id(&server),
            st.accepted_tool_list(&server),
            client.map(|c| c.client_id()),
        );
        let listed = st
            .listed_tools
            .get(&server)
            .is_some_and(|l| fuigo_mcp::tool_cache::same_tools(l, &tools));
        if !valid || !listed || live_owner != owner {
            tracing::info!(server = %server, "MCP server changed while its tool cache waited; not written");
            return;
        }
        let timing_only = current
            .and_then(crate::util::config::mcp_approvals::read_tool_cache_stamp)
            .is_none();
        if timing_only && client.is_none_or(|c| c.launch_digest() != Some(digest.as_str())) {
            return;
        }
        timing_only
    };
    // Test seam: a write failure injected on the session thread goes along to the pool thread.
    #[cfg(test)]
    use fuigo_config::fs_atomic::stage_fault::FAIL_WRITE;
    #[cfg(test)]
    let fail = FAIL_WRITE.with(std::cell::Cell::get);
    let written = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        #[cfg(test)]
        FAIL_WRITE.with(|c| c.set(fail));
        if timing_only {
            let cache_key = crate::util::config::mcp_approvals::lazy_cache_key(&key);
            write_sealed_tool_cache(&key, &cache_key, &digest, &server, Vec::new(), None);
        } else {
            write_tool_cache(&key, &digest, &server, tools, instructions);
        }
        #[cfg(test)]
        FAIL_WRITE.with(|c| c.set(false));
    });
    if let Err(e) = written.await {
        tracing::info!(error = %e, "MCP tool cache not written");
    }
}

#[cfg(test)]
mod oauth_lock_tests {
    use super::super::support::create_test_actor;

    #[tokio::test]
    async fn auth_trigger_releases_state_lock_before_oauth_rebuild() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
                let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
                // An absent client takes the real rebuild branch, whose first
                // operation reacquires McpState. Missing config stops before
                // discovery/browser login, after proving the lock was released.
                let result = tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    actor.handle_mcp_auth_trigger("missing-oauth-server", uuid::Uuid::new_v4()),
                )
                .await
                .expect("OAuth rebuild must not deadlock on the client lookup lock");
                assert_eq!(
                    result.unwrap_err(),
                    "MCP server 'missing-oauth-server' not found in config"
                );
            })
            .await;
    }

    /// A loopback port that answers every request 500 (no MCP, no OAuth metadata).
    fn refusing_url() -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(200)));
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        format!("http://127.0.0.1:{port}/mcp")
    }

    fn counting_helper(counter: &std::path::Path) -> String {
        let f = counter.display();
        format!("n=$(( $(cat '{f}' 2>/dev/null || echo 0) + 1 )); echo $n > '{f}'; printf '{{}}'")
    }

    /// Helper runs so far. A failed connect runs it once: the protocol-version fallback reuses its value.
    fn runs(counter: &std::path::Path) -> usize {
        std::fs::read_to_string(counter)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    /// L-229: `/mcps` sign-in on a server whose headers come from a helper re-runs the helper and never opens OAuth,
    /// both for a running client and for one whose start failed (no client installed).
    #[cfg(unix)]
    #[tokio::test]
    async fn auth_trigger_on_a_helper_server_reruns_the_helper_and_never_opens_oauth() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
                let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
                let marks = tempfile::tempdir().unwrap();
                let url = refusing_url();

                let running = marks.path().join("running");
                let client = crate::session::mcp_servers::McpClient::new_http(
                    "hh".to_owned(),
                    fuigo_mcp::servers::HttpConfig {
                        url: url.clone(),
                        headers: Vec::new(),
                        local_agent_endpoint: false,
                        bearer_token_file: None,
                        headers_helper: Some(counting_helper(&running)),
                    },
                    None,
                    None,
                );
                actor
                    .mcp_state
                    .lock()
                    .await
                    .owned_clients
                    .insert("hh".to_owned(), std::sync::Arc::new(client));
                let err = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    actor.handle_mcp_auth_trigger("hh", uuid::Uuid::new_v4()),
                )
                .await
                .expect("bounded")
                .unwrap_err();
                assert_eq!(runs(&running), 1, "the helper ran again: {err}");
                assert!(err.contains("headers helper"), "{err}");

                let failed = marks.path().join("failed");
                let mut server = agent_client_protocol::McpServer::Http(
                    agent_client_protocol::McpServerHttp::new("hh2", &url).meta(
                        fuigo_mcp::headers_helper::headers_helper_meta(&counting_helper(&failed)),
                    ),
                );
                crate::util::config::mcp_approvals::set_stamp(
                    &mut server,
                    &crate::util::config::mcp_approvals::AdmissionStamp {
                        key: "user\0hh2".to_owned(),
                        digest: "test".to_owned(),
                        origin: "test".to_owned(),
                        lazy: None,
                        local_share: None,
                        oauth: None,
                    },
                );
                actor.mcp_state.lock().await.configs.push(server);
                let err = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    actor.handle_mcp_auth_trigger("hh2", uuid::Uuid::new_v4()),
                )
                .await
                .expect("bounded")
                .unwrap_err();
                assert_eq!(runs(&failed), 1, "the helper ran: {err}");
                assert!(err.contains("headers helper"), "{err}");
                assert!(
                    !actor.mcp_state.lock().await.auth_required.contains("hh2"),
                    "a failed helper sign-in does not leave an OAuth retry behind"
                );
            })
            .await;
    }

    /// L-260: with no browser here, the session's client gets the consent URL (`authUrl`, `detail` absent) and the
    /// sign-in completes when the user opens it elsewhere.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[serial_test::serial]
    async fn auth_trigger_pushes_the_consent_url_to_the_client() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use crate::session::mcp_oauth::consent_fixture;
        let home = tempfile::tempdir().unwrap();
        let _home = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
        let _browser = fuigo_test_support::EnvGuard::set("BROWSER", "/bin/false");
        tokio::task::LocalSet::new()
            .run_until(async {
                let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
                let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
                let url = consent_fixture::spawn().await;
                let mut server = agent_client_protocol::McpServer::Http(
                    agent_client_protocol::McpServerHttp::new("as1", &url),
                );
                crate::util::config::mcp_approvals::set_stamp(
                    &mut server,
                    &crate::util::config::mcp_approvals::AdmissionStamp {
                        key: "user\0as1".to_owned(),
                        digest: "test".to_owned(),
                        origin: "test".to_owned(),
                        lazy: None,
                        local_share: None,
                        oauth: None,
                    },
                );
                actor.mcp_state.lock().await.configs.push(server);
                let client_side = async {
                    while let Some(msg) = gateway_rx.recv().await {
                        let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = msg else {
                            continue;
                        };
                        let push: serde_json::Value =
                            serde_json::from_str(args.request.params.get()).unwrap();
                        if let Some(auth_url) = push["authUrl"].as_str() {
                            consent_fixture::visit(auth_url);
                            return push;
                        }
                    }
                    unreachable!("the gateway stays open")
                };
                let request_id = uuid::Uuid::new_v4();
                let (result, push) =
                    tokio::time::timeout(std::time::Duration::from_secs(60), async {
                        tokio::join!(
                            actor.handle_mcp_auth_trigger("as1", request_id),
                            client_side
                        )
                    })
                    .await
                    .expect("bounded");
                assert_eq!(push["name"], "as1");
                assert_eq!(push["status"], "needsauth");
                assert_eq!(push["requestId"], request_id.to_string());
                assert!(push.get("detail").is_none(), "{push}");
                // Session-level, so the gateway stamps both prompt keys as an explicit null.
                for key in ["promptId", "originPromptId"] {
                    assert_eq!(
                        push["_meta"].get(key),
                        Some(&serde_json::Value::Null),
                        "{push}"
                    );
                }
                assert!(consent_fixture::signed_in("as1", &url), "{result:?}");
            })
            .await;
    }

    /// The sign-in error says what the helper did this time: a failing helper is not reported as "ran again".
    #[tokio::test]
    async fn auth_trigger_wording_follows_the_helper_outcome() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
                let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
                let client = crate::session::mcp_servers::McpClient::new_http(
                    "hf".to_owned(),
                    fuigo_mcp::servers::HttpConfig {
                        url: refusing_url(),
                        headers: Vec::new(),
                        local_agent_endpoint: false,
                        bearer_token_file: None,
                        headers_helper: Some("exit 1".to_owned()),
                    },
                    None,
                    None,
                );
                actor
                    .mcp_state
                    .lock()
                    .await
                    .owned_clients
                    .insert("hf".to_owned(), std::sync::Arc::new(client));
                let err = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    actor.handle_mcp_auth_trigger("hf", uuid::Uuid::new_v4()),
                )
                .await
                .expect("bounded")
                .unwrap_err();
                assert!(err.contains("headers helper failed"), "{err}");
                assert!(err.contains("headers_helper exited with code 1"), "{err}");
                assert!(!err.contains("ran again"), "{err}");
            })
            .await;
    }
}
#[cfg(test)]
mod stale_generation_init_tests {
    use super::super::support::create_test_actor;
    use agent_client_protocol as acp;

    /// Drain the gateway channel and return the ext-notification methods seen.
    async fn ext_methods(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
    ) -> Vec<String> {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        let mut out = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = msg {
                out.push(args.request.method.to_string());
            }
        }
        out
    }

    /// A registration that outlives a config change must not announce completion for the newer generation.
    /// Observed: `fuigo/mcp_initialized` (clears the pager's "Connecting MCPs" progress) and `mcp_handshakes_done` (releases prefix and rebuild waits).
    #[tokio::test]
    async fn stale_generation_completion_neither_notifies_nor_wakes_waiters() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
                let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
                let generation = {
                    let mut st = actor.mcp_state.lock().await;
                    assert!(st.try_start_init());
                    st.generation()
                };
                let notified = actor.mcp_handshakes_done.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let _ = ext_methods(&mut gateway_rx).await;

                // The stale caller: its generation is not the current one
                let finished = actor
                    .complete_empty_mcp_init(generation.wrapping_sub(1))
                    .await;
                assert!(!finished, "a stale generation must not finish init");
                let methods = ext_methods(&mut gateway_rx).await;
                assert!(
                    !methods.iter().any(|m| m == "fuigo/mcp_initialized"),
                    "stale completion emitted fuigo/mcp_initialized: {methods:?}"
                );
                assert!(
                    tokio::time::timeout(std::time::Duration::from_millis(100), notified.as_mut())
                        .await
                        .is_err(),
                    "stale completion woke mcp_handshakes_done waiters"
                );
                let st = actor.mcp_state.lock().await;
                assert!(
                    st.is_initializing() && !st.has_finished_init(),
                    "the newer init's progress must be left alone"
                );
            })
            .await;
    }

    /// The window AFTER the first generation check: the snapshot refresh awaits, a newer init starts meanwhile, and the older completion
    /// must then neither announce nor wake waiters.
    /// The refresh is suspended deterministically by holding the managed-MCP state lock it takes first.
    #[tokio::test]
    async fn completion_superseded_during_the_snapshot_refresh_neither_notifies_nor_wakes_waiters()
    {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
                let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
                let generation = {
                    let mut st = actor.mcp_state.lock().await;
                    assert!(st.try_start_init());
                    st.generation()
                };
                let notified = actor.mcp_handshakes_done.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let _ = ext_methods(&mut gateway_rx).await;

                let refresh_gate = actor.managed_mcp_handle.lock().await;
                let completion = actor.complete_empty_mcp_init(generation);
                tokio::pin!(completion);
                assert!(
                    futures::poll!(completion.as_mut()).is_pending(),
                    "premise: the completion must be parked in the snapshot refresh, past the first generation check"
                );

                // The newer init: a config change bumps the generation and resets init progress
                let changed = actor.mcp_state.lock().await.update_configs(vec![
                    acp::McpServer::Http(
                        acp::McpServerHttp::new(
                            "newer".to_string(),
                            "https://example.test/newer".to_string(),
                        )
                        .headers(vec![]),
                    ),
                ]);
                assert!(changed, "premise: the config change must advance the generation");
                drop(refresh_gate);

                assert!(!completion.await, "a completion superseded mid-refresh must not report finished");
                let methods = ext_methods(&mut gateway_rx).await;
                assert!(
                    !methods.iter().any(|m| m == "fuigo/mcp_initialized"),
                    "superseded completion emitted fuigo/mcp_initialized: {methods:?}"
                );
                assert!(
                    tokio::time::timeout(std::time::Duration::from_millis(100), notified.as_mut())
                        .await
                        .is_err(),
                    "superseded completion woke mcp_handshakes_done waiters"
                );
            })
            .await;
    }

    /// Positive control for the test above: the current generation does finish, notify and wake.
    #[tokio::test]
    async fn current_generation_completion_notifies_and_wakes_waiters() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
                let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
                let generation = {
                    let mut st = actor.mcp_state.lock().await;
                    assert!(st.try_start_init());
                    st.generation()
                };
                let notified = actor.mcp_handshakes_done.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let _ = ext_methods(&mut gateway_rx).await;

                assert!(actor.complete_empty_mcp_init(generation).await);
                let methods = ext_methods(&mut gateway_rx).await;
                assert!(
                    methods.iter().any(|m| m == "fuigo/mcp_initialized"),
                    "current generation must emit fuigo/mcp_initialized: {methods:?}"
                );
                tokio::time::timeout(std::time::Duration::from_secs(2), notified.as_mut())
                    .await
                    .expect("current generation must wake waiters");
                assert!(actor.mcp_state.lock().await.has_finished_init());
            })
            .await;
    }
}
async fn await_population(
    state: &tokio::sync::Mutex<crate::session::mcp_servers::McpState>,
    generation: u64,
) -> bool {
    let pending = {
        let state = state.lock().await;
        if state.generation() != generation {
            return false;
        }
        state.pending_populations()
    };
    futures::future::join_all(pending.values().map(|done| done.cancelled())).await;
    true
}

async fn announce_mcp_population(
    state: &tokio::sync::Mutex<crate::session::mcp_servers::McpState>,
    gateway: &fuigo_acp_lib::AcpAgentGatewaySender,
    handshakes_done: &tokio::sync::Notify,
    session_id: &str,
    bridge: &fuigo_tools::bridge::ToolBridge,
    generation: u64,
    elapsed: std::time::Duration,
    empty_work: bool,
) -> bool {
    loop {
        let revision = {
            let state = state.lock().await;
            if state.generation() != generation || !state.is_initialized() {
                return false;
            }
            state.tool_snapshot_revision()
        };
        let tool_count = bridge
            .tool_definitions()
            .await
            .iter()
            .filter(|tool| tool.function.name.contains("__"))
            .count();
        let mut state = state.lock().await;
        if state.generation() != generation || !state.is_initialized() {
            return false;
        }
        if revision != state.tool_snapshot_revision() {
            continue;
        }
        let first = state.claim_population_completion(generation);
        let replies = std::mem::take(&mut state.pending_list_replies);
        let count = if empty_work && first && replies == 1 {
            0
        } else {
            tool_count
        };
        for _ in 0..replies {
            emit_initialized(gateway, session_id, count, elapsed);
        }
        if first {
            handshakes_done.notify_waiters();
        }
        return first || replies != 0;
    }
}

fn emit_initialized(
    gateway: &fuigo_acp_lib::AcpAgentGatewaySender,
    session_id: &str,
    tool_count: usize,
    elapsed: std::time::Duration,
) {
    if let Ok(params) = serde_json::value::to_raw_value(&serde_json::json!({
        "sessionId": session_id,
        "mcpToolCount": tool_count,
        "elapsedMs": elapsed.as_millis() as u64,
    })) {
        gateway.forward_fire_and_forget(acp::ExtNotification::new(
            "fuigo/mcp_initialized",
            params.into(),
        ));
    }
}

impl SessionActor {
    /// If initialization is in progress by another task, wait for the next settlement.
    pub(super) async fn wait_for_mcp_initialized(&self) {
        loop {
            let settled = self.mcp_handshakes_done.notified();
            {
                let mcp_state = self.mcp_state.lock().await;
                // R-131 (1), L-265: a server still handshaking whose tools came from the tool cache does not hold the
                // turn. Only while init runs: outside it an empty handshaking set makes the check vacuous.
                if mcp_state.is_initialized()
                    || (mcp_state.is_initializing()
                        && !mcp_state.cached.is_empty()
                        && mcp_state.all_handshaking_cached())
                {
                    return;
                }
                if !mcp_state.is_initializing() {
                    break;
                }
            }
            settled.await;
        }
        self.ensure_mcp_tools_initialized().await;
    }
    /// Register tools from shared (inherited) MCP clients on this session's ToolBridge.
    ///
    /// Shared clients are already connected (Arc-shared from parent).
    /// `get_tool_registrations` reuses the existing transport with no new handshake.
    pub(super) async fn register_shared_client_tools(&self) {
        // F2-SHARE design 2: servers the parent holds through the host's pool, listed through the parent's membership.
        // Boxed: init awaits this inline (before the handshakes), and the session thread's stack is 8 MB.
        Box::pin(self.register_inherited_leases()).await;
        let shared_clients = {
            let st = self.mcp_state.lock().await;
            if st.shared_clients.is_empty() {
                return;
            }
            st.shared_clients
                .iter()
                .map(|(n, c)| (n.clone(), std::sync::Arc::clone(c)))
                .collect()
        };
        self.register_inherited_tools(shared_clients).await;
    }

    async fn register_inherited_with_startup_bound(&self) {
        {
            let state = self.mcp_state.lock().await;
            if state.shared_clients.is_empty() && state.inherited_lease_names().is_empty() {
                return;
            }
        }
        let finished = if let Some(actor) = self.me.upgrade() {
            let mut registration = tokio::task::spawn_local(async move {
                Box::pin(actor.register_shared_client_tools()).await;
            });
            tokio::time::timeout(INHERITED_REGISTER_BOUND, &mut registration)
                .await
                .is_ok()
        } else {
            Box::pin(self.register_shared_client_tools()).await;
            true
        };
        if !finished {
            tracing::warn!(
                session_id = %self.session_info.id.0,
                waited_secs = INHERITED_REGISTER_BOUND.as_secs(),
                "an inherited MCP server did not list its tools in time; the turn starts without them and they follow"
            );
        }
    }

    async fn register_inherited_tools(
        &self,
        shared_clients: Vec<(String, Arc<crate::session::mcp_servers::McpClient>)>,
    ) {
        for (server_name, client) in shared_clients {
            let sequence = {
                let mut state = self.mcp_state.lock().await;
                if !state
                    .get_client(&server_name)
                    .is_some_and(|current| Arc::ptr_eq(current, &client))
                {
                    continue;
                }
                state.start_tool_list(&server_name)
            };
            let idle = client.is_deferred().await;
            let listing = client
                .get_tools_and_registrations(self.mcp_state.clone())
                .await;
            let mut state = self.mcp_state.lock().await;
            if client.is_retired()
                || !state
                    .get_client(&server_name)
                    .is_some_and(|current| Arc::ptr_eq(current, &client))
                || !state.settle_tool_list(&server_name, sequence, listing.is_ok(), false)
            {
                continue;
            }
            let (tools, regs) = match listing {
                Ok(listing) => listing,
                Err(error) => {
                    tracing::warn!(server = %server_name, error = %error.safe_detail(), "Failed to list tools from shared MCP client, skipping");
                    continue;
                }
            };
            if idle {
                state.cached.insert(server_name.clone());
            }
            if !self.has_registered(&server_name, &tools, &regs, &state) {
                let ui_tools = self
                    .replace_server_tools(&server_name, tools, regs, &mut state)
                    .await;
                self.emit_mcp_tools_changed_notifications(ui_tools);
            }
        }
        self.refresh_mcp_snapshot_and_schedule_reminder().await;
    }

    /// Emit per-server `fuigo/mcp/tools_changed` notifications.
    ///
    /// Each emission carries the owning `sessionId` so the pager can route via `find_session_match` instead of falling back to `app.active_view`.
    /// Without that field, a background agent's push would silently land on the foregrounded agent's modal.
    pub(super) fn emit_mcp_tools_changed_notifications(
        &self,
        ui_tools_by_server: std::collections::HashMap<
            String,
            Vec<crate::extensions::mcp::McpToolEntry>,
        >,
    ) {
        let session_id = self.session_id_string();
        for (server_name, tools) in ui_tools_by_server {
            let payload = crate::extensions::mcp::McpToolsChanged {
                session_id: session_id.clone(),
                server_name,
                tools,
            };
            if let Ok(params) = serde_json::value::to_raw_value(&payload) {
                self.notifications
                    .gateway
                    .forward_fire_and_forget(acp::ExtNotification::new(
                        crate::extensions::mcp::mcp_methods::TOOLS_CHANGED,
                        params.into(),
                    ));
            }
        }
    }
    /// Handle explicit auth trigger from the client (fuigo/mcp/auth_trigger).
    ///
    /// Runs force_reauth (browser flow), then re-initializes the server and registers its tools.
    pub(super) async fn handle_mcp_auth_trigger(
        &self,
        server_name: &str,
        request_id: uuid::Uuid,
    ) -> Result<(), String> {
        let (existing_client, id) = {
            let mut state = self.mcp_state.lock().await;
            let id = state.configured_server_id(server_name);
            (state.get_client(server_name).cloned(), id)
        };
        let replaced = !existing_client
            .as_ref()
            .is_some_and(|client| client.has_auth() || client.has_headers_helper());
        let client = if replaced {
            self.rebuild_http_client_with_oauth(server_name, id, McpOauthDiscovery::Network)
                .await?
        } else {
            existing_client.expect("sign-in client")
        };
        let sign_in = async {
            if client.has_headers_helper() {
                let _ = client.take_headers_helper_outcome();
                if let Err(error) = client.recover().await {
                    let reason = error.safe_detail();
                    // Say what the helper did on this attempt.
                    let helper = match client.take_headers_helper_outcome() {
                        None => "the headers helper did not run",
                        Some(Err(_)) => "the headers helper failed",
                        Some(Ok(())) => "the headers helper ran again",
                    };
                    return Err(format!(
                        "Sign-in failed for MCP server '{server_name}' ({helper}): {reason}"
                    ));
                }
            } else if let Err(reason) = fuigo_mcp::oauth::with_auth_url_sink(
                self.auth_url_sink(server_name, request_id),
                client.force_reauth_with_reason(true),
            )
            .await
            {
                // P151: the editor/TUI gets the reason (a refused token endpoint, a refused redirect, ...), not only the log.
                return Err(format!(
                    "Authentication failed for MCP server '{server_name}': {reason}"
                ));
            }
            Ok(())
        };
        let signed_in = tokio::select! {
            biased;
            _ = client.retired() => return Err(format!("MCP server '{server_name}' changed during sign-in")),
            result = sign_in => result,
        };
        if let Err(error) = signed_in {
            if replaced {
                self.settle_replaced_initial_list(server_name, &client)
                    .await;
            }
            return Err(error);
        }
        let sequence = {
            let mut state = self.mcp_state.lock().await;
            if !state
                .get_client(server_name)
                .is_some_and(|current| Arc::ptr_eq(current, &client))
            {
                return Err(format!("MCP server '{server_name}' changed during sign-in"));
            }
            state.start_tool_list(server_name)
        };
        let (tools, registrations) = match client
            .get_tools_and_registrations(Arc::clone(&self.mcp_state))
            .await
        {
            Ok(listing) => listing,
            Err(error) => {
                if replaced {
                    self.settle_replaced_initial_list(server_name, &client)
                        .await;
                }
                return Err(format!(
                    "Failed to get tools after auth: {}",
                    error.safe_detail()
                ));
            }
        };
        let mcp_state = self.mcp_state.lock().await;
        if !mcp_state
            .get_client(server_name)
            .is_some_and(|current| Arc::ptr_eq(current, &client))
        {
            return Err(format!("MCP server '{server_name}' changed during sign-in"));
        }
        self.register_live_tools(
            server_name,
            &client,
            sequence,
            tools,
            registrations,
            mcp_state,
        )
        .await;
        self.refresh_mcp_snapshot_and_schedule_reminder().await;
        self.refresh_goal_harness_enabled().await;
        tracing::info!(
            server = server_name,
            "MCP server authenticated and tools registered via auth_trigger"
        );
        Ok(())
    }
    /// L-260: pushes a running sign-in's consent URL to the client.
    fn auth_url_sink(
        &self,
        server_name: &str,
        request_id: uuid::Uuid,
    ) -> fuigo_mcp::oauth::AuthUrlSink {
        let gateway = self.notifications.gateway.clone();
        let session_id = self.session_info.id.0.to_string();
        let server_name = server_name.to_owned();
        Box::new(move |url| {
            push_auth_url_status(&gateway, &session_id, &server_name, url, request_id)
        })
    }
    async fn rebuild_http_client_with_oauth(
        &self,
        server_name: &str,
        expected_id: Option<u64>,
        discovery: McpOauthDiscovery,
    ) -> Result<std::sync::Arc<crate::session::mcp_servers::McpClient>, String> {
        let (server_config, meta_config, event_tx, id, incumbent) = {
            let mut mcp_state = self.mcp_state.lock().await;
            let server_config = mcp_state
                .configs
                .iter()
                .find(|c| crate::session::mcp_servers::mcp_server_name(c) == server_name)
                .cloned()
                .ok_or_else(|| format!("MCP server '{}' not found in config", server_name))?;
            match &server_config {
                acp::McpServer::Http(_) | acp::McpServer::Sse(_) => {}
                _ => {
                    return Err(format!("MCP server '{}' does not use OAuth", server_name));
                }
            }
            let meta_config = mcp_state.meta_config_map.get(server_name).cloned();
            let event_tx = mcp_state.client_event_tx();
            let id = mcp_state
                .configured_server_id(server_name)
                .expect("configured server");
            if Some(id) != expected_id {
                return Err(format!("MCP server '{server_name}' changed during sign-in"));
            }
            let incumbent = mcp_state
                .get_client(server_name)
                .map(|client| client.client_id());
            (server_config, meta_config, event_tx, id, incumbent)
        };
        let cwd: &std::path::Path = &self.session_info.cwd_path();
        let session_id = self.session_info.id.0.as_ref();
        let event_writer = self.events.writer();
        let ctx = crate::session::mcp_servers::McpSpawnCtx::for_session(
            session_id,
            &event_writer,
            crate::session::mcp_servers::OauthInteractivity::Interactive,
            self.tool_context.process_scope.as_ref(),
        )
        .with_oauth_discovery(discovery)
        .with_server_scopes(
            &*self.mcp_state.lock().await,
            &std::collections::HashMap::from([(server_name.to_owned(), id)]),
        );
        let new_client = crate::session::mcp_oauth::prepare_oauth_client(
            &server_config,
            cwd,
            meta_config.as_ref(),
            &self.rebuild_spec.compat,
            discovery,
            &ctx,
        )
        .await?;
        if let Some(tx) = event_tx {
            new_client.set_event_tx(Some(tx));
        }
        attach_elicitation_tx(&*self.mcp_state.lock().await, &new_client);
        let arc = std::sync::Arc::new(new_client);
        {
            let mut mcp_state = self.mcp_state.lock().await;
            if mcp_state.server_id(server_name) != Some(id)
                || mcp_state
                    .get_client(server_name)
                    .map(|client| client.client_id())
                    != incumbent
            {
                return Err(format!("MCP server '{server_name}' changed during sign-in"));
            }
            if let Some(old) = mcp_state
                .owned_clients
                .insert(server_name.to_string(), arc.clone())
            {
                old.invalidate_client();
            }
            // The replacement owns sign-in, even while its first list is pending.
            if arc.has_auth() {
                mcp_state.record_init_failure(server_name, true, None);
            }
        }
        tracing::info!(
            server = server_name,
            discovery = ?discovery,
            "Rebuilt MCP HTTP client with OAuth manager"
        );
        Ok(arc)
    }
    pub(super) async fn retry_auth_required_servers(&self) {
        let servers_to_retry: Vec<_> = {
            let mut state = self.mcp_state.lock().await;
            let names: Vec<_> = state.auth_required.iter().cloned().collect();
            names
                .into_iter()
                .map(|name| (state.configured_server_id(&name), name))
                .collect()
        };
        if servers_to_retry.is_empty() {
            return;
        }
        let mut recovered = false;
        for (id, server_name) in &servers_to_retry {
            let existing = {
                let state = self.mcp_state.lock().await;
                if state.server_id(server_name) != *id {
                    continue;
                }
                state.get_client(server_name).cloned()
            };
            let (client, replaced) = match existing {
                Some(c) if c.has_auth() => {
                    if !c.try_reauth_from_disk().await {
                        continue;
                    }
                    (c, false)
                }
                _ => {
                    match self
                        .rebuild_http_client_with_oauth(server_name, *id, McpOauthDiscovery::Disk)
                        .await
                    {
                        Ok(c) => (c, true),
                        Err(_) => {
                            tracing::debug!(
                                server = server_name.as_str(),
                                "retry_auth_required: no stored-credential rebuild"
                            );
                            continue;
                        }
                    }
                }
            };
            let sequence = {
                let mut state = self.mcp_state.lock().await;
                if !state
                    .get_client(server_name)
                    .is_some_and(|current| Arc::ptr_eq(current, &client))
                {
                    continue;
                }
                state.start_tool_list(server_name)
            };
            let mcp_state_arc = self.mcp_state.clone();
            // `get_tool_registrations` bounds itself (handshake worst case + the first
            // `tools/list`). Only the client knows whether a probe phase, a protocol-version
            // fallback or an OAuth refresh retry are in play, so a `startup_timeout_sec`-derived
            // wrapper here would cut a legitimate handshake short.
            let (tools, registrations) =
                match client.get_tools_and_registrations(mcp_state_arc).await {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::debug!(
                            server = server_name.as_str(),
                            error = %e.safe_detail(),
                            "retry_auth_required: handshake still failing"
                        );
                        if replaced {
                            self.settle_replaced_initial_list(server_name, &client)
                                .await;
                        }
                        continue;
                    }
                };
            let mcp_state = self.mcp_state.lock().await;
            self.register_live_tools(
                server_name,
                &client,
                sequence,
                tools,
                registrations,
                mcp_state,
            )
            .await;
            tracing::info!(
                server = server_name.as_str(),
                "MCP server recovered via retry_auth_required (tokens found on disk)"
            );
            recovered = true;
        }
        if recovered {
            self.refresh_mcp_snapshot_and_schedule_reminder().await;
        }
    }
    /// The OAuth config map every spawn path must use.
    /// It merges the config file's own OAuth settings with plugin-provided OAuth (client IDs, callbacks) for plugin MCP servers.
    /// Both initial init and the unreachable respawn share it, so a recovered plugin server keeps its OAuth identity.
    pub(super) fn spawn_oauth_config_map(
        &self,
        cwd: &std::path::Path,
        active: &[acp::McpServer],
    ) -> crate::util::config::McpOAuthConfigMap {
        // MC-03 (Grok Low): a covered server connects with its admitted OAuth and ignores this map, so the config walk
        // is needed only when some active server is uncovered.
        let (disk_servers, mut oauth_config_map) = if active
            .iter()
            .all(|s| crate::util::config::mcp_approvals::read_stamp(s).is_some())
        {
            Default::default()
        } else {
            crate::util::config::load_mcp_servers_with_oauth(cwd, &self.rebuild_spec.compat)
        };
        // P133: a setting configured for one destination is not handed to a same-named server elsewhere.
        crate::session::managed_mcp::retain_oauth_for_same_destination(
            &mut oauth_config_map,
            &disk_servers,
            active,
        );
        let plugin_registry_snapshot = self.plugin_registry.borrow().clone();
        let (plugin_servers, mut plugin_oauth) =
            crate::session::managed_mcp::collect_plugin_servers_and_oauth_configs(
                plugin_registry_snapshot.as_deref(),
            );
        // P136: a plugin's setting, too, goes only to the definition it was configured with.
        crate::session::managed_mcp::retain_oauth_for_same_destination(
            &mut plugin_oauth,
            &plugin_servers,
            active,
        );
        let toml_mcp_names = crate::util::config::all_toml_mcp_server_names(cwd);
        crate::session::managed_mcp::merge_plugin_oauth_into(
            &mut oauth_config_map,
            plugin_oauth,
            &toml_mcp_names,
        );
        oauth_config_map
    }
    pub(super) async fn discover_idle_mcp(&self) {
        let _ = tokio::time::timeout(
            INHERITED_REGISTER_BOUND,
            self.recover_mcp_servers(None, false),
        )
        .await;
    }

    pub(super) async fn renew_mcp_recovery(&self) {
        self.recover_mcp_servers(None, true).await;
    }

    pub(super) async fn call_mcp_tool(
        &self,
        server_name: &str,
        server_url: Option<&str>,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<crate::extensions::mcp::McpCallResponse, String> {
        use crate::extensions::mcp::{call_mcp_tool, call_mcp_tool_for};
        if server_url.is_some() {
            return call_mcp_tool(
                &self.mcp_state,
                server_name,
                server_url,
                tool_name,
                arguments,
            )
            .await;
        }
        let id = self.mcp_state.lock().await.server_id(server_name);
        self.recover_mcp_servers(Some(server_name), false).await;
        call_mcp_tool_for(&self.mcp_state, server_name, id, tool_name, arguments)
            .await
            .map_err(|error| error.to_string())
    }

    pub(super) async fn recover_mcp_servers(&self, only: Option<&str>, renew: bool) {
        use fuigo_mcp::servers::LivenessCheck;
        let has_pool = self.share_pool().is_some();
        let auto_restart = (renew || has_pool)
            && tokio::task::spawn_blocking(super::mcp_share::auto_restart)
                .await
                .unwrap_or(false);
        let shared = auto_restart && has_pool;
        let pending = {
            let mut state = self.mcp_state.lock().await;
            if state.client_event_tx().is_none() {
                return;
            }
            if renew && auto_restart {
                state.renew_unreachable_spawns();
            }
            let mut pending = Vec::new();
            for (name, id) in state.server_ids() {
                if only.is_some_and(|target| {
                    target != name.as_str() || state.get_client(&name).is_some()
                }) {
                    continue;
                }
                if let Some(done) = state.pending_population(&name) {
                    if renew || !state.is_server_handshaking(&name) {
                        pending.push(done);
                    }
                    continue;
                }
                let client = state.owned_clients.get(&name).cloned();
                let (list, share_claim) = if let Some(client) = &client {
                    let list = !state.listed_tools.contains_key(&name)
                        && ((!renew && client.starts_on_first_use())
                            || client.liveness_check().await == LivenessCheck::Healthy);
                    if only.is_some()
                        || (!renew && state.relist_tx.is_none())
                        || !(list
                            || (renew
                                && auto_restart
                                && (client.is_http() || client.starts_on_first_use())))
                    {
                        continue;
                    }
                    (list, None)
                } else {
                    if !shared {
                        continue;
                    }
                    let Some((_, claim)) = state.claim_share_retry(&name, renew) else {
                        continue;
                    };
                    (false, Some(claim))
                };
                let done = state.start_population_work(&name, false);
                pending.push(done.clone());
                let me = self.me.clone();
                tokio::task::spawn_local(async move {
                    let _done = done.clone().drop_guard();
                    let _claim = share_claim;
                    let Some(actor) = me.upgrade() else { return };
                    tokio::select! {
                        biased;
                        _ = done.cancelled() => (),
                        _ = async {
                            let Some(client) = client else {
                                actor.recover_shared(&name, id, renew).await;
                                return;
                            };
                            let enabled = if list {
                                false
                            } else if client.is_http() {
                                actor.is_http_server_configured(&name).await
                            } else {
                                actor.is_stdio_server_configured(&name).await
                            };
                            if (list || (enabled && client.renew_transport_retry().await))
                                && client.ensure_initialized().await.is_ok()
                            {
                                actor.register_recovered_mcp(&name, id, &client, None).await;
                            }
                        } => (),
                    }
                });
            }
            pending
        };
        futures::future::join_all(pending.iter().map(|done| done.cancelled())).await;
    }

    pub(super) async fn retry_unreachable_servers(&self) {
        let (attempts, meta_config_map, configs, server_ids, incumbents) = {
            let mut state = self.mcp_state.lock().await;
            let attempts = state.take_unreachable_retry_candidates();
            let configs: Vec<acp::McpServer> = state
                .configs
                .iter()
                .filter(|c| attempts.iter().any(|(n, _)| n == mcp_server_name(c)))
                .cloned()
                .collect();
            let incumbents: std::collections::HashMap<_, _> = attempts
                .iter()
                .map(|(name, _)| {
                    (
                        name.clone(),
                        state.get_client(name).map(|client| client.client_id()),
                    )
                })
                .collect();
            (
                attempts,
                state.meta_config_map.clone(),
                configs,
                state.server_ids(),
                incumbents,
            )
        };
        if attempts.is_empty() || configs.is_empty() {
            return;
        }
        let attempt_tokens: std::collections::HashMap<String, u64> = attempts.into_iter().collect();
        let mut unsettled: std::collections::HashMap<String, u64> = attempt_tokens.clone();
        tracing::info!(
            servers = ?attempt_tokens.keys().collect::<Vec<_>>(),
            "Retrying spawn of unreachable MCP servers"
        );
        let cwd: &std::path::Path = &self.session_info.cwd_path();
        let oauth_config_map = self.spawn_oauth_config_map(cwd, &configs);
        let spawn_writer = self.events.writer();
        let ctx = crate::session::mcp_servers::McpSpawnCtx::for_session(
            self.session_info.id.0.as_ref(),
            &spawn_writer,
            OauthInteractivity::from_non_interactive(self.attach_non_interactive.get()),
            self.tool_context.process_scope.as_ref(),
        );
        let launches = crate::session::mcp_admission::admit_installed(&configs);
        let ctx = ctx
            .with_deferred_check(self.stdio_start_check(&launches))
            .with_server_scopes(&*self.mcp_state.lock().await, &server_ids);
        let results = crate::session::mcp_servers::start_mcp_servers(
            launches,
            Some(cwd),
            &meta_config_map,
            &oauth_config_map,
            &ctx,
        )
        .await;
        let mut recovered = false;
        for result in results {
            match result {
                Ok(client) => {
                    let server_name = client.server_name().to_string();
                    let Some(&token) = attempt_tokens.get(&server_name) else {
                        continue;
                    };
                    unsettled.remove(&server_name);
                    let sequence = {
                        let mut state = self.mcp_state.lock().await;
                        if state.server_id(&server_name) != server_ids.get(&server_name).copied() {
                            continue;
                        }
                        state.note_starting_client(&client);
                        if let Some(tx) = state.client_event_tx() {
                            client.set_event_tx(Some(tx));
                        }
                        attach_elicitation_tx(&state, &client);
                        state.start_tool_list(&server_name)
                    };
                    let arc = std::sync::Arc::new(client);
                    // Bounded inside `get_tool_registrations`; see the note on the retry_auth_required path.
                    let (tools, registrations) = match arc
                        .get_tools_and_registrations(self.mcp_state.clone())
                        .await
                    {
                        Ok(r) => r,
                        Err(e) => {
                            tracing::debug!(
                                server = server_name.as_str(),
                                error = %e.safe_detail(),
                                "retry_unreachable: handshake still failing"
                            );
                            self.settle_failed_unreachable_attempt(
                                &server_name,
                                token,
                                &e,
                                Some(arc.clone()),
                            )
                            .await;
                            continue;
                        }
                    };
                    let _ = arc
                        .arm_liveness_watcher(fuigo_mcp::liveness::DEFAULT_POLL_INTERVAL)
                        .await;
                    let mut mcp_state = self.mcp_state.lock().await;
                    if mcp_state
                        .get_client(&server_name)
                        .map(|client| client.client_id())
                        != incumbents[&server_name]
                        || !mcp_state.finish_unreachable_attempt(&server_name, token)
                    {
                        tracing::info!(
                            server = server_name.as_str(),
                            "retry_unreachable: attempt token stale; discarding client"
                        );
                        continue;
                    }
                    if let Some(old) = mcp_state
                        .owned_clients
                        .insert(server_name.clone(), arc.clone())
                    {
                        old.invalidate_client();
                    }
                    self.register_live_tools(
                        &server_name,
                        &arc,
                        sequence,
                        tools,
                        registrations,
                        mcp_state,
                    )
                    .await;
                    tracing::info!(
                        server = server_name.as_str(),
                        "MCP server recovered via retry_unreachable (respawn succeeded)"
                    );
                    recovered = true;
                }
                Err(e) => {
                    let Some(sname) = e.server_name().map(str::to_string) else {
                        continue;
                    };
                    let Some(&token) = attempt_tokens.get(&sname) else {
                        continue;
                    };
                    unsettled.remove(&sname);
                    tracing::debug!(
                        server = sname.as_str(),
                        error = %e.safe_detail(),
                        "retry_unreachable: spawn still failing"
                    );
                    self.settle_failed_unreachable_attempt(&sname, token, &e, None)
                        .await;
                }
            }
        }
        for (name, token) in unsettled {
            tracing::debug!(
                server = name.as_str(),
                "retry_unreachable: spawn produced no attributable result"
            );
            self.mcp_state
                .lock()
                .await
                .settle_unreachable_attempt_failed(
                    &name,
                    token,
                    "respawn attempt produced no attributable result".to_string(),
                );
        }
        if recovered {
            self.refresh_mcp_snapshot_and_schedule_reminder().await;
        }
    }
    /// Settle a failed respawn attempt by error class:
    /// - An auth rejection hands off to the auth-required flow, keeping the fresh client (when one exists) for its recovery paths.
    /// - A transient connectivity failure stays on the cooldown-gated retry schedule.
    ///   These are typed `Unreachable` / `Timeout`, or a transport-level handshake error like connection refused or reset.
    /// - Anything else (protocol rejection, malformed `tools/list`, redirect loops) is a terminal init failure.
    ///   It is recorded as `Unavailable` and never automatically respawned again.
    ///
    /// Every transition is token-gated: a stale attempt records nothing.
    async fn settle_failed_unreachable_attempt(
        &self,
        server_name: &str,
        token: u64,
        error: &crate::session::mcp_servers::McpError,
        client_for_auth: Option<std::sync::Arc<crate::session::mcp_servers::McpClient>>,
    ) {
        let detail = || error.safe_detail();
        let mut state = self.mcp_state.lock().await;
        if error.is_auth_rejection() {
            if !state.settle_unreachable_attempt_unretryable(server_name, token) {
                return;
            }
            if let Some(client) = client_for_auth {
                state.owned_clients.insert(server_name.to_string(), client);
            }
            state.clear_init_failed(server_name);
            state.record_init_failure(server_name, true, None);
        } else if error.is_transient_connectivity() {
            state.settle_unreachable_attempt_failed(server_name, token, detail());
        } else {
            if !state.settle_unreachable_attempt_unretryable(server_name, token) {
                return;
            }
            state.record_init_failure(server_name, false, Some(detail()));
        }
    }
    /// Refresh the MCP tool/search snapshot from current tool bridge state.
    /// Called after MCP init and after auth_trigger/retry recovers new servers.
    ///
    /// This updates the model-visible MCP snapshot and marks reminder emission dirty.
    /// `maybe_inject_mcp_reminder` can then inject the next `<system-reminder>` at a turn boundary.
    /// The `search_tool` description itself stays static (cacheable).
    pub(super) async fn refresh_mcp_snapshot_and_schedule_reminder(&self) {
        let disabled_gateway_tools =
            crate::util::config::get_all_mcp_disabled_tools(&self.session_info.cwd_path());
        self.refresh_mcp_snapshot_and_schedule_reminder_with_disabled(&disabled_gateway_tools)
            .await;
    }
    pub(super) async fn refresh_mcp_snapshot_and_schedule_reminder_with_disabled(
        &self,
        disabled_gateway_tools: &std::collections::HashMap<
            String,
            std::collections::HashSet<String>,
        >,
    ) {
        let mcp_initialized = self.mcp_state.lock().await.is_initialized();
        let bridge = self.tool_bridge_handle();
        refresh_mcp_snapshot_and_schedule_reminder_with(
            bridge,
            Arc::clone(&self.mcp_state),
            self.managed_mcp_handle.clone(),
            self.tool_metadata_snapshot.clone(),
            Arc::clone(&self.mcp_reminder_dirty),
            mcp_initialized,
            disabled_gateway_tools,
            self.cursor_mcps_root(),
        )
        .await;
    }
    /// This build never writes descriptor files, so this is always `None`.
    fn cursor_mcps_root(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// Snapshot both MCP and skill announcement tracking state and send it to the persistence channel for atomic write to `announcement_state.json`.
    ///
    /// Called after MCP fingerprint changes, skill update effects, and compaction so that resumed sessions start with accurate tracking state.
    pub(super) async fn persist_announcement_state(&self) {
        let skill_names = self.tool_bridge_handle().get_announced_skill_names().await;
        let (mcp_server_fingerprints, announced_failed) = {
            let announced = self.mcp_announcements.lock();
            (
                crate::session::announcement_state::to_persisted_fingerprints(
                    &announced.fingerprints,
                ),
                announced.persisted_failed(),
            )
        };
        let state = crate::session::announcement_state::AnnouncementState {
            mcp_server_fingerprints,
            announced_skill_names: skill_names,
            announced_failed_servers: announced_failed,
        };
        let _ = self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::AnnouncementState(state));
    }
    /// Inject an MCP server system-reminder if the set changed since the last announcement.
    /// Skips if not dirty.
    /// The dirty flag is cleared up front so a cancelled run degrades to a missed (re-triggerable) injection, never an in-session duplicate.
    /// A cancel between the push and the trailing persist can still yield one duplicate after a crash-resume, the benign direction of the tradeoff.
    ///
    /// Connected servers are deduped by fingerprint, failed servers by episode (see [`crate::session::announcement_state::McpAnnounced`]).
    ///
    /// Called at turn-start (`handle_prompt`) and inside the agentic loop (before `build_request`).
    /// Mid-turn MCP connections (Progressive mode) are thus announced before the model's next inference call.
    ///
    /// Suppressed when the active template manages MCP context elsewhere.
    /// The dirty flag is still cleared.
    pub(super) async fn maybe_inject_mcp_reminder(&self) {
        self.reconcile_inherited_servers().await;
        if !self
            .mcp_reminder_dirty
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        // While servers are still connecting, or a restored set has not resolved yet, the live list is incomplete: a
        // reminder now would call a reconnecting server disconnected. Stay armed and decide once init has settled.
        let has_restored_fingerprints = !self.mcp_announcements.lock().fingerprints.is_empty();
        let has_live_servers = !self.connected_server_summaries().is_empty();
        {
            let mcp_state = self.mcp_state.lock().await;
            let has_pending_servers =
                !mcp_state.configs.is_empty() || !mcp_state.pending_acp_server_names().is_empty();
            let has_settled_failure =
                !mcp_state.init_failed.is_empty() || !mcp_state.auth_required.is_empty();
            let is_unresolved_restore =
                !has_settled_failure && !has_live_servers && has_restored_fingerprints;
            if has_pending_servers
                && !mcp_state.is_initialized()
                && (mcp_state.is_initializing() || is_unresolved_restore)
            {
                return;
            }
        }
        use fuigo_tools::implementations::search_tool::fingerprint_servers;
        self.mcp_reminder_dirty
            .store(false, std::sync::atomic::Ordering::Relaxed);
        struct RearmOnDrop<'a>(Option<&'a std::sync::atomic::AtomicBool>);
        impl Drop for RearmOnDrop<'_> {
            fn drop(&mut self) {
                if let Some(dirty) = self.0.take() {
                    dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        let mut rearm_on_drop = RearmOnDrop(Some(&self.mcp_reminder_dirty));
        let server_summaries = self.connected_server_summaries();
        let new_fingerprints = fingerprint_servers(&server_summaries);
        let (currently_failed, unconnected_configured) = {
            let mcp_state = self.mcp_state.lock().await;
            let connected_names: std::collections::HashSet<&str> =
                server_summaries.iter().map(|s| s.name.as_str()).collect();
            classify_failed_servers(&mcp_state, &connected_names)
        };
        let hint = self.rendered_mcp_hint().await;
        let announcements_changed = self.latch_and_push_mcp_reminder(
            &server_summaries,
            new_fingerprints,
            currently_failed,
            &unconnected_configured,
            hint.as_deref(),
        );
        rearm_on_drop.0 = None;
        if announcements_changed {
            self.persist_announcement_state().await;
        }
    }
    /// Latch fingerprints and failure episodes under one lock and push the resulting reminder, if any.
    /// The single lock scope means a concurrent persist cannot snapshot half an update.
    /// Returns whether the announced state changed (the caller persists on change).
    ///
    /// Deliberately sync: a latched episode announces exactly once, so no await point may separate the latch from the push.
    /// A future dropped there by a turn cancel would swallow the announcement for good.
    fn latch_and_push_mcp_reminder(
        &self,
        server_summaries: &[fuigo_tools::types::tool_index::ServerSummary],
        new_fingerprints: std::collections::HashMap<
            String,
            fuigo_tools::implementations::search_tool::ServerFingerprint,
        >,
        currently_failed: Vec<crate::session::announcement_state::FailedServer>,
        unconnected_configured: &std::collections::HashSet<String>,
        hint: Option<&str>,
    ) -> bool {
        use fuigo_tools::implementations::search_tool::{
            build_delta_reminder, build_server_reminder,
        };
        let (mut reminder_text, announcements_changed, to_announce) = {
            let mut announced = self.mcp_announcements.lock();
            let text = match self.mcp_reminder_mode {
                McpReminderMode::Delta => {
                    build_delta_reminder(&announced.fingerprints, server_summaries)
                }
                McpReminderMode::Full => {
                    if announced.fingerprints == new_fingerprints {
                        None
                    } else if server_summaries.is_empty() {
                        Some("All MCP servers have disconnected.".to_string())
                    } else {
                        build_server_reminder(server_summaries)
                    }
                }
            };
            let fingerprints_changed = announced.fingerprints != new_fingerprints;
            if fingerprints_changed {
                announced.fingerprints = new_fingerprints;
            }
            let (to_announce, failed_changed) =
                announced.note_failures(currently_failed, unconnected_configured);
            (text, fingerprints_changed || failed_changed, to_announce)
        };
        let has_failed = !to_announce.is_empty();
        if has_failed {
            reminder_text
                .get_or_insert_with(String::new)
                .push_str(&render_failed_section(&to_announce));
        }
        if let (Some(text), Some(hint)) = (reminder_text.as_mut(), hint) {
            text.push_str(hint);
        }
        if let Some(text) = reminder_text {
            self.push_system_reminder(&text);
            tracing::info!(
                servers = server_summaries.len(),
                has_failed,
                mode = ?self.mcp_reminder_mode,
                "Injected MCP server system-reminder"
            );
        } else {
            tracing::debug!(
                servers = server_summaries.len(),
                "MCP servers unchanged, skipping reminder injection"
            );
        }
        announcements_changed
    }
    /// Re-arm failure announcements after an event that dropped reminders from context (compaction, rewind).
    /// Clears the announced episodes and marks the reminder dirty so the next injection re-announces servers that are still down.
    /// Persists the cleared tracking so a resume starts from it.
    ///
    /// Connected fingerprints stay latched.
    /// Compaction carries the listing in its context.
    /// A rewind's kept prefix usually retains the initial listing, so clearing would inject a duplicate.
    /// Connected tools remain visible in the tool definitions regardless.
    pub(crate) async fn rearm_failed_server_announcements(&self) {
        self.mcp_announcements.lock().rearm_failed();
        self.mcp_reminder_dirty
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.persist_announcement_state().await;
    }
    pub(crate) async fn is_stdio_server_configured(&self, server: &str) -> bool {
        self.enabled_stdio_state(server).await.is_some()
    }

    /// Keep the config locked from the live check through publication of a recovery.
    async fn enabled_stdio_state(
        &self,
        server: &str,
    ) -> Option<tokio::sync::MutexGuard<'_, crate::session::mcp_servers::McpState>> {
        let state = self.mcp_state.lock().await;
        let config = state
            .configs
            .iter()
            .find(|c| matches!(c, acp::McpServer::Stdio(s) if s.name == server))?;
        let id = state.server_id(server)?;
        let launches = crate::session::mcp_admission::admit_installed(std::slice::from_ref(config));
        let check = self.stdio_start_check(&launches);
        let name = server.to_owned();
        drop(state);
        if !tokio::task::spawn_blocking(move || check(&name).is_none())
            .await
            .ok()?
        {
            return None;
        }
        let state = self.mcp_state.lock().await;
        (state.server_id(server) == Some(id)).then_some(state)
    }
    /// HTTP analog of [`Self::is_stdio_server_configured`]: `true` iff `server` has an enabled `Http` / `Sse` config entry.
    /// Gates [`crate::session::mcp_restart::maybe_schedule_http_recovery`].
    pub(crate) async fn is_http_server_configured(&self, server: &str) -> bool {
        let mcp_state = self.mcp_state.lock().await;
        let is_http_in_configs = mcp_state
            .configs
            .iter()
            .any(|c| {
                matches!(
                c,
                acp::McpServer::Http(acp::McpServerHttp { name, .. }) | acp::McpServer::Sse(acp::McpServerSse { name, .. }) if name == server
            )
            });
        if !is_http_in_configs {
            return false;
        }
        drop(mcp_state);
        let cwd: &std::path::Path = &self.session_info.cwd_path();
        let disabled = crate::util::config::disabled_mcp_server_names(cwd);
        !disabled.contains(server)
    }
    /// Recover a dead HTTP client in place via [`McpClient::recover`] (reset, re-handshake, restart the liveness watcher).
    /// Unlike [`Self::respawn_stdio`] the existing `Arc<McpClient>` is kept, so its tools stay valid.
    /// `ensure_initialized` emits the status, so this emits none.
    ///
    /// Post-handshake TOCTOU re-check: `ensure_initialized` can take several seconds.
    /// During that window a `ConfigRemoved` / toggle-off can evict or replace this client (the dispatcher evicts HTTP clients on `ConfigRemoved`).
    /// If the looked-up client is no longer the live, enabled entry, tear down the watcher we just restarted.
    /// Report the race instead of a false success on a detached client.
    pub(crate) async fn reset_http_client(&self, server: &str) -> Result<(), String> {
        let client = {
            let mcp_state = self.mcp_state.lock().await;
            mcp_state.get_client(server).cloned()
        };
        let Some(client) = client else {
            return Err(format!("no client for server '{server}'"));
        };
        if !client.is_http() {
            return Err(format!("server '{server}' is not an HTTP client"));
        }
        if !client.is_healthy().await {
            client
                .service_for_call()
                .await
                .map_err(|e| e.safe_detail())?;
        }
        let still_current = {
            let mcp_state = self.mcp_state.lock().await;
            mcp_state
                .get_client(server)
                .is_some_and(|c| std::sync::Arc::ptr_eq(c, &client))
        };
        if !still_current || !self.is_http_server_configured(server).await {
            client.set_liveness_handle(None);
            return Err(format!(
                "server '{server}' was removed or disabled during HTTP recovery"
            ));
        }
        Ok(())
    }
    /// Unregister `server`'s tools from the bridge after stdio restart exhaustion, so the model stops calling a now-absent client.
    /// `false`, and nothing is dropped, when a config change gave `server` a new client meanwhile.
    pub(crate) async fn unregister_server_tools(&self, server: &str) -> bool {
        let st = self.mcp_state.lock().await;
        if st.shared_lease(server).is_some() || st.owned_clients.contains_key(server) {
            return false;
        }
        let prefix = format!(
            "{}{}",
            server,
            crate::session::mcp_servers::MCP_TOOL_NAME_DELIMITER
        );
        let removed = self
            .agent
            .borrow()
            .tool_bridge()
            .unregister_tools_by_prefix(&prefix);
        if removed > 0 {
            tracing::info!(
                server = %server,
                tools_removed = removed,
                "unregistered tools for MCP server after auto-restart exhaustion",
            );
        }
        true
    }
    pub(crate) async fn respawn_stdio(
        &self,
        server: &str,
        id: Option<u64>,
    ) -> Result<Option<McpClientEvent>, String> {
        let defer_notice = id.is_some();
        let id = match id {
            Some(id) => id,
            None => self
                .mcp_state
                .lock()
                .await
                .server_id(server)
                .ok_or_else(|| format!("no stdio config entry for server '{server}'"))?,
        };
        let _done = loop {
            let mut state = self.mcp_state.lock().await;
            if state.server_id(server) != Some(id) {
                return Err(format!(
                    "config for server '{server}' changed before respawn"
                ));
            }
            let Some(pending) = state.pending_population(server) else {
                break state.start_population_work(server, false).drop_guard();
            };
            drop(state);
            pending.cancelled().await;
        };
        self.recover_private_stdio(server, id, defer_notice).await
    }

    pub(super) async fn recover_private_stdio(
        &self,
        server: &str,
        id: u64,
        defer_notice: bool,
    ) -> Result<Option<McpClientEvent>, String> {
        let client = self
            .start_private_stdio(server, id, defer_notice)
            .await
            .map_err(|e| match e {
                fuigo_mcp::servers::McpError::ClientError(reason) => reason,
                e => e.safe_detail(),
            })?;
        let mut notice = None;
        self.register_recovered_mcp(server, id, &client, defer_notice.then_some(&mut notice))
            .await;
        if client.liveness_check().await == fuigo_mcp::servers::LivenessCheck::TransportClosed {
            let mut state = self.mcp_state.lock().await;
            if state.server_id(server) == Some(id)
                && state
                    .owned_clients
                    .get(server)
                    .is_some_and(|c| Arc::ptr_eq(c, &client))
            {
                client.set_liveness_handle(None);
                state.owned_clients.remove(server);
            }
            return Err("the server exited before answering".to_owned());
        }
        Ok(defer_notice.then(|| {
            client.owned_event(McpClientEvent::ToolsAvailable {
                server: server.to_owned(),
                notice,
            })
        }))
    }

    pub(super) async fn start_private_stdio(
        &self,
        server: &str,
        id: u64,
        defer_notice: bool,
    ) -> Result<Arc<crate::session::mcp_servers::McpClient>, fuigo_mcp::servers::McpError> {
        use fuigo_mcp::servers::McpError::ClientError;
        let (server_config, meta_config, event_tx) = {
            let state = self.mcp_state.lock().await;
            if state.server_id(server) != Some(id)
                || state.shared_lease(server).is_some()
                || state.owned_clients.contains_key(server)
            {
                return Err(ClientError(format!(
                    "config for server '{server}' changed before respawn"
                )));
            }
            let server_config = state
                .configs
                .iter()
                .find(|c| matches!(c, acp::McpServer::Stdio(s) if s.name == server))
                .cloned()
                .ok_or_else(|| {
                    ClientError(format!("no stdio config entry for server '{server}'"))
                })?;
            (
                server_config,
                state.meta_config_map.get(server).cloned(),
                state.client_event_tx(),
            )
        };
        let cwd: &std::path::Path = &self.session_info.cwd_path();
        let session_id = self.session_info.id.0.as_ref();
        // MC-03: the installed object again through the gate (stdio carries no OAuth; nothing is read from disk).
        let admitted = crate::session::mcp_admission::admit_installed(std::slice::from_ref(
            &server_config,
        ))
        .pop()
        .ok_or_else(|| {
            ClientError(format!(
                "server '{server}' was not started: its definition is held until you approve it"
            ))
        })?;
        let event_writer = self.events.writer();
        let ctx = crate::session::mcp_servers::McpSpawnCtx::for_session(
            session_id,
            &event_writer,
            OauthInteractivity::from_non_interactive(self.attach_non_interactive.get()),
            self.tool_context.process_scope.as_ref(),
        )
        .with_deferred_check(self.stdio_start_check(std::slice::from_ref(&admitted)))
        .with_server_scopes(
            &*self.mcp_state.lock().await,
            &std::collections::HashMap::from([(server.to_owned(), id)]),
        );
        let new_client = crate::session::mcp_servers::start_mcp_server(
            admitted,
            Some(cwd),
            meta_config.as_ref(),
            None,
            &ctx,
        )
        .await?;
        attach_elicitation_tx(&*self.mcp_state.lock().await, &new_client);
        new_client.ensure_initialized().await?;
        let mut state = self.enabled_stdio_state(server).await.ok_or_else(|| {
            ClientError(format!(
                "server '{server}' was disabled or removed during respawn"
            ))
        })?;
        let arc_client = Arc::new(new_client);
        // F2-SHARE: never a private copy beside a lease of this session.
        if state.server_id(server) != Some(id)
            || arc_client.is_retired()
            || state.owned_clients.contains_key(server)
            || state.shared_lease(server).is_some()
        {
            return Err(ClientError(format!(
                "config for server '{server}' changed during respawn"
            )));
        }
        state
            .owned_clients
            .insert(server.to_owned(), arc_client.clone());
        if let Some(tx) = event_tx {
            arc_client.set_event_tx(Some(tx.clone()));
            if !defer_notice {
                let _ = tx.send(arc_client.owned_event(McpClientEvent::ToolsAvailable {
                    server: server.to_owned(),
                    notice: None,
                }));
            }
        }
        Ok(arc_client)
    }

    async fn register_recovered_mcp(
        &self,
        server: &str,
        id: u64,
        client: &crate::session::mcp_servers::McpClient,
        notice: Option<&mut Option<Box<serde_json::value::RawValue>>>,
    ) {
        let source = fuigo_mcp::servers::McpEventSource {
            server_id: id,
            client_id: Some(client.client_id()),
        };
        self.relist_mcp_server_tools_bounded(server, None, Some(source), false, notice)
            .await;
    }

    pub(crate) async fn park_deferred(&self, server: &str, cooling: bool) -> bool {
        let (config, meta_config, id, listed) = {
            let state = self.mcp_state.lock().await;
            let Some(config) = state.configs.iter().find(|c| mcp_server_name(c) == server) else {
                return false;
            };
            let Some(id) = state.server_id(server) else {
                return false;
            };
            (
                config.clone(),
                state.meta_config_map.clone(),
                id,
                state.listed_tools.get(server).cloned(),
            )
        };
        let tools = listed.clone().unwrap_or_default();
        let admitted = crate::session::mcp_admission::admit_installed(&[config]);
        let Some(client) = self
            .build_deferred_clients(
                admitted,
                std::collections::HashMap::from([(server.to_string(), tools.clone())]),
                &meta_config,
                &std::collections::HashMap::from([(server.to_string(), id)]),
            )
            .await
            .pop()
        else {
            return false;
        };
        client.mark_parked(cooling);
        let registrations = client
            .registrations_from_tools(tools.clone(), Arc::clone(&self.mcp_state))
            .await;
        let Some(mut st) = self.enabled_stdio_state(server).await else {
            return false;
        };
        if st.server_id(server) != Some(id)
            || st.owned_clients.contains_key(server)
            || st.shared_lease(server).is_some()
        {
            return false;
        }
        if let Some(tx) = st.client_event_tx() {
            client.set_event_tx(Some(tx));
        }
        attach_elicitation_tx(&st, &client);
        st.owned_clients.insert(server.to_string(), client);
        st.cached.insert(server.to_string());
        if listed.is_some() && !self.has_registered(server, &tools, &registrations, &st) {
            self.replace_server_tools(server, tools, registrations, &mut st)
                .await;
            drop(st);
            self.refresh_mcp_snapshot_and_schedule_reminder().await;
        }
        true
    }

    pub(crate) async fn parked_status_eligible(
        state: &tokio::sync::Mutex<crate::session::mcp_servers::McpState>,
        server: &str,
        id: u64,
        quick_death: bool,
    ) -> Option<bool> {
        let (config, client, listed) = {
            let state = state.lock().await;
            if state.server_id(server) != Some(id) || state.shared_lease(server).is_some() {
                return None;
            }
            (
                state
                    .configs
                    .iter()
                    .find(|c| mcp_server_name(c) == server)?
                    .clone(),
                state.owned_clients.get(server)?.clone(),
                state.listed_tools.contains_key(server),
            )
        };
        let load = || {
            let stamp = crate::util::config::mcp_approvals::read_stamp(&config)?;
            let store = crate::util::config::mcp_approvals::load_store();
            fuigo_mcp::tool_cache::load(
                &stamp.key,
                &stamp.digest,
                store.tool_cache_seal(&stamp.key),
            )
        };
        let mut sealed = false;
        if listed && tool_cache_enabled() {
            sealed = load().is_some();
            if !sealed {
                let wait = std::time::Duration::from_secs(if quick_death { 2 } else { 60 });
                let _turn = tokio::time::timeout(wait, TOOL_CACHE_ORDER.lock()).await;
                sealed = load().is_some();
            }
        }
        let state = state.lock().await;
        if state.server_id(server) != Some(id)
            || state.shared_lease(server).is_some()
            || !state
                .owned_clients
                .get(server)
                .is_some_and(|current| Arc::ptr_eq(current, &client))
            || !client.is_deferred().await
        {
            return None;
        }
        Some(sealed)
    }

    /// Reapply the child's own declarations against the parent's admitted merge. Revocation can only remove.
    pub(super) async fn remerge_child_servers(&self, parent: Vec<acp::McpServer>) {
        let cwd = self
            .startup_hints
            .parent_cwd
            .clone()
            .unwrap_or_else(|| self.session_info.cwd_path());
        let own = self.session_info.cwd_path();
        let definition = self.agent.borrow().definition().clone();
        let turn = self.mcp_merge.turn.lock().await;
        let mut current = self.mcp_state.lock().await.configs.clone();
        let desired = tokio::task::spawn_blocking(move || {
            if crate::agent::folder_trust::project_scope_allowed(&cwd) {
                // The parent's folder is trusted; a nested repository the child works in may not be.
                return crate::agent::folder_trust::filter_untrusted_project_mcp(&own, current);
            }
            let allowed = crate::session::agent_mcp::materialize_agent_mcp_servers(
                &definition,
                &parent,
                &cwd,
                fuigo_config::key_naming::NoticeScope::new(),
            );
            current.retain(|server| {
                allowed.iter().any(|candidate| {
                    crate::session::managed_mcp::mcp_servers_equivalent(server, candidate)
                })
            });
            current
        })
        .await
        .unwrap_or_default();
        let changed = self.swap_mcp_servers(desired, vec![], true).await;
        drop(turn);
        if changed {
            self.ensure_mcp_tools_initialized().await;
        }
        self.reconcile_inherited_servers().await;
        self.flush_mcp_list_replies().await;
    }

    /// Bind ownership to the admitted definition, even if its file changes before launch.
    fn stdio_start_check(
        &self,
        launches: &[crate::session::mcp_servers::AdmittedMcpLaunch],
    ) -> fuigo_mcp::servers::DeferredStartCheck {
        let cwd = self
            .startup_hints
            .parent_cwd
            .clone()
            .unwrap_or_else(|| self.session_info.cwd_path());
        let agent = self.agent.borrow();
        let definition = agent.definition();
        let project_agent =
            !crate::agent::folder_trust::agent_inline_hooks_allowed(definition.scope, || false);
        let owned = if project_agent {
            crate::session::agent_mcp::agent_overlay_names(&definition.mcp_servers)
        } else {
            std::collections::HashSet::new()
        };
        crate::session::mcp_servers::stdio_start_check(cwd, launches, owned)
    }

    /// F2 A2: clients for admitted stdio servers that start on first use, each holding its tool list. Spawns nothing.
    async fn build_deferred_clients(
        &self,
        launches: Vec<crate::session::mcp_servers::AdmittedMcpLaunch>,
        tools: std::collections::HashMap<String, Vec<fuigo_mcp::tool_cache::Tool>>,
        meta_config_map: &crate::session::mcp_servers::McpMetaConfigMap,
        server_ids: &std::collections::HashMap<String, u64>,
    ) -> Vec<std::sync::Arc<crate::session::mcp_servers::McpClient>> {
        let event_writer = self.events.writer();
        let ctx = crate::session::mcp_servers::McpSpawnCtx::for_session(
            self.session_info.id.0.as_ref(),
            &event_writer,
            OauthInteractivity::from_non_interactive(self.attach_non_interactive.get()),
            self.tool_context.process_scope.as_ref(),
        )
        .with_deferred(tools)
        .with_deferred_check(self.stdio_start_check(&launches))
        .with_server_scopes(&*self.mcp_state.lock().await, server_ids);
        crate::session::mcp_servers::start_mcp_servers(
            launches,
            Some(&self.session_info.cwd_path()),
            meta_config_map,
            &std::collections::HashMap::new(),
            &ctx,
        )
        .await
        .into_iter()
        .flatten()
        .map(std::sync::Arc::new)
        .collect()
    }

    /// Hold the turn until an inherited MCP pool's tools are registered, so the server reminder is decided deterministically.
    ///
    /// A child that inherits its parent's connected pool and declares no servers of its own has no handshake to wait on.
    /// Its only MCP latency is registering the shared clients' tools (one `tools/list` each).
    /// Without this wait, whether the child was told "MCP server connected" depended on whether that registration beat the turn's first
    /// reminder injection: the notice arrived at turn start, mid-turn, or never.
    /// With it, the notice is always in the first request.
    /// The wait is bounded so a hung inherited server cannot stall the child; the notice then arrives mid-turn when registration finishes.
    pub(super) async fn await_inherited_mcp_registration(&self) {
        const BOUND: std::time::Duration = std::time::Duration::from_secs(10);
        const POLL: std::time::Duration = std::time::Duration::from_millis(10);
        let observe = async {
            loop {
                {
                    let st = self.mcp_state.lock().await;
                    // F2-SHARE: servers inherited through the parent's pooled membership are waited for too,
                    // also by a child with servers of its own (REVIEW-2 item 4): it lists them after its own handshakes.
                    if !st.inherited_listing_pending()
                        && (st.is_initialized()
                            || (st.shared_clients.is_empty()
                                && st.inherited_lease_names().is_empty())
                            || !st.configs.is_empty())
                    {
                        return;
                    }
                }
                tokio::time::sleep(POLL).await;
            }
        };
        // Observe only: init is owned by the session's startup task (`run_loop`), never started or dropped from here.
        // A turn cancel or the bound dropping this future therefore cannot strand init half-started
        if tokio::time::timeout(BOUND, observe).await.is_err() {
            tracing::warn!(
                session_id = %self.session_info.id.0,
                bound_ms = BOUND.as_millis() as u64,
                "inherited MCP registration still pending; starting turn without it"
            );
        }
    }
    pub(super) async fn maybe_inject_mcp_connecting_reminder(&self) {
        if self.mcp_connecting_reminder_injected.get() {
            return;
        }
        let connecting: Vec<String> = {
            let mcp_state = self.mcp_state.lock().await;
            // F2 A1: a cached server's tools are usable already (a call parks until its handshake finishes).
            let mut names: Vec<String> = mcp_state
                .handshaking_servers_iter()
                .filter(|n| !mcp_state.cached.contains(*n))
                .cloned()
                .collect();
            names.sort_unstable();
            names
        };
        if connecting.is_empty() {
            return;
        }
        self.mcp_connecting_reminder_injected.set(true);
        let delivery_tools = self.delivery_tools.borrow().clone();
        let text = format_mcp_connecting_reminder(&connecting, &delivery_tools);
        self.push_system_reminder(&text);
        tracing::info!(
            servers = ?connecting,
            ?delivery_tools,
            "Injected MCP connecting system-reminder"
        );
    }
    /// Re-apply the attaching client's per-attachment policy.
    /// The resident `session/load` rail sends this when the request carries explicit `startupHints`.
    /// An actor spawned under one client's policy then serves a later-attaching client under *its* policy.
    /// A headless attachment gets Blocking MCP init and its delivery-tool guidance even when an interactive client spawned the actor, and vice versa.
    /// Only policy fields are touched; structural spawn-time hints (subagent identity, inherited prefix, preserved system head) stay frozen.
    pub(super) fn apply_attach_policy(&self, hints: &crate::session::StartupHints) {
        let strategy = hints.resolve_mcp_strategy();
        let changed = self.mcp_strategy.get() != strategy
            || self.attach_non_interactive.get() != hints.non_interactive
            || *self.delivery_tools.borrow() != hints.delivery_tools;
        self.mcp_strategy.set(strategy);
        self.attach_non_interactive.set(hints.non_interactive);
        *self.delivery_tools.borrow_mut() = hints.delivery_tools.clone();
        if changed {
            self.mcp_connecting_reminder_injected.set(false);
        }
        tracing::info!(
            ?strategy,
            non_interactive = hints.non_interactive,
            delivery_tools = ?hints.delivery_tools,
            changed,
            "apply_attach_policy: updated per-attachment policy from session request startupHints"
        );
    }
    /// P148 (B19): `ask_user_question`'s no-operator policy follows the attached client, as MCP init does: an app that
    /// attaches non-interactively to a session an interactive client started gets the no-operator reply within 30
    /// seconds (and an interactive client attaching back gets its configured wait). The tool reads the policy from its
    /// `Params` at each call; the agent builder stamps it from the spawn-time hints, so it is re-stamped here after an
    /// attachment changes it and after every agent rebuild. A session whose agent has no `ask_user_question` is left
    /// alone.
    pub(super) async fn sync_ask_user_question_attachment(&self) {
        use fuigo_tools::implementations::fuigo_build::ask_user_question::AskUserQuestionParams;
        use fuigo_tools::types::resources::Params;
        let non_interactive = self.attach_non_interactive.get();
        let bridge = self.agent.borrow().tool_bridge().clone();
        let resources = bridge.shared_resources().await;
        let mut res = resources.lock().await;
        let Some(current) = res.get::<Params<AskUserQuestionParams>>().map(|p| p.0) else {
            return;
        };
        if current.is_non_interactive() != non_interactive {
            res.insert(Params(AskUserQuestionParams {
                non_interactive: Some(non_interactive),
                ..current
            }));
        }
    }
    /// Finish an init that has no handshakes to run: register the inherited pool's tools, then mark init finished.
    ///
    /// Registration comes BEFORE `finish_init`, which flips `is_initialized()`.
    /// The other order left a window where the session read as ready while the inherited tools (and the server reminder built from them) did not exist yet.
    /// Whether the model was told about the servers then raced the `tools/list` round trip.
    ///
    /// The registration can outlast a config change.
    pub(super) async fn complete_empty_mcp_init(&self, generation: u64) -> bool {
        Box::pin(self.register_inherited_with_startup_bound()).await;
        {
            let mut state = self.mcp_state.lock().await;
            if state.generation() != generation {
                return false;
            }
            state.finish_init();
        }
        self.finish_mcp_population(generation, std::time::Duration::ZERO, true)
            .await
    }

    async fn finish_mcp_population(
        &self,
        generation: u64,
        elapsed: std::time::Duration,
        empty_work: bool,
    ) -> bool {
        if !await_population(&self.mcp_state, generation).await {
            return false;
        }
        self.refresh_mcp_snapshot_and_schedule_reminder().await;
        announce_mcp_population(
            &self.mcp_state,
            &self.notifications.gateway,
            &self.mcp_handshakes_done,
            self.session_info.id.0.as_ref(),
            &self.tool_bridge_handle(),
            generation,
            elapsed,
            empty_work,
        )
        .await
    }

    pub(super) async fn flush_mcp_list_replies(&self) {
        let generation = {
            let state = self.mcp_state.lock().await;
            if !state.population_was_announced() || state.pending_list_replies == 0 {
                return;
            }
            state.generation()
        };
        self.finish_mcp_population(generation, std::time::Duration::ZERO, false)
            .await;
    }

    pub(super) async fn finish_mcp_list_request(&self) {
        self.mcp_state.lock().await.queue_list_reply();
        self.flush_mcp_list_replies().await;
    }

    /// Fan a config diff out to the status dispatcher and drop the removed servers' tools from the live bridge.
    pub(super) fn apply_mcp_config_diff(
        &self,
        diff: &crate::session::mcp_servers::McpConfigDiff,
        dispatch_event_tx: Option<
            tokio::sync::mpsc::UnboundedSender<fuigo_mcp::servers::McpClientEvent>,
        >,
    ) {
        if (!diff.added.is_empty() || !diff.removed.is_empty() || !diff.retained_cached.is_empty())
            && let Some(tx) = dispatch_event_tx
        {
            let _ = tx.send(fuigo_mcp::servers::McpClientEvent::ConfigDiff {
                added: diff.added.clone(),
                removed: diff.removed.clone(),
                retained_cached: diff.retained_cached.clone(),
                removed_in_backoff: diff.removed_in_backoff.clone(),
            });
        }
        if !diff.removed.is_empty() {
            let mut snapshot = self.tool_metadata_snapshot.lock().unwrap();
            snapshot
                .tools
                .retain(|tool| !diff.removed.contains(&tool.server_name));
            snapshot
                .servers
                .retain(|server| !diff.removed.contains(&server.name));
        }
        for name in &diff.removed {
            let prefix = format!(
                "{}{}",
                name,
                crate::session::mcp_servers::MCP_TOOL_NAME_DELIMITER
            );
            let removed_count = self
                .agent
                .borrow()
                .tool_bridge()
                .unregister_tools_by_prefix(&prefix);
            tracing::info!(
                server = name.as_str(),
                tools_removed = removed_count,
                "Unregistered tools for removed MCP server"
            );
        }
    }

    /// After an agent rebuild: swap the previous seat's `mcpServers` for the new seat's.
    /// The disk/client layer comes from the actor's admitted seed and names outside the previous overlay stay live,
    /// so a server added since spawn survives and a header the old seat set does not outlive it.
    /// A rebuild between two seats that declare none leaves the live set alone.
    pub(super) async fn switch_agent_seat_mcp_servers(
        &self,
        previous_mcp_servers: &[fuigo_agent::config::McpServerRef],
    ) {
        let definition = self.agent.borrow().definition().clone();
        if previous_mcp_servers.is_empty() && definition.mcp_servers.is_empty() {
            return;
        }
        let turn = self.mcp_merge.turn.lock().await;
        self.refresh_plugins_on_trust_change();
        let plugin_registry = self.plugin_registry.borrow().clone();
        let client_seed = self.initial_client_mcp_servers.borrow().clone();
        // The merge records held campaign definitions in the approvals store: blocking file I/O, off the session thread.
        // The live set is read after it, so a server removed or held meanwhile does not come back.
        let cwd = self.session_info.cwd_path();
        let parent_cwd = self.startup_hints.parent_cwd.clone();
        let compat = self.rebuild_spec.compat;
        let Ok((desired, notices)) = crate::session::managed_mcp::on_pool_in_scope(move || {
            crate::session::agent_mcp::rematerialize_with_agent_overlay(
                crate::session::agent_mcp::RematerializeParams {
                    initial_client_mcp_servers: client_seed,
                    cwd: &cwd,
                    parent_cwd: parent_cwd.as_deref(),
                    plugin_registry: plugin_registry.as_deref(),
                    compat: &compat,
                    definition: &definition,
                },
            )
        })
        .await
        else {
            tracing::warn!("MCP seat switch not applied: the blocking pool did not run the merge");
            return;
        };
        let live = self.mcp_state.lock().await.configs.clone();
        let desired =
            crate::session::agent_mcp::fold_live_servers(desired, &live, previous_mcp_servers);
        let changed = self.swap_mcp_servers(desired, notices, false).await;
        drop(turn);
        if changed {
            self.ensure_mcp_tools_initialized().await;
        }
    }

    /// Send the user a config notice unless this session was already told it.
    pub(super) fn tell_config_notice(&self, notice: String) {
        if self.mcp_merge.told.borrow_mut().insert(notice.clone()) {
            self.send_fuigo_notification_transient(FuigoSessionUpdate::ConfigNotice {
                message: notice,
            });
        }
    }

    /// Tell the user, once per file, about protected files the running sandbox no longer protects.
    pub(super) fn tell_sandbox_notices(&self) {
        for notice in fuigo_sandbox::protection_notices() {
            self.tell_config_notice(notice);
        }
    }

    /// The admitted servers that may be installed now ([`crate::agent::folder_trust::installable_mcp_servers`]). Call it
    /// for the swap itself, with nothing awaited in between.
    pub(super) fn installable_mcp_servers(
        &self,
        servers: Vec<acp::McpServer>,
    ) -> Vec<acp::McpServer> {
        let cwd = self
            .startup_hints
            .parent_cwd
            .as_deref()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| self.session_info.cwd_path());
        crate::agent::folder_trust::installable_mcp_servers(&cwd, servers)
    }

    /// Install `desired` as the session's servers; returns whether anything changed. The caller holds the merge turn and,
    /// after releasing it, starts what is new (`ensure_mcp_tools_initialized`).
    pub(crate) async fn swap_mcp_servers(
        &self,
        desired: Vec<acp::McpServer>,
        notices: Vec<String>,
        report_unchanged: bool,
    ) -> bool {
        for notice in notices {
            self.tell_config_notice(notice);
        }
        // MC-03: gate before the state lock, off the reactor.
        let admission = crate::session::mcp_admission::admit_off_reactor(
            self.session_info.id.0.to_string(),
            desired,
        )
        .await;
        let (diff, dispatch_event_tx) = {
            let mut mcp_state = self.mcp_state.lock().await;
            let diff =
                mcp_state.update_configs_diff(self.installable_mcp_servers(admission.servers()));
            if diff.is_some() || report_unchanged {
                mcp_state.queue_list_reply();
            }
            let tx = mcp_state.client_event_tx();
            (diff, tx)
        };
        for notice in admission.notices {
            self.tell_config_notice(notice);
        }
        if let Some(diff) = diff {
            self.apply_mcp_config_diff(&diff, dispatch_event_tx);
            true
        } else {
            false
        }
    }

    /// Ensure MCP tools are initialized (spawns processes and performs handshakes on first call)
    /// F2 A1 step 3: for each client with a sealed cache hit, publish it with its senders, register its cached tools
    /// and mark it `cached`, all before its handshake starts. A call to a cached tool then finds its client and
    /// parks in `ensure_initialized` until the handshake finishes.
    async fn register_cached_tools(
        &self,
        clients: &[std::sync::Arc<crate::session::mcp_servers::McpClient>],
        cache_keys: &CacheKeys,
        server_ids: &std::collections::HashMap<String, u64>,
    ) -> CacheHits {
        if cache_keys.is_empty() {
            return CacheHits::new();
        }
        let store = crate::util::config::mcp_approvals::load_store();
        let entries = clients
            .iter()
            .filter_map(|client| {
                let stamp = cache_keys
                    .get(client.server_name())
                    .filter(|_| !client.has_auth())?;
                let entry = fuigo_mcp::tool_cache::load(
                    &stamp.key,
                    &stamp.digest,
                    store.tool_cache_seal(&stamp.key),
                )?;
                Some((client.server_name().to_string(), Some(entry)))
            })
            .collect();
        self.publish_cached_clients(clients, entries, server_ids)
            .await
    }

    /// The publication half of [`Self::register_cached_tools`], for the clients with an entry in `entries`.
    async fn publish_cached_clients(
        &self,
        clients: &[std::sync::Arc<crate::session::mcp_servers::McpClient>],
        mut entries: std::collections::HashMap<
            String,
            Option<fuigo_mcp::tool_cache::ToolCacheEntry>,
        >,
        server_ids: &std::collections::HashMap<String, u64>,
    ) -> CacheHits {
        let mut hits = CacheHits::new();
        let mut published = false;
        let event_tx = self.mcp_state.lock().await.client_event_tx();
        let mut ui_tools_by_server = std::collections::HashMap::new();
        for client in clients {
            let name = client.server_name().to_string();
            let Some(entry) = entries.remove(&name) else {
                continue;
            };
            if let Some(tx) = &event_tx {
                client.set_event_tx(Some(tx.clone()));
            }
            let registrations = if let Some(entry) = &entry {
                client.set_cached_instructions(entry.instructions.clone());
                client
                    .registrations_from_tools(entry.tools.clone(), Arc::clone(&self.mcp_state))
                    .await
            } else {
                Vec::new()
            };
            let mut mcp_state = self.mcp_state.lock().await;
            if mcp_state.server_id(&name) != server_ids.get(&name).copied()
                || mcp_state.owned_clients.contains_key(&name)
                || mcp_state.shared_lease(&name).is_some()
            {
                continue;
            }
            let tool_bridge = self.tool_bridge_handle();
            attach_elicitation_tx(&mcp_state, client);
            mcp_state
                .owned_clients
                .insert(name.clone(), Arc::clone(client));
            mcp_state.invalidate_tool_snapshot();
            mcp_state.cached.insert(name.clone());
            // A deferred server skips `mark_servers_initializing`, which forgets an earlier failure.
            mcp_state.clear_init_failed(&name);
            published = true;
            if client.starts_on_first_use() {
                mcp_state.mark_server_ready(&name);
            }
            let Some(entry) = entry else { continue };
            mcp_state
                .listed_tools
                .insert(name.clone(), entry.tools.clone());
            let event_writer = mcp_state.event_writer().clone();
            register_server_tools(
                &name,
                registrations,
                &mut mcp_state,
                &tool_bridge,
                &event_writer,
                &mut ui_tools_by_server,
            )
            .await;
            tracing::info!(server = %name, tools = entry.tools.len(), "registered MCP tools from the tool cache");
            if let Some(tools) = ui_tools_by_server.remove(&name) {
                self.emit_mcp_tools_changed_notifications(std::collections::HashMap::from([(
                    name.clone(),
                    tools,
                )]));
            }
            hits.insert(name, (entry.tools, entry.instructions));
        }
        if !published {
            return hits;
        }
        self.refresh_mcp_snapshot_and_schedule_reminder().await;
        // L-265: release a Blocking wait that is only waiting on cached servers.
        if self.mcp_state.lock().await.all_handshaking_cached() {
            self.mcp_handshakes_done.notify_waiters();
        }
        hits
    }

    /// Separate lazy timing from permission to publish a saved list.
    async fn take_deferred_launches(
        &self,
        launches: &mut Vec<crate::session::mcp_servers::AdmittedMcpLaunch>,
        layers: &McpLayers,
        cache_keys: &CacheKeys,
    ) -> Vec<(
        crate::session::mcp_servers::AdmittedMcpLaunch,
        Option<fuigo_mcp::tool_cache::ToolCacheEntry>,
    )> {
        use crate::util::config::mcp_approvals::{lazy_cache_key, load_store, read_stamp};
        {
            let st = self.mcp_state.lock().await;
            if !layers.tool_cache() || st.client_event_tx().is_none() || st.relist_tx.is_none() {
                return Vec::new();
            }
        }
        let mut deferred = Vec::new();
        let mut store = None;
        let mut lazily = None;
        launches.retain(|launch| {
            if !matches!(launch.server(), acp::McpServer::Stdio(_)) {
                return true;
            }
            let Some(stamp) = read_stamp(launch.server()) else {
                return true;
            };
            if !lazily.get_or_insert_with(|| starts_lazily(layers))(stamp.lazy) {
                return true;
            }
            let store = store.get_or_insert_with(load_store);
            let load = |key: &str| {
                fuigo_mcp::tool_cache::load(key, &stamp.digest, store.tool_cache_seal(key))
            };
            let saved = load(&stamp.key);
            if saved.is_none() && load(&lazy_cache_key(&stamp.key)).is_none() {
                return true;
            }
            deferred.push((
                launch.clone(),
                saved.filter(|_| cache_keys.contains_key(launch.name())),
            ));
            false
        });
        deferred
    }

    /// F2 A2: publish the deferred servers: their cached tools are usable now, their processes start on first use.
    async fn publish_deferred_servers(
        &self,
        deferred: Vec<(
            crate::session::mcp_servers::AdmittedMcpLaunch,
            Option<fuigo_mcp::tool_cache::ToolCacheEntry>,
        )>,
        meta_config_map: &crate::session::mcp_servers::McpMetaConfigMap,
        server_ids: &std::collections::HashMap<String, u64>,
    ) {
        if deferred.is_empty() {
            return;
        }
        let mut tools = std::collections::HashMap::new();
        let mut entries = std::collections::HashMap::new();
        let mut launches = Vec::new();
        for (launch, entry) in deferred {
            let name = launch.name().to_string();
            tools.insert(
                name.clone(),
                entry
                    .as_ref()
                    .map_or_else(Vec::new, |entry| entry.tools.clone()),
            );
            entries.insert(name, entry);
            launches.push(launch);
        }
        let deferred_names: Vec<_> = launches
            .iter()
            .map(|launch| launch.name().to_owned())
            .collect();
        let clients = self
            .build_deferred_clients(launches, tools, meta_config_map, server_ids)
            .await;
        self.publish_cached_clients(&clients, entries, server_ids)
            .await;
        let mut state = self.mcp_state.lock().await;
        for name in deferred_names {
            if state.server_id(&name) == server_ids.get(&name).copied() {
                state.mark_server_ready(&name);
            }
        }
        for client in clients {
            let name = client.server_name();
            if state
                .owned_clients
                .get(name)
                .is_some_and(|c| Arc::ptr_eq(c, &client))
                && client.is_deferred().await
            {
                push_deferred_status(
                    &self.notifications.gateway,
                    self.session_info.id.0.as_ref(),
                    name,
                );
            }
        }
    }

    /// F2 A1 step 6: write `server_name`'s tool cache from a live list taken outside session init (auth
    /// trigger, auth retry, unreachable retry, bridge rebuild). Same gates as init: the kill switch and a stamped
    /// launch; every failure is non-fatal. the list is sealed only under the digest `client` was
    /// launched with; when the server's current stamp has another digest (a config change since that launch), the list
    /// belongs to the old definition and nothing is written.
    #[cfg(test)]
    async fn write_tool_cache_from_live(
        &self,
        server_name: &str,
        client: &crate::session::mcp_servers::McpClient,
        tools: Vec<fuigo_mcp::tool_cache::Tool>,
    ) {
        if let Some(write) = self
            .prepare_tool_cache_write(server_name, client, tools)
            .await
        {
            write.await;
        }
    }

    /// [`Self::write_tool_cache_from_live`] without waiting for the write: it queues behind the other writers and the
    /// approvals-store lock, and nothing a turn, a tool batch or a rebuild needs depends on it. The write keeps its
    /// order and its check after its turn (see [`write_tool_cache_off_reactor`]).
    async fn queue_tool_cache_write_from_live(
        &self,
        server_name: &str,
        client: &crate::session::mcp_servers::McpClient,
        tools: Vec<fuigo_mcp::tool_cache::Tool>,
    ) {
        if let Some(write) = self
            .prepare_tool_cache_write(server_name, client, tools)
            .await
        {
            let queued = tokio::task::spawn_local(write);
            #[cfg(test)]
            QUEUED_CACHE_WRITES.with(|q| q.borrow_mut().push(queued));
            #[cfg(not(test))]
            drop(queued);
        }
    }

    /// The gates of a live-list cache write, checked now; the write itself is what the returned future does.
    async fn prepare_tool_cache_write(
        &self,
        server_name: &str,
        client: &crate::session::mcp_servers::McpClient,
        tools: Vec<fuigo_mcp::tool_cache::Tool>,
    ) -> Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>> {
        if !tool_cache_enabled() || client.has_auth() {
            return None;
        }
        let (stamp, owner) = {
            let st = self.mcp_state.lock().await;
            if st
                .get_client(server_name)
                .is_none_or(|current| current.client_id() != client.client_id())
            {
                return None;
            }
            let stamp = st
                .configs
                .iter()
                .find(|c| mcp_server_name(c) == server_name)
                .and_then(cache_write_stamp)?;
            (
                stamp,
                (
                    st.server_id(server_name),
                    st.accepted_tool_list(server_name),
                    Some(client.client_id()),
                ),
            )
        };
        if client.launch_digest() != Some(stamp.digest.as_str()) {
            tracing::info!(
                server = server_name,
                "MCP definition changed while its tools were listed; tool cache not written"
            );
            return None;
        }
        let instructions = client.live_instructions().await;
        let state = Arc::clone(&self.mcp_state);
        let server = server_name.to_string();
        Some(Box::pin(async move {
            write_tool_cache_off_reactor(
                &state,
                stamp.key,
                stamp.digest,
                server,
                tools,
                instructions,
                owner,
            )
            .await;
        }))
    }

    async fn settle_replaced_initial_list(
        &self,
        server_name: &str,
        client: &Arc<crate::session::mcp_servers::McpClient>,
    ) {
        let healthy = client.is_healthy().await;
        let mut state = self.mcp_state.lock().await;
        if !state
            .get_client(server_name)
            .is_some_and(|current| Arc::ptr_eq(current, client))
            || !state.settle_initial_tool_list(server_name)
        {
            return;
        }
        if !healthy && state.accepted_tool_list(server_name) == 0 {
            let mut changes = std::collections::HashMap::new();
            withdraw_ui_tools(server_name, &state, &mut changes);
            drop_server_tools(server_name, &mut state, &self.tool_bridge_handle());
            state.listed_tools.remove(server_name);
            self.emit_mcp_tools_changed_notifications(changes);
        }
        if state.all_handshaking_cached() {
            self.mcp_handshakes_done.notify_waiters();
        }
    }

    /// Commit the listing before releasing the guard so a queued notification cannot outlive its owner.
    pub(super) async fn register_live_tools(
        &self,
        server_name: &str,
        client: &crate::session::mcp_servers::McpClient,
        sequence: u64,
        tools: Vec<fuigo_mcp::tool_cache::Tool>,
        registrations: Vec<crate::session::mcp_servers::McpToolRegistration>,
        mut mcp_state: tokio::sync::MutexGuard<'_, crate::session::mcp_servers::McpState>,
    ) {
        if mcp_state
            .get_client(server_name)
            .is_none_or(|current| current.client_id() != client.client_id())
            || !mcp_state.settle_tool_list(server_name, sequence, true, true)
        {
            return;
        }
        mcp_state.auth_required.remove(server_name);
        mcp_state.clear_init_failed(server_name);
        if mcp_state.all_handshaking_cached() {
            self.mcp_handshakes_done.notify_waiters();
        }
        let ui_tools = self
            .replace_server_tools(server_name, tools.clone(), registrations, &mut mcp_state)
            .await;
        self.emit_mcp_tools_changed_notifications(ui_tools);
        drop(mcp_state);
        self.queue_tool_cache_write_from_live(server_name, client, tools)
            .await;
    }

    /// A rebuilt bridge may need the accepted list even when the server reports the same tools.
    pub(super) fn has_registered(
        &self,
        server_name: &str,
        tools: &[fuigo_mcp::tool_cache::Tool],
        registrations: &[crate::session::mcp_servers::McpToolRegistration],
        st: &crate::session::mcp_servers::McpState,
    ) -> bool {
        let toolset = self.tool_bridge_handle().toolset();
        st.listed_tools
            .get(server_name)
            .is_some_and(|l| fuigo_mcp::tool_cache::same_tools(l, tools))
            && registrations
                .iter()
                .filter(|r| {
                    r.model_visible && !st.disabled_tool_registrations.contains_key(&r.name)
                })
                .all(|r| toolset.get_tool_metadata(&r.name).is_some())
    }

    /// Replace `server_name`'s registered tools, and the list they are compared with later, by `tools`. Returns what
    /// the client is told, for the caller to send after it released the state.
    pub(super) async fn replace_server_tools(
        &self,
        server_name: &str,
        tools: Vec<fuigo_mcp::tool_cache::Tool>,
        registrations: Vec<crate::session::mcp_servers::McpToolRegistration>,
        st: &mut crate::session::mcp_servers::McpState,
    ) -> std::collections::HashMap<String, Vec<crate::extensions::mcp::McpToolEntry>> {
        let tool_bridge = self.agent.borrow().tool_bridge().clone();
        let event_writer = st.event_writer().clone();
        let mut ui_tools = std::collections::HashMap::new();
        withdraw_ui_tools(server_name, st, &mut ui_tools);
        drop_server_tools(server_name, st, &tool_bridge);
        st.listed_tools.insert(server_name.to_string(), tools);
        register_server_tools(
            server_name,
            registrations,
            st,
            &tool_bridge,
            &event_writer,
            &mut ui_tools,
        )
        .await;
        ui_tools
    }

    /// A child has no dispatcher. Reconcile both removals and first starts before every request.
    async fn reconcile_inherited_servers(&self) {
        // A server that started and then stalls on `tools/list` must not hold the turn; the next request tries again.
        const BOUND: std::time::Duration = std::time::Duration::from_secs(10);
        let mut started = Vec::new();
        let mut removed = false;
        let replacements = {
            let mut st = self.mcp_state.lock().await;
            for name in st.take_retired_shared_servers() {
                drop_server_tools(&name, &mut st, self.agent.borrow().tool_bridge());
                removed = true;
            }
            let idle: Vec<String> = st
                .shared_clients
                .iter()
                .filter(|(name, c)| c.starts_on_first_use() && st.cached.contains(*name))
                .map(|(name, _)| name.clone())
                .collect();
            for name in idle {
                if st.settle_deferred_start(&name).await {
                    started.push(name);
                }
            }
            st.reimport_shared_clients().await
        };
        if !replacements.is_empty() {
            self.register_inherited_tools(replacements).await;
        } else if removed {
            self.refresh_mcp_snapshot_and_schedule_reminder().await;
        }
        for name in started {
            if !self
                .relist_mcp_server_tools_bounded(&name, Some(BOUND), None, false, None)
                .await
            {
                self.mcp_state.lock().await.cached.insert(name);
            }
        }
    }

    /// R-137 (1), design step 6: on `tools/list_changed`, re-list `server_name`'s tools. When the list differs from
    /// the one this session last registered (`McpState::listed_tools`), its tools are replaced and pushed once; the cache is then
    /// written (a no-op when the sealed entry already matches). A server still `cached` is queued (once) for init to
    /// re-list after its reconcile.
    #[cfg(test)]
    async fn relist_mcp_server_tools(&self, server_name: &str) {
        self.relist_mcp_server_tools_bounded(server_name, None, None, false, None)
            .await;
    }

    pub(super) async fn relist_mcp_request(&self, request: fuigo_mcp::servers::McpRelist) {
        let _done = loop {
            let mut state = self.mcp_state.lock().await;
            if state.is_server_handshaking(&request.server)
                || state.server_id(&request.server).is_none()
            {
                break None;
            }
            let Some(done) = state.pending_population(&request.server) else {
                break Some(
                    state
                        .start_population_work(&request.server, false)
                        .drop_guard(),
                );
            };
            drop(state);
            done.cancelled().await;
        };
        self.relist_mcp_server_tools_bounded(&request.server, None, request.source, false, None)
            .await;
    }

    /// Return false if the listing exceeds `bound`. Registration and cache writes run after the list settles.
    pub(super) async fn relist_mcp_server_tools_bounded(
        &self,
        server_name: &str,
        bound: Option<std::time::Duration>,
        source: Option<fuigo_mcp::servers::McpEventSource>,
        rebuilding: bool,
        notice: Option<&mut Option<Box<serde_json::value::RawValue>>>,
    ) -> bool {
        let (client, owned, id, sequence) = {
            let mut st = self.mcp_state.lock().await;
            if source.is_some_and(|source| !st.accepts_client_event(server_name, source))
                || st.shared_lease(server_name).is_some()
            {
                return true;
            }
            if st.is_server_handshaking(server_name)
                || (st.cached.contains(server_name) && !st.settle_deferred_start(server_name).await)
            {
                st.queue_relist(server_name);
                return true;
            }
            let Some(client) = st.get_client(server_name).cloned() else {
                return true;
            };
            let sequence = st.start_tool_list(server_name);
            (
                client,
                st.owned_clients.contains_key(server_name),
                st.server_id(server_name),
                sequence,
            )
        };
        let list = client.get_tools_and_registrations(Arc::clone(&self.mcp_state));
        let listed = match bound {
            Some(b) => match tokio::time::timeout(b, list).await {
                Ok(listed) => listed,
                Err(_) => return false,
            },
            None => list.await,
        };
        let mut st = self.mcp_state.lock().await;
        if st.server_id(server_name) != id
            || !st
                .get_client(server_name)
                .is_some_and(|current| Arc::ptr_eq(current, &client))
        {
            return true;
        }
        if owned {
            let _ = client
                .arm_liveness_watcher(fuigo_mcp::liveness::DEFAULT_POLL_INTERVAL)
                .await;
        }
        if !st.settle_tool_list(server_name, sequence, listed.is_ok(), false) {
            return true;
        }
        let (tools, registrations) = match listed {
            Ok(listed) => listed,
            Err(e) => {
                tracing::debug!(server = server_name, error = %e.safe_detail(), "tools/list_changed: re-list failed");
                return true;
            }
        };
        let had_failure =
            st.auth_required.remove(server_name) || st.init_failed.contains_key(server_name);
        st.clear_init_failed(server_name);
        let changed_registration = !self.has_registered(server_name, &tools, &registrations, &st);
        if changed_registration {
            let changed = !rebuilding
                || !st
                    .listed_tools
                    .get(server_name)
                    .is_some_and(|old| fuigo_mcp::tool_cache::same_tools(old, &tools));
            let mut ui_tools = self
                .replace_server_tools(server_name, tools.clone(), registrations, &mut st)
                .await;
            if changed {
                ui_tools.entry(server_name.to_owned()).or_default();
            }
            if let Some(notice) = notice {
                *notice = ui_tools.remove(server_name).and_then(|tools| {
                    serde_json::value::to_raw_value(&crate::extensions::mcp::McpToolsChanged {
                        session_id: self.session_id_string(),
                        server_name: server_name.to_owned(),
                        tools,
                    })
                    .ok()
                });
            } else {
                self.emit_mcp_tools_changed_notifications(ui_tools);
            }
        }
        drop(st);
        if changed_registration || had_failure {
            self.refresh_mcp_snapshot_and_schedule_reminder().await;
        }
        self.queue_tool_cache_write_from_live(server_name, &client, tools)
            .await;
        true
    }

    pub(super) async fn ensure_mcp_tools_initialized(&self) {
        let (
            mcp_server_configs,
            meta_config_map,
            generation,
            existing_client_names,
            has_acp,
            server_ids,
            list_sequences,
            replaced_names,
            retained_work,
            acp_pending_names,
        ) = {
            let mut mcp_state = self.mcp_state.lock().await;
            if !mcp_state.try_start_init() {
                tracing::debug!(
                    session_id = %self.session_info.id.0,
                    "ensure_mcp_tools_initialized: skipped (already initialized or in progress)"
                );
                return;
            }
            tracing::info!(
                session_id = %self.session_info.id.0,
                config_count = mcp_state.configs.len(),
                config_names = ?mcp_state.configs.iter().map(crate::session::mcp_servers::mcp_server_name).collect::<Vec<_>>(),
                existing_client_count = mcp_state.owned_clients.len() + mcp_state.shared_clients.len(),
                generation = mcp_state.generation(),
                "ensure_mcp_tools_initialized: starting MCP init"
            );
            mcp_state.set_event_writer(self.events.writer());
            if mcp_state.disabled_tools.is_empty() {
                let cwd: &std::path::Path = &self.session_info.cwd_path();
                let dt = crate::util::config::get_all_mcp_disabled_tools(cwd);
                if !dt.is_empty() {
                    tracing::info!(servers = dt.len(), "Loaded disabled_tools from config");
                    mcp_state.disabled_tools = dt;
                }
            }
            let retained_work = mcp_state.pending_populations();
            let existing: std::collections::HashSet<String> = mcp_state
                .owned_clients
                .keys()
                .map(String::as_str)
                .chain(mcp_state.shared_lease_names())
                .chain(mcp_state.populated_servers())
                .map(str::to_owned)
                .collect();
            let acp_pending_names: Vec<_> = mcp_state
                .pending_acp_server_names()
                .into_iter()
                .filter(|name| !existing.contains(name))
                .collect();
            let claimed: Vec<_> = mcp_state
                .configs
                .iter()
                .map(mcp_server_name)
                .filter(|name| !existing.contains(*name))
                .map(str::to_owned)
                .chain(acp_pending_names.iter().cloned())
                .collect();
            let list_sequences: std::collections::HashMap<_, _> = claimed
                .iter()
                .map(|name| {
                    mcp_state.start_population_work(name, true);
                    (name.clone(), mcp_state.start_tool_list(name))
                })
                .collect();
            mcp_state.mark_servers_initializing(claimed);
            (
                mcp_state.configs.clone(),
                mcp_state.meta_config_map.clone(),
                mcp_state.generation(),
                existing,
                mcp_state.has_acp_servers(),
                mcp_state.server_ids(),
                list_sequences,
                mcp_state
                    .replaced_servers()
                    .map(str::to_owned)
                    .collect::<std::collections::HashSet<_>>(),
                retained_work,
                acp_pending_names,
            )
        };
        if mcp_server_configs.is_empty() && !has_acp {
            self.complete_empty_mcp_init(generation).await;
            return;
        }
        {
            let cwd: &std::path::Path = &self.session_info.cwd_path();
            self.events
                .emit(crate::session::mcp_servers::build_config_resolved_event(
                    &mcp_server_configs,
                    cwd,
                ));
        }
        let configs_to_start: Vec<_> = mcp_server_configs
            .iter()
            .filter(|c| !existing_client_names.contains(mcp_server_name(c)))
            .cloned()
            .collect();
        // MC-03: the installed (admitted) objects again through the gate right before launch.
        let mut configs_to_start =
            crate::session::mcp_admission::admit_installed(&configs_to_start);
        // F2-SHARE: opted-in servers reserved in the host's pool leave the private path (cache, lazy start, spawn).
        let shared_reserved = self
            .reserve_shared(&mut configs_to_start, &server_ids, generation == 0)
            .await;
        let layers = McpLayers::load();
        // F2 A1: only covered (stamped) launches get a tool cache; uncovered sources have no digest to key it.
        let cache_keys: CacheKeys = if layers.tool_cache() {
            configs_to_start
                .iter()
                .filter_map(|a| {
                    let stamp = cache_write_stamp(a.server())?;
                    Some((a.name().to_string(), stamp))
                })
                .collect()
        } else {
            std::collections::HashMap::new()
        };
        let read_cache_keys: CacheKeys = configs_to_start
            .iter()
            .filter(|launch| {
                cache_keys.contains_key(launch.name()) && !replaced_names.contains(launch.name())
            })
            .filter_map(|launch| {
                Some((
                    launch.name().to_owned(),
                    crate::util::config::mcp_approvals::read_tool_cache_stamp(launch.server())?,
                ))
            })
            .collect();
        let deferred = self
            .take_deferred_launches(&mut configs_to_start, &layers, &read_cache_keys)
            .await;
        let server_count = {
            let st = self.mcp_state.lock().await;
            // Count before publication, since a tool call can start an idle server during init.
            let idle = st
                .owned_clients
                .iter()
                .filter(|(name, c)| c.starts_on_first_use() && st.cached.contains(*name))
                .count()
                + deferred.len();
            (mcp_server_configs.len() + acp_pending_names.len()).saturating_sub(idle) as u32
        };
        let progress_gateway = self.notifications.gateway.clone();
        let progress_session = self.session_info.id.0.clone();
        let progress = move |state: &crate::session::mcp_servers::McpState| {
            let Some((total, connected, pending)) = state.population_progress() else {
                return;
            };
            if let Ok(params) = serde_json::value::to_raw_value(&serde_json::json!({
                "total": total,
                "connected": connected,
                "pending": pending,
                "sessionId": progress_session.as_ref(),
            })) {
                progress_gateway.forward_fire_and_forget(acp::ExtNotification::new(
                    crate::extensions::mcp::mcp_methods::INIT_PROGRESS,
                    params.into(),
                ));
            }
        };
        {
            let mut mcp_state = self.mcp_state.lock().await;
            mcp_state.set_population_work(
                generation,
                configs_to_start
                    .iter()
                    .map(|launch| launch.name().to_owned())
                    .chain(shared_reserved.iter().map(|(name, _)| name.clone()))
                    .chain(acp_pending_names.iter().cloned())
                    .chain(retained_work.keys().cloned()),
            );
            let scheduled: std::collections::HashSet<&str> = configs_to_start
                .iter()
                .map(|c| c.name())
                .chain(shared_reserved.iter().map(|(name, _)| name.as_str()))
                .chain(acp_pending_names.iter().map(String::as_str))
                .chain(deferred.iter().map(|(launch, _)| launch.name()))
                .collect();
            for config in &mcp_server_configs {
                let name = mcp_server_name(config);
                if !existing_client_names.contains(name)
                    && !scheduled.contains(name)
                    && mcp_state.server_id(name) == server_ids.get(name).copied()
                {
                    mcp_state.mark_server_ready(name);
                }
            }
            if mcp_state.generation() == generation {
                progress(&mcp_state);
            }
        }
        self.mcp_connecting_reminder_injected.set(false);
        self.publish_deferred_servers(deferred, &meta_config_map, &server_ids)
            .await;
        if configs_to_start.is_empty()
            && shared_reserved.is_empty()
            && acp_pending_names.is_empty()
            && retained_work.is_empty()
        {
            self.complete_empty_mcp_init(generation).await;
            return;
        }
        let mut timer = crate::instrumentation_timer!("session.mcp_init");
        timer.with_field("session_id", self.session_info.id.0.as_ref());
        timer.with_field("server_count", configs_to_start.len() as u64);
        tracing::info!(
            "Starting MCP initialization ({} new servers, {} already initialized, strategy: {:?})",
            configs_to_start.len(),
            existing_client_names.len(),
            self.mcp_strategy.get()
        );
        let session_id = self.session_info.id.0.as_ref();
        tokio::task::yield_now().await;
        let cwd: &std::path::Path = &self.session_info.cwd_path();
        let start_servers: Vec<acp::McpServer> = configs_to_start
            .iter()
            .map(|a| a.server().clone())
            .collect();
        let oauth_config_map = self.spawn_oauth_config_map(cwd, &start_servers);
        let spawn_writer = self.events.writer();
        let ctx = crate::session::mcp_servers::McpSpawnCtx::for_session(
            session_id,
            &spawn_writer,
            OauthInteractivity::from_non_interactive(self.attach_non_interactive.get()),
            self.tool_context.process_scope.as_ref(),
        );
        let ctx = ctx
            .with_deferred_check(self.stdio_start_check(&configs_to_start))
            .with_server_scopes(&*self.mcp_state.lock().await, &server_ids);
        let start_names: Vec<_> = configs_to_start
            .iter()
            .map(|launch| launch.name().to_owned())
            .collect();
        let mcp_results = build_pending_clients(
            &self.mcp_state,
            configs_to_start,
            &acp_pending_names,
            Some(cwd),
            &meta_config_map,
            &oauth_config_map,
            &ctx,
        )
        .await;
        tokio::task::yield_now().await;
        let mut mcp_state = self.mcp_state.lock().await;
        let mut spawn_failed = false;
        let mcp_clients: Vec<_> = mcp_results
            .into_iter()
            .enumerate()
            .filter_map(|(index, result)| match result {
                Ok(client) => {
                    tracing::debug!("MCP server '{}' spawned", client.server_name());
                    Some(client)
                }
                Err(e) => {
                    let name = start_names.get(index)?;
                    let id = server_ids[name];
                    if mcp_state.server_id(name) != Some(id) {
                        return None;
                    }
                    let cfg = mcp_server_configs
                        .iter()
                        .find(|c| mcp_server_name(c) == name);
                    let detail = e.safe_detail();
                    let kind = e.failure_kind();
                    if e.is_auth_rejection() {
                        mcp_state.record_init_failure(name, true, None);
                    } else {
                        if e.is_unreachable() {
                            mcp_state.record_unreachable_failure(name, detail.clone());
                        } else {
                            mcp_state.record_init_failure(name, false, Some(detail.clone()));
                        }
                        let stdio_dispatcher = cfg
                            .is_some_and(|c| matches!(c, acp::McpServer::Stdio(_)))
                            .then(|| mcp_state.client_event_tx())
                            .flatten();
                        push_start_failed_status(
                            &self.notifications.gateway,
                            session_id,
                            name,
                            Some(&detail),
                            kind,
                        );
                        if let Some(tx) = stdio_dispatcher {
                            use fuigo_mcp::servers::{McpClientEvent, McpEventSource};
                            let _ = tx.send(McpClientEvent::Owned {
                                source: McpEventSource {
                                    server_id: id,
                                    client_id: None,
                                },
                                event: Box::new(McpClientEvent::HandshakeFailed {
                                    server: name.clone(),
                                    reason: detail,
                                    failure: kind,
                                }),
                            });
                        }
                    }
                    mcp_state.mark_server_ready(name);
                    spawn_failed = true;
                    self.events
                        .emit(fuigo_session_events::Event::McpServerFailed {
                            server_name: name.clone(),
                            transport: cfg.map(|c| mcp_transport_str(c).to_string()),
                            target: cfg.map(mcp_target_str),
                            error_type: e.error_category(),
                            error_message: e.safe_detail(),
                            duration_ms: None,
                            timeout_sec: None,
                        });
                    None
                }
            })
            .collect();
        if spawn_failed && mcp_state.generation() == generation {
            progress(&mcp_state);
        }
        drop(mcp_state);
        let mcp_clients: Vec<std::sync::Arc<crate::session::mcp_servers::McpClient>> =
            mcp_clients.into_iter().map(std::sync::Arc::new).collect();
        // The inherited tools go on the bridge before anything can wake a turn: a cached own server releases a waiting
        // turn at once (`wait_for_mcp_initialized`), so they cannot wait for the handshakes. A slow or dead inherited
        // server is bounded as a relist is; the background task then registers what is left, as before.
        Box::pin(self.register_inherited_with_startup_bound()).await;
        let cache_hits = self
            .register_cached_tools(&mcp_clients, &read_cache_keys, &server_ids)
            .await;
        {
            let mut state = self.mcp_state.lock().await;
            if state.generation() == generation {
                state.finish_init();
            }
        }
        #[cfg(test)]
        let fallback = (
            self.tool_bridge_handle(),
            self.managed_mcp_handle.clone(),
            self.tool_metadata_snapshot.clone(),
            Arc::clone(&self.mcp_reminder_dirty),
        );
        let mcp_state_bg = std::sync::Arc::clone(&self.mcp_state);
        let gateway = self.notifications.gateway.clone();
        let mcp_handshakes_done = Arc::clone(&self.mcp_handshakes_done);
        let session_id_owned = self.session_info.id.0.clone();
        let server_transport_map: std::collections::HashMap<String, &'static str> =
            mcp_server_configs
                .iter()
                .map(|c| (mcp_server_name(c).to_string(), mcp_transport_str(c)))
                .collect();
        let server_target_map: std::collections::HashMap<String, String> = mcp_server_configs
            .iter()
            .map(|c| (mcp_server_name(c).to_string(), mcp_target_str(c)))
            .collect();
        let scope_cwd: &std::path::Path = &self.session_info.cwd_path();
        let server_scope_map: std::collections::HashMap<String, &'static str> = mcp_server_configs
            .iter()
            .map(|c| {
                let n = mcp_server_name(c);
                (
                    n.to_string(),
                    crate::util::config::mcp_server_scope(n, scope_cwd),
                )
            })
            .collect();
        let mcp_strategy = self.mcp_strategy.get();
        let is_reinit = !existing_client_names.is_empty();
        let event_writer = self.events.writer();
        let me_bg = self.me.clone();
        tokio::task::spawn_local(instrument_task!(
            "session.mcp_init_task",
            Parent::Root,
            async move {
                let handshake_start = std::time::Instant::now();

                // Must precede the handshakes: notifications during them are otherwise lost for good
                let dispatcher_event_tx = {
                    let state = mcp_state_bg.lock().await;
                    if !cache_hits.is_empty() && state.generation() == generation {
                        progress(&state);
                    }
                    state.client_event_tx()
                };

                // Run all handshakes in parallel (outside lock), emitting progress notifications as each server completes
                // The pager can then show incremental "MCP (3/7)" status in the top bar
                use futures::FutureExt;
                use futures::stream::StreamExt;
                let mut futs = futures::stream::FuturesUnordered::new();
                for client in mcp_clients.iter() {
                    let mcp_state = std::sync::Arc::clone(&mcp_state_bg);
                    let ew = event_writer.clone();
                    let transport = server_transport_map
                        .get(client.server_name())
                        .copied()
                        .unwrap_or("unknown")
                        .to_string();
                    let target = server_target_map
                        .get(client.server_name())
                        .cloned()
                        .unwrap_or_default();
                    let task_event_tx = dispatcher_event_tx.clone();
                    let pre_published = cache_hits.contains_key(client.server_name());
                    futs.push(
                        async move {
                            let server_name = client.server_name().to_string();
                            let server_start = std::time::Instant::now();
                            let timeout_sec = client.startup_timeout_sec();
                            ew.emit(fuigo_session_events::Event::McpServerStarting {
                                server_name: server_name.clone(),
                                transport: transport.clone(),
                                target,
                                timeout_sec,
                            });
                            // Must precede the handshake: the handler built during it snapshots this slot.
                            // A client published from the tool cache got its senders then (F2 A1).
                            {
                                let mut state = mcp_state.lock().await;
                                state.note_starting_client(client);
                                if !pre_published {
                                    if let Some(tx) = task_event_tx {
                                        client.set_event_tx(Some(tx));
                                    }
                                    attach_elicitation_tx(&state, client);
                                }
                            }
                            // The progress loop below only finishes once every future resolves, so one
                            // hung server must not hold up the others' completion signal — a server
                            // that connects then stalls on `tools/list` would block `mcp_initialized`
                            // forever and hang the pager's "Connecting MCPs (N/M)…" spinner.
                            // `get_tool_registrations` owns that bound: it covers the handshake's worst
                            // case (probe phase, protocol-version fallback, OAuth refresh retry) plus
                            // the first `tools/list`. A `timeout_sec`-derived wrapper here cannot see
                            // any of those and would cut a legitimate handshake short.
                            let registrations = tokio::select! {
                                biased;
                                _ = client.retired() => return None,
                                result = client.get_tools_and_registrations(mcp_state) => result,
                            };
                            Some(match registrations {
                                Ok(handles) => {
                                    Ok((server_name, handles, server_start.elapsed(), timeout_sec))
                                }
                                Err(e) => {
                                    // Login can only rebuild HTTP clients; other transports keep init_failed.
                                    let needs_auth = client.init_failure_needs_auth(&e);
                                    // The same classifier the dispatcher's push uses (`start_failure_kind`)
                                    let failure_kind = client.start_failure_kind(&e);
                                    tracing::warn!(
                                        server = server_name.as_str(),
                                        elapsed_ms = server_start.elapsed().as_millis() as u64,
                                        timeout_sec,
                                        error = %e.safe_detail(),
                                        needs_auth,
                                        ?failure_kind,
                                        "MCP server failed to initialize"
                                    );
                                    Err((
                                        server_name,
                                        e,
                                        needs_auth,
                                        failure_kind,
                                        server_start.elapsed(),
                                        timeout_sec,
                                    ))
                                }
                            })
                        }
                        .boxed_local(),
                    );
                }
                // F2-SHARE: a reserved server settles like the others; one whose sharing fails starts privately here.
                // A shared server's watch starts once the settle below installed its listing: a change the watch
                // relists before that would be replaced by this older listing.
                let pending_watches: std::rc::Rc<
                    std::cell::RefCell<Vec<(String, super::mcp_share::ShareWatch)>>,
                > = Default::default();
                for (server_name, reservation) in shared_reserved {
                    let mcp_state = std::sync::Arc::clone(&mcp_state_bg);
                    let me = me_bg.clone();
                    let pending_watches = pending_watches.clone();
                    let id = server_ids[&server_name];
                    futs.push(async move {
                        let server_start = std::time::Instant::now();
                        let lifetime = mcp_state.lock().await.server_lifetime(&server_name, id)?;
                        let shared = tokio::select! {
                            biased;
                            _ = lifetime.cancelled() => return None,
                            result = super::mcp_share::publish_reserved(
                                &me, &mcp_state, id, &server_name, reservation,
                            ) => result,
                        };
                        let actor = me.upgrade();
                        let result = match (shared, actor.as_ref()) {
                            (Ok((listing, watch)), Some(_)) => {
                                pending_watches.borrow_mut().push((server_name.clone(), watch));
                                Ok(listing)
                            }
                            (Ok((listing, _)), None) => Ok(listing),
                            (Err(reason), Some(actor)) => {
                                tracing::info!(server = %server_name, %reason, "MCP server runs privately");
                                tokio::select! {
                                    biased;
                                    _ = lifetime.cancelled() => return None,
                                    result = actor.start_shared_privately(&server_name, id) => result,
                                }
                            }
                            (Err(reason), None) => Err(fuigo_mcp::servers::McpError::ClientError(reason)),
                        };
                        let timeout_sec = crate::util::config::resolved_mcp_startup_timeout_secs();
                        Some(match result {
                            Ok(listing) => Ok((server_name, listing, server_start.elapsed(), timeout_sec)),
                            Err(e) => {
                                let kind = fuigo_mcp::servers::stdio_start_failure_kind(&e);
                                Err((server_name, e, false, kind, server_start.elapsed(), timeout_sec))
                            }
                        })
                    }.boxed_local());
                }

                let emit_tools_changed = |ui_tools: std::collections::HashMap<
                    String,
                    Vec<crate::extensions::mcp::McpToolEntry>,
                >| {
                    // Each payload carries `sessionId` so the pager routes via `find_session_match` rather than falling back to `app.active_view`
                    for (server_name, tools) in ui_tools {
                        let payload = crate::extensions::mcp::McpToolsChanged {
                            session_id: session_id_owned.to_string(),
                            server_name,
                            tools,
                        };
                        if let Ok(params) = serde_json::value::to_raw_value(&payload) {
                            gateway.forward_fire_and_forget(acp::ExtNotification::new(
                                crate::extensions::mcp::mcp_methods::TOOLS_CHANGED,
                                params.into(),
                            ));
                        }
                    }
                };
                let start_watches = |settled: &std::collections::HashSet<String>| {
                    let ready: Vec<_> = {
                        let mut pending = pending_watches.borrow_mut();
                        let (ready, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut *pending)
                            .into_iter()
                            .partition(|(name, _)| settled.contains(name));
                        *pending = rest;
                        ready
                    };
                    let me = me_bg.clone();
                    async move {
                        if let Some(actor) = me.upgrade() {
                            for (name, watch) in ready {
                                actor.watch_shared(name, watch).await;
                            }
                        }
                    }
                };
                let mut handle_results = Vec::with_capacity(futs.len());
                // Each server settles (registered, published, announced to clients) as soon as it answers, so a slow or
                // silent one does not hold back the others' tools. Results that are ready together settle together:
                // one tool-list change for them, not one each. Waiters (a Blocking turn and the prompt-prefix wait of its
                // first request) are woken only once no uncached server is still handshaking, as before: a Blocking turn
                // still waits for every server (or its timeout), so its first request carries the full, stable list. Only
                // a turn that does not wait (Progressive) can see a list that grows, once per answering batch.
                let mut live_instructions = std::collections::HashMap::new();
                let mut cache_writes: Vec<(String, Vec<fuigo_mcp::tool_cache::Tool>)> = Vec::new();

                let mut ui_tools_by_server: std::collections::HashMap<
                    String,
                    Vec<crate::extensions::mcp::McpToolEntry>,
                > = std::collections::HashMap::new();

                let mut servers_succeeded: u32 = 0;
                let mut servers_failed: u32 = 0;
                let mut servers_auth_required: u32 = 0;
                let mut total_tools_registered: u32 = 0;
                let mut failed_server_names: Vec<String> = Vec::new();
                loop {
                    let mut arrived: Vec<_> = futs.next().await.into_iter().collect();
                    let finished = arrived.is_empty();
                    while !finished && let Some(Some(r)) = futs.next().now_or_never() {
                        arrived.push(r);
                    }
                    for result in arrived.into_iter().flatten() {
                        let (Ok((name, ..)) | Err((name, ..))) = &result;
                        if cache_keys.contains_key(name)
                            && let Some(c) = mcp_clients.iter().find(|c| c.server_name() == name)
                        {
                            live_instructions.insert(name.clone(), c.live_instructions().await);
                        }
                        handle_results.push(result);
                    }
                    if !finished && futs.is_empty() {
                        continue;
                    }
                    let actor = me_bg.upgrade();
                    let mut batch_names = std::collections::HashSet::new();
                    let mut mcp_state = mcp_state_bg.lock().await;
                    let tool_bridge = match actor.as_ref() {
                        Some(actor) => actor.tool_bridge_handle(),
                        #[cfg(test)]
                        None => fallback.0.clone(),
                        #[cfg(not(test))]
                        None => return,
                    };
                    let mut returned = false;
                    for result in std::mem::take(&mut handle_results) {
                        let (Ok((name, ..)) | Err((name, ..))) = &result;
                        if mcp_state.server_id(name) != server_ids.get(name).copied() {
                            continue;
                        }
                        if let Some(expected) = mcp_clients
                            .iter()
                            .find(|client| client.server_name() == name)
                            && mcp_state
                                .owned_clients
                                .get(name)
                                .is_some_and(|current| !Arc::ptr_eq(current, expected))
                        {
                            continue;
                        }
                        returned |= mcp_state.tracks_population_progress(name);
                        match result {
                            Ok((
                                server_name,
                                (live_tools, registrations),
                                elapsed,
                                timeout_sec,
                            )) => {
                                if !mcp_state.settle_tool_list(
                                    &server_name,
                                    list_sequences[&server_name],
                                    true,
                                    true,
                                ) {
                                    continue;
                                }
                                batch_names.insert(server_name.clone());
                                mcp_state.auth_required.remove(&server_name);
                                mcp_state.clear_init_failed(&server_name);
                                let cached = cache_hits.get(&server_name);
                                let tools_unchanged = cached.is_some_and(|(tools, _)| {
                                    fuigo_mcp::tool_cache::same_tools(tools, &live_tools)
                                });
                                if !tools_unchanged {
                                    if cached.is_some() {
                                        ui_tools_by_server.entry(server_name.clone()).or_default();
                                    }
                                    drop_server_tools(&server_name, &mut mcp_state, &tool_bridge);
                                }
                                mcp_state
                                    .listed_tools
                                    .insert(server_name.clone(), live_tools.clone());
                                let live_instr =
                                    live_instructions.get(&server_name).cloned().flatten();
                                let entry_unchanged = tools_unchanged
                                    && cached.is_some_and(|(_, instr)| *instr == live_instr);
                                if !entry_unchanged
                                    && cache_keys.contains_key(&server_name)
                                    && mcp_clients.iter().any(|client| {
                                        client.server_name() == server_name && !client.has_auth()
                                    })
                                {
                                    cache_writes.push((server_name.clone(), live_tools));
                                }
                                tracing::info!(
                                    server = %server_name,
                                    elapsed_ms = elapsed.as_millis() as u64,
                                    timeout_sec,
                                    tool_count = registrations.len(),
                                    "MCP handshake succeeded",
                                );
                                let tool_count = registrations.len() as u32;
                                let registered_tool_names: Vec<String> = registrations
                                    .iter()
                                    .map(|r| {
                                        let prefix = format!(
                                            "{}{}",
                                            server_name,
                                            crate::session::mcp_servers::MCP_TOOL_NAME_DELIMITER
                                        );
                                        r.name.strip_prefix(&prefix).unwrap_or(&r.name).to_string()
                                    })
                                    .collect();
                                if tools_unchanged {
                                    tracing::debug!(
                                        server = %server_name,
                                        "MCP live tool list matches the cache; nothing re-registered"
                                    );
                                } else {
                                    register_server_tools(
                                        &server_name,
                                        registrations,
                                        &mut mcp_state,
                                        &tool_bridge,
                                        &event_writer,
                                        &mut ui_tools_by_server,
                                    )
                                    .await;
                                }
                                let transport_enum = match server_transport_map
                                    .get(server_name.as_str())
                                    .copied()
                                    .unwrap_or("unknown")
                                {
                                    "stdio" => fuigo_telemetry::events::McpTransport::Stdio,
                                    "sse" => fuigo_telemetry::events::McpTransport::Sse,
                                    _ => fuigo_telemetry::events::McpTransport::Http,
                                };
                                debug_assert!(
                                    fuigo_telemetry::activity::MCP_SERVERS_CONNECTED.get() >= 1,
                                    "McpServerConnected must stamp a self-inclusive count"
                                );
                                fuigo_telemetry::session_ctx::log_event(
                                    fuigo_telemetry::events::McpServerConnected {
                                        server_name: server_name.clone(),
                                        tool_count,
                                        transport: transport_enum,
                                        duration_ms: elapsed.as_millis() as u64,
                                    },
                                );
                                let transport_str = server_transport_map
                                    .get(server_name.as_str())
                                    .copied()
                                    .unwrap_or("unknown");
                                event_writer.emit(
                                    fuigo_session_events::Event::McpServerConnected {
                                        server_name: server_name.clone(),
                                        transport: transport_str.to_string(),
                                        tool_count,
                                        duration_ms: elapsed.as_millis() as u64,
                                        tools: registered_tool_names,
                                    },
                                );
                                crate::session::telemetry::emit_mcp_connection_span(
                                    "connected",
                                    server_name.as_str(),
                                    transport_str,
                                    server_scope_map
                                        .get(server_name.as_str())
                                        .copied()
                                        .unwrap_or("unknown"),
                                    Some(elapsed.as_millis() as i64),
                                    Some(tool_count as i64),
                                    None,
                                );
                                servers_succeeded += 1;
                                total_tools_registered += tool_count;
                            }
                            Err((
                                server_name,
                                ref e,
                                needs_auth,
                                failure_kind,
                                elapsed,
                                timeout_sec,
                            )) => {
                                if !mcp_state.settle_tool_list(
                                    &server_name,
                                    list_sequences[&server_name],
                                    false,
                                    true,
                                ) {
                                    continue;
                                }
                                use fuigo_mcp::servers::LivenessCheck;
                                let initial =
                                    mcp_clients.iter().find(|c| c.server_name() == server_name);
                                let client =
                                    initial.or_else(|| mcp_state.owned_clients.get(&server_name));
                                let ready = if let Some(client) = client {
                                    let live = client.liveness_check().await;
                                    live == LivenessCheck::Healthy
                                        || (initial.is_some()
                                            && live == LivenessCheck::TransportClosed)
                                } else {
                                    false
                                };
                                if ready
                                    || needs_auth
                                    || client.is_some_and(|client| client.is_http())
                                {
                                    batch_names.insert(server_name.clone());
                                } else {
                                    if mcp_state.owned_clients.remove(&server_name).is_some()
                                        && initial.is_none()
                                    {
                                        mcp_state.pause_share_retry(
                                            &server_name,
                                            server_ids[&server_name],
                                        );
                                    }
                                }
                                let error_cat = if needs_auth {
                                    fuigo_session_events::McpErrorCategory::AuthRequired
                                } else {
                                    e.error_category()
                                };
                                let error_type_label = match error_cat {
                                    fuigo_session_events::McpErrorCategory::AuthRequired => {
                                        fuigo_telemetry::events::McpErrorType::Auth
                                    }
                                    fuigo_session_events::McpErrorCategory::Timeout => {
                                        fuigo_telemetry::events::McpErrorType::Timeout
                                    }
                                    _ => fuigo_telemetry::events::McpErrorType::HandshakeFailed,
                                };
                                fuigo_telemetry::session_ctx::log_event(
                                    fuigo_telemetry::events::McpServerFailed {
                                        server_name: server_name.clone(),
                                        error_type: error_type_label,
                                        duration_ms: elapsed.as_millis() as u64,
                                        timeout_sec,
                                    },
                                );
                                let transport_str = server_transport_map
                                    .get(server_name.as_str())
                                    .copied()
                                    .unwrap_or("unknown");
                                crate::session::telemetry::emit_mcp_connection_span(
                                    "failed",
                                    server_name.as_str(),
                                    transport_str,
                                    server_scope_map
                                        .get(server_name.as_str())
                                        .copied()
                                        .unwrap_or("unknown"),
                                    Some(elapsed.as_millis() as i64),
                                    None,
                                    Some(error_type_label.as_str()),
                                );
                                event_writer.emit(fuigo_session_events::Event::McpServerFailed {
                                    server_name: server_name.clone(),
                                    transport: Some(transport_str.to_string()),
                                    target: server_target_map.get(server_name.as_str()).cloned(),
                                    error_type: error_cat,
                                    error_message: e.safe_detail(),
                                    duration_ms: Some(elapsed.as_millis() as u64),
                                    timeout_sec: Some(timeout_sec),
                                });
                                servers_failed += 1;
                                failed_server_names.push(server_name.clone());
                                if cache_hits.contains_key(&server_name) {
                                    ui_tools_by_server.entry(server_name.clone()).or_default();
                                    drop_server_tools(&server_name, &mut mcp_state, &tool_bridge);
                                    mcp_state.listed_tools.remove(&server_name);
                                }
                                if needs_auth {
                                    servers_auth_required += 1;
                                }
                                // Record the failure for status reporting
                                // Auth failures are owned by `auth_required`; the auth recovery path clears them
                                // Every other failure, including a handshake that succeeded but timed out on `tools/list`, goes to `init_failed`
                                // Those servers surface as Unavailable
                                // Keeping the two disjoint means a server that later authenticates is not left stuck Unavailable with zero tools
                                // Stash the real cause for the model-facing MCP reminder rather than a bare "connection failed"
                                let detail = e.safe_detail();
                                // A failed start is also pushed as a server_status delta from here: the dispatcher only
                                // pushes one when the failure reaches `ensure_initialized` (a spawn failure may not), and a
                                // headless run has no `/mcps` modal to read `init_failed` from. A repeat of the
                                // dispatcher's push is harmless: clients patch the same row, headless reports a name once.
                                // Gated on the typed kind, not on `needs_auth`: an HTTP error that only reads like auth is
                                // `needs_auth` for the sign-in flow but still gets its (sixth-reason) line.
                                if failure_kind != fuigo_mcp::servers::McpFailureKind::NeedsAuth {
                                    push_start_failed_status(
                                        &gateway,
                                        session_id_owned.as_ref(),
                                        &server_name,
                                        Some(&detail),
                                        failure_kind,
                                    );
                                }
                                if !needs_auth && e.is_connect_failure() {
                                    // Disk-only spawn can't observe connectivity; the unreachable-retry schedule starts here
                                    mcp_state.record_unreachable_failure(&server_name, detail);
                                } else {
                                    mcp_state.record_init_failure(
                                        &server_name,
                                        needs_auth,
                                        Some(detail),
                                    );
                                }
                            }
                        }
                    }

                    if returned {
                        progress(&mcp_state);
                    }

                    // The clone already carries the sender wired earlier.
                    for name in &batch_names {
                        let client = mcp_clients
                            .iter()
                            .find(|c| c.server_name() == name)
                            .or_else(|| mcp_state.owned_clients.get(name))
                            .cloned();
                        let Some(arc) = client else { continue };
                        // Publish first so an already closed Ready transport has an owner for its watcher event.
                        if !cache_hits.contains_key(name) {
                            mcp_state.owned_clients.insert(name.clone(), arc.clone());
                        }
                        let _ = arc
                            .arm_liveness_watcher(fuigo_mcp::liveness::DEFAULT_POLL_INTERVAL)
                            .await;
                    }
                    if mcp_state.all_handshaking_cached() {
                        mcp_handshakes_done.notify_waiters();
                    }
                    emit_tools_changed(std::mem::take(&mut ui_tools_by_server));
                    drop(mcp_state);
                    if let Some(actor) = actor {
                        actor.refresh_mcp_snapshot_and_schedule_reminder().await;
                    }

                    start_watches(&batch_names).await;
                    if !finished {
                        continue;
                    }

                    fuigo_telemetry::session_ctx::log_event(
                        fuigo_telemetry::events::McpInitCompleted {
                            total_duration_ms: handshake_start.elapsed().as_millis() as u64,
                            server_count,
                            servers_succeeded,
                            servers_failed,
                            servers_auth_required,
                            total_tools_registered,
                            strategy: mcp_strategy,
                            is_reinit,
                        },
                    );
                    event_writer.emit(fuigo_session_events::Event::McpInitCompleted {
                        total_servers: server_count,
                        succeeded: servers_succeeded,
                        failed: servers_failed,
                        auth_required: servers_auth_required,
                        total_tools: total_tools_registered,
                        duration_ms: handshake_start.elapsed().as_millis() as u64,
                        is_reinit,
                        failed_servers: failed_server_names,
                    });
                    break;
                }
                drop(futs);

                if let Some(actor) = me_bg.upgrade() {
                    actor
                        .finish_mcp_population(generation, handshake_start.elapsed(), false)
                        .await;
                } else {
                    #[cfg(test)]
                    if await_population(&mcp_state_bg, generation).await {
                        refresh_mcp_snapshot_and_schedule_reminder_with(
                            fallback.0.clone(),
                            mcp_state_bg.clone(),
                            fallback.1,
                            fallback.2,
                            fallback.3,
                            true,
                            &Default::default(),
                            None,
                        )
                        .await;
                        announce_mcp_population(
                            &mcp_state_bg,
                            &gateway,
                            &mcp_handshakes_done,
                            session_id_owned.as_ref(),
                            &fallback.0,
                            generation,
                            handshake_start.elapsed(),
                            false,
                        )
                        .await;
                    }
                }

                // After `mcp_initialized`, which clears the pager's "connecting" indicator: the queued writes wait for
                // the approvals-store lock, and nothing a turn or the indicator needs waits for them.
                for (server_name, tools) in cache_writes {
                    let owner = (
                        server_ids.get(&server_name).copied(),
                        list_sequences[&server_name],
                        mcp_clients
                            .iter()
                            .find(|c| c.server_name() == server_name)
                            .map(|c| c.client_id()),
                    );
                    if let Some(stamp) = cache_keys.get(&server_name) {
                        let instructions = live_instructions.get(&server_name).cloned().flatten();
                        write_tool_cache_off_reactor(
                            &mcp_state_bg,
                            stamp.key.clone(),
                            stamp.digest.clone(),
                            server_name,
                            tools,
                            instructions,
                            owner,
                        )
                        .await;
                    }
                }
            }
        ));
    }
    /// Summaries of the currently connected MCP servers, from the live tool-metadata snapshot.
    /// The single source for every consumer of the server list.
    pub(crate) fn connected_server_summaries(
        &self,
    ) -> Vec<fuigo_tools::types::tool_index::ServerSummary> {
        use fuigo_tools::types::tool_index::ToolSearchIndex;
        crate::session::tool_index::Bm25ToolSearchIndex::new(self.tool_metadata_snapshot.clone())
            .list_server_summaries()
    }
    /// Render the tool usage hint appended to every injected MCP reminder body, with the session's tool names substituted.
    /// Shared by the injector and the `/context` estimate.
    /// `None` when the template fails to render.
    async fn rendered_mcp_hint(&self) -> Option<String> {
        let hint_template = "\nTo use MCP tools, you MUST call `${{ tools.by_kind.search_tool }}` first to retrieve the tool's input schema before calling `${{ tools.by_kind.use_tool }}`. NEVER guess parameter names — always use the exact schema returned by `${{ tools.by_kind.search_tool }}`.";
        self.tool_bridge_handle()
            .render_prompt(hint_template, &serde_json::json!({}))
            .await
    }
    /// The full MCP announcement for the current server set, for `/context` accounting.
    /// It is the server listing plus the tool usage hint, as [`Self::maybe_inject_mcp_reminder`] injects in `Full` mode.
    ///
    /// Returns `None` when no servers are connected, or when the active template carries MCP in its first user message rather than in reminders.
    /// Known approximations: the default reminder mode is `Delta`, which injects incremental texts rather than this full listing.
    /// Each delta carries its own copy of the hint.
    /// The transient failed or connecting sections and the `<system-reminder>` wrapper are not counted.
    pub(super) async fn mcp_announcement_snapshot(&self) -> Option<McpAnnouncementSnapshot> {
        let server_summaries = self.connected_server_summaries();
        let mut text =
            fuigo_tools::implementations::search_tool::build_server_reminder(&server_summaries)?;
        if let Some(hint) = self.rendered_mcp_hint().await {
            text.push_str(&hint);
        }
        Some(McpAnnouncementSnapshot {
            text,
            server_count: server_summaries.len(),
        })
    }
}
/// The MCP server announcement as rendered by `mcp_announcement_snapshot`.
/// The MCP counterpart of `SkillListingSnapshot`.
pub(super) struct McpAnnouncementSnapshot {
    /// The announcement body: server listing plus the tool usage hint.
    pub(super) text: String,
    pub(super) server_count: usize,
}
/// Render the "MCP servers currently connecting" system reminder (pure rendering; see `maybe_inject_mcp_connecting_reminder`).
///
/// Sessions that declared `startupHints.deliveryTools` get different guidance.
/// On surfaces that declare delivery tools the user sees output only through those MCP tools (e.g. a message-posting tool).
/// The servers providing them are exactly the ones listed as still connecting.
/// The default wording ("proceed with what you can do in the meantime") steers the model into answering in plain text and ending the turn.
/// On such surfaces that means replying into a void.
/// Keying on the explicit opt-in rather than on `nonInteractive` keeps the default for every other client.
/// SDK/stdio consumers DO read plain-text responses, and subagents report to their parent.
/// Declaring sessions typically also run `McpInitStrategy::Blocking`, so handshakes are awaited at turn start.
/// The servers are expected to become ready while the model works.
/// The right guidance there is to keep working and deliver through the tool, not to skip it.
pub(super) fn format_mcp_connecting_reminder(
    connecting: &[String],
    delivery_tools: &[String],
) -> String {
    let mut text =
        "MCP servers currently connecting (tools will become available shortly):\n".to_string();
    for name in connecting {
        text.push_str(&format!("- {name}\n"));
    }
    if delivery_tools.is_empty() {
        text.push_str(
            "\nDo not attempt to use tools from these servers yet. \
             If the user's request likely requires one of these servers, \
             mention that the server is still connecting and proceed with \
             what you can do in the meantime.",
        );
    } else {
        text.push_str(&format!(
            "\nThese servers are being awaited and their tools are expected \
             to become available as you work — use them normally, and if a \
             call reports the tool as unavailable, retry it after your other \
             work rather than giving up. User-visible output from this \
             session is delivered ONLY through: {}. Do NOT end the turn \
             without delivering your answer through the appropriate \
             delivery tool.",
            delivery_tools.join(", ")
        ));
    }
    text
}

#[cfg(test)]
pub(crate) mod cache_init_tests {
    use super::super::support::create_test_actor;
    use agent_client_protocol as acp;
    use std::collections::HashMap;
    use std::sync::Arc;

    fn tool(name: &str) -> fuigo_mcp::tool_cache::Tool {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "description": "fixture tool",
            "inputSchema": {"type": "object", "properties": {}},
        }))
        .expect("tool fixture")
    }

    /// A key no other test uses: tests in one process share `$FUIGO_HOME`'s store and cache directory.
    fn unique_key(tag: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        static FORGET_OLD_RUNS: std::sync::Once = std::sync::Once::new();
        FORGET_OLD_RUNS.call_once(|| {
            let age = std::time::Duration::from_secs(600).as_nanos();
            crate::util::config::mcp_approvals::forget_test_entries_before(nanos - age);
        });
        format!("test\0{tag}\0{}\0{nanos}", std::process::id())
    }

    fn test_stamp(key: &str) -> crate::util::config::mcp_approvals::AdmissionStamp {
        crate::util::config::mcp_approvals::AdmissionStamp {
            key: key.to_string(),
            digest: "d1".to_string(),
            origin: "test".to_string(),
            lazy: None,
            local_share: None,
            oauth: None,
        }
    }

    /// A client that is never Ready (nothing listens on the discard port) and is never started here.
    fn idle_client(name: &str) -> Arc<crate::session::mcp_servers::McpClient> {
        Arc::new(crate::session::mcp_servers::McpClient::new_http(
            name.to_string(),
            fuigo_mcp::servers::HttpConfig {
                url: "http://127.0.0.1:9/mcp".to_string(),
                headers: vec![],
                local_agent_endpoint: false,
                bearer_token_file: None,
                headers_helper: None,
            },
            None,
            None,
        ))
    }

    /// (1)(2): a sealed hit registers the cached tools and publishes the client (with its senders) before any
    /// handshake; its cached instructions stand in until Ready.
    #[tokio::test]
    async fn a_sealed_hit_registers_and_publishes_before_the_handshake() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let key = unique_key("hit");
                crate::util::config::mcp_approvals::approve_mcp_definition(&key, "d1").unwrap();
                super::write_tool_cache(
                    &key,
                    "d1",
                    "cachesrv",
                    vec![tool("search")],
                    Some("Use search.".into()),
                );

                let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
                let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
                let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
                {
                    let mut st = actor.mcp_state.lock().await;
                    st.set_client_event_tx(Some(event_tx));
                    st.set_elicitation_tx(Some(fuigo_mcp::elicitation::ElicitationInbox::new()));
                }
                let client = idle_client("cachesrv");
                let keys = HashMap::from([("cachesrv".to_string(), test_stamp(&key))]);
                let ids = actor.mcp_state.lock().await.server_ids();
                let hits = actor
                    .register_cached_tools(&[Arc::clone(&client)], &keys, &ids)
                    .await;

                assert!(hits.contains_key("cachesrv"));
                // (2) the senders are in place before any handshake, which skips its own sender calls.
                assert!(
                    client.event_tx_clone().is_some(),
                    "(2) event sender missing"
                );
                assert!(
                    client.has_elicitation_tx(),
                    "(2) elicitation sender missing"
                );
                {
                    let st = actor.mcp_state.lock().await;
                    assert!(
                        st.owned_clients.contains_key("cachesrv"),
                        "published before the handshake"
                    );
                    assert!(st.cached.contains("cachesrv"));
                }
                let bridge = actor.agent.borrow().tool_bridge().clone();
                let names: Vec<String> = bridge
                    .tool_definitions()
                    .await
                    .iter()
                    .map(|t| t.function.name.clone())
                    .collect();
                assert!(
                    names.iter().any(|n| n == "cachesrv__search"),
                    "cached tool not registered: {names:?}"
                );
                assert_eq!(
                    client.server_instructions().await.as_deref(),
                    Some("Use search.")
                );
            })
            .await;
    }

    #[tokio::test]
    async fn r330_restored_read_keeps_direct_mcp_but_not_dynamic_memory() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (actor, _rx) = super::super::support::build_actor().await;
                let mut def =
                    fuigo_agent::AgentDefinition::builtin_defaults("fuigo-build-plan", "Read only");
                def.tools = vec!["Read".into()];
                let grant = def.profile_grant().unwrap();
                let mut restored = grant.inline_definition(&def.name);
                grant.constrain(&mut restored);
                *actor.agent.borrow_mut() = actor.rebuild_spec.build_agent(restored).await.unwrap();
                let bridge = actor.agent.borrow().tool_bridge().clone();
                actor.register_memory_tools(&bridge).await.unwrap();
                let key = unique_key("r330");
                crate::util::config::mcp_approvals::approve_mcp_definition(&key, "d1").unwrap();
                super::write_tool_cache(&key, "d1", "r330", vec![tool("lookup")], None);
                let keys = HashMap::from([("r330".to_string(), test_stamp(&key))]);
                let ids = actor.mcp_state.lock().await.server_ids();
                actor
                    .register_cached_tools(&[idle_client("r330")], &keys, &ids)
                    .await;
                let mut names: Vec<_> = bridge
                    .tool_definitions()
                    .await
                    .into_iter()
                    .map(|t| t.function.name)
                    .collect();
                names.sort();
                // `search_tool` and `use_tool` stay registered; `sampler_turn` offers them only once a server exists.
                assert_eq!(
                    names,
                    ["r330__lookup", "read_file", "search_tool", "use_tool"]
                );
            })
            .await;
    }

    /// (5) and the seal: a server with no stamp key (client, plugin or managed source) and an entry without a seal
    /// both register nothing.
    #[tokio::test]
    async fn unkeyed_or_unsealed_servers_are_never_cached() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let key = unique_key("unsealed");
                crate::util::config::mcp_approvals::approve_mcp_definition(&key, "d1").unwrap();
                let entry = fuigo_mcp::tool_cache::ToolCacheEntry {
                    v: fuigo_mcp::tool_cache::TOOL_CACHE_VERSION,
                    digest: "d1".into(),
                    server: "unsealed".into(),
                    tools: vec![tool("search")],
                    instructions: None,
                };
                let (bytes, _) = fuigo_mcp::tool_cache::encode(&entry).unwrap();
                fuigo_mcp::tool_cache::write(&key, &bytes);

                let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
                let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
                let keys = HashMap::from([("unsealed".to_string(), test_stamp(&key))]);
                let clients = [idle_client("unsealed"), idle_client("murage_client")];
                let ids = actor.mcp_state.lock().await.server_ids();
                let hits = actor.register_cached_tools(&clients, &keys, &ids).await;
                assert!(hits.is_empty());
                let st = actor.mcp_state.lock().await;
                assert!(st.cached.is_empty());
                assert!(st.owned_clients.is_empty());
            })
            .await;
    }

    /// A failed seal write (here: the digest is not approved) leaves the previous file in place.
    #[test]
    fn a_failed_seal_write_leaves_the_previous_entry() {
        let key = unique_key("failseal");
        crate::util::config::mcp_approvals::approve_mcp_definition(&key, "d1").unwrap();
        super::write_tool_cache(&key, "d1", "s", vec![tool("a")], None);
        let path = fuigo_mcp::tool_cache::entry_path_in(&fuigo_mcp::tool_cache::cache_dir(), &key);
        let before = std::fs::read(&path).unwrap();
        super::write_tool_cache(&key, "d-unapproved", "s", vec![tool("b")], None);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        fuigo_mcp::tool_cache::remove(&key);
    }

    /// (6) `[mcp] tool_cache` defaults to on.
    #[test]
    fn the_tool_cache_is_on_by_default() {
        assert!(super::tool_cache_enabled());
    }

    /// A requirements pin wins over the user config; the config is read only without a pin.
    #[test]
    fn a_requirements_pin_of_false_wins_over_the_config() {
        use super::tool_cache_precedence as p;
        assert!(!p(Some(false), || Some(true)), "admin pin false must win");
        assert!(p(Some(true), || Some(false)), "admin pin true must win");
        assert!(!p(None, || Some(false)), "user false without a pin");
        assert!(p(None, || None), "default on");
    }

    thread_local! {
        /// Test seam: `[mcp] tool_cache = false` for this thread, without writing the shared test home's config.
        pub(super) static TOOL_CACHE_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    // ── R-131 (6): a minimal streamable-HTTP MCP fixture server for session-level tests ──────────
    // (the fuigo-mcp fake server is private to that crate's tests)

    type HeldRequest = (
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<bool>,
    );

    #[derive(Clone)]
    pub(crate) struct Fixture {
        /// What `tools/list` returns; [`Fixture::set_tools`] changes it (a server about to send `list_changed`).
        tools: Arc<std::sync::Mutex<serde_json::Value>>,
        /// `tools/list` requests served.
        lists: Arc<std::sync::atomic::AtomicUsize>,
        starts: Arc<std::sync::atomic::AtomicUsize>,
        initialized: Arc<tokio::sync::Semaphore>,
        next_list: Arc<std::sync::Mutex<Option<HeldRequest>>>,
        next_call: Arc<std::sync::Mutex<Option<HeldRequest>>>,
        /// `tools/call` requests served.
        calls: Arc<std::sync::atomic::AtomicUsize>,
        /// `initialize` takes a permit first: a gated fixture holds its handshake until [`Fixture::release`].
        gate: Arc<tokio::sync::Semaphore>,
        instructions: Option<String>,
        incarnations: Arc<std::sync::Mutex<Vec<String>>>,
        exits: Arc<std::sync::atomic::AtomicUsize>,
        /// Once set, a released `initialize` answers 500 instead of succeeding.
        fail: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Fixture {
        pub(crate) fn new(tools: serde_json::Value, gated: bool) -> Self {
            Self {
                tools: Arc::new(std::sync::Mutex::new(tools)),
                lists: Arc::default(),
                starts: Arc::default(),
                initialized: Arc::new(tokio::sync::Semaphore::new(0)),
                next_list: Arc::default(),
                next_call: Arc::default(),
                calls: Arc::default(),
                gate: Arc::new(tokio::sync::Semaphore::new(if gated { 0 } else { 1024 })),
                instructions: Some("fixture instructions".into()),
                incarnations: Arc::default(),
                exits: Arc::default(),
                fail: Arc::default(),
            }
        }

        fn set_tools(&self, tools: serde_json::Value) {
            *self.tools.lock().expect("fixture tools") = tools;
        }

        fn lists(&self) -> usize {
            self.lists.load(std::sync::atomic::Ordering::SeqCst)
        }

        pub(crate) async fn await_start(&self) {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                self.initialized.acquire(),
            )
            .await
            .expect("initialize request")
            .expect("fixture gate")
            .forget();
        }

        pub(crate) fn starts(&self) -> usize {
            self.starts.load(std::sync::atomic::Ordering::SeqCst)
        }

        pub(crate) fn hold_list(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<bool>,
        ) {
            Self::hold_request(&self.next_list)
        }

        pub(crate) fn incarnations(&self) -> Vec<String> {
            self.incarnations.lock().unwrap().clone()
        }

        pub(crate) fn exits(&self) -> usize {
            self.exits.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn hold_request(
            gate: &std::sync::Mutex<Option<HeldRequest>>,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<bool>,
        ) {
            let (entered, observed) = tokio::sync::oneshot::channel();
            let (release, held) = tokio::sync::oneshot::channel();
            assert!(gate.lock().unwrap().replace((entered, held)).is_none());
            (observed, release)
        }

        pub(crate) fn release(&self) {
            self.gate.add_permits(1024);
        }

        pub(crate) async fn serve(&self) -> String {
            let app = axum::Router::new()
                .route(
                    "/mcp",
                    axum::routing::get(fixture_get).post(fixture_post).delete(
                        |axum::extract::State(f): axum::extract::State<Fixture>| async move {
                            f.exits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            axum::http::StatusCode::ACCEPTED
                        },
                    ),
                )
                .with_state(self.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind fixture");
            let addr = listener.local_addr().expect("fixture addr");
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            format!("http://{addr}/mcp")
        }
    }

    async fn fixture_get() -> axum::response::Response {
        use axum::response::IntoResponse;
        let body = axum::body::Body::from_stream(futures::stream::pending::<
            Result<String, std::io::Error>,
        >());
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            body,
        )
            .into_response()
    }

    async fn fixture_post(
        axum::extract::State(f): axum::extract::State<Fixture>,
        headers: axum::http::HeaderMap,
        axum::Json(req): axum::Json<serde_json::Value>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        let id = req["id"].clone();
        let reply = |result: serde_json::Value| {
            axum::Json(serde_json::json!({"jsonrpc": "2.0", "id": id.clone(), "result": result}))
                .into_response()
        };
        match req["method"].as_str() {
            Some("initialize") => {
                let incarnation = uuid::Uuid::new_v4().to_string();
                f.incarnations.lock().unwrap().push(incarnation.clone());
                f.starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                f.initialized.add_permits(1);
                let _permit = f.gate.acquire().await;
                if f.fail.load(std::sync::atomic::Ordering::SeqCst) {
                    return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
                let mut result = serde_json::json!({
                    "protocolVersion": req["params"]["protocolVersion"].clone(),
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "fixture", "version": "0.0.0"},
                });
                if let Some(text) = &f.instructions {
                    result["instructions"] = serde_json::json!(text);
                }
                ([("mcp-session-id", incarnation)], reply(result)).into_response()
            }
            Some("tools/call") => {
                f.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let pending = f.next_call.lock().unwrap().take();
                if let Some((entered, held)) = pending {
                    let _ = entered.send(());
                    if !matches!(held.await, Ok(true)) {
                        return axum::Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32603, "message": "Unauthorized: token expired"},
                        }))
                        .into_response();
                    }
                }
                let text = if req["params"]["name"] == "incarnation" {
                    headers.get("mcp-session-id").unwrap().to_str().unwrap()
                } else {
                    "ok"
                };
                reply(serde_json::json!({"content": [{"type": "text", "text": text}]}))
            }
            Some("tools/list") => {
                f.lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let tools = f.tools.lock().expect("fixture tools").clone();
                let pending = f.next_list.lock().unwrap().take();
                if let Some((entered, held)) = pending {
                    let _ = entered.send(());
                    if !matches!(held.await, Ok(true)) {
                        return axum::Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32603, "message": "listing unavailable"},
                        }))
                        .into_response();
                    }
                }
                reply(serde_json::json!({ "tools": tools }))
            }
            Some("server/discover") => axum::Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "Method not found (fixture probe detail)"},
            }))
            .into_response(),
            Some(_) if !id.is_null() => axum::Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "Method not found"},
            }))
            .into_response(),
            _ => axum::http::StatusCode::ACCEPTED.into_response(),
        }
    }

    fn ui_tool(name: &str) -> serde_json::Value {
        serde_json::json!({
            "name": name,
            "description": "fixture ui tool",
            "inputSchema": {"type": "object", "properties": {}},
            "_meta": {"ui": {"resourceUri": format!("ui://fixture/{name}")}},
        })
    }

    fn http_server(name: &str, url: &str) -> agent_client_protocol::McpServer {
        agent_client_protocol::McpServer::Http(
            agent_client_protocol::McpServerHttp::new(name, url).headers(vec![]),
        )
    }

    /// A covered launch: stamped with `key`/`d1`, approved, and (when `cached` is given) a sealed cache entry.
    fn stamped(
        name: &str,
        url: &str,
        key: &str,
        cached: Option<Vec<fuigo_mcp::tool_cache::Tool>>,
    ) -> agent_client_protocol::McpServer {
        use crate::util::config::mcp_approvals as ap;
        let mut server = http_server(name, url);
        ap::set_stamp(&mut server, &test_stamp(key));
        ap::approve_mcp_definition(key, "d1").expect("approve");
        if let Some(tools) = cached {
            super::write_tool_cache(key, "d1", name, tools, Some("fixture instructions".into()));
        }
        server
    }

    /// An uncovered (`client`-sourced) launch: admitted without a stamp, never cached.
    fn uncovered(name: &str, url: &str) -> agent_client_protocol::McpServer {
        let mut server = http_server(name, url);
        crate::util::config::mcp_approvals::mark_uncovered(&mut server, "client");
        server
    }

    type GatewayRx = tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>;

    /// A test actor with `configs` installed and the session's MCP senders wired, as `run_loop` does.
    async fn actor_with(
        configs: Vec<agent_client_protocol::McpServer>,
    ) -> (super::SessionActor, GatewayRx) {
        let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
        let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
        std::mem::forget(_persistence_rx);
        let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        std::mem::forget(event_rx);
        {
            let mut st = actor.mcp_state.lock().await;
            st.update_configs(configs);
            st.set_client_event_tx(Some(event_tx));
        }
        (actor, gateway_rx)
    }

    fn cyclic_actor(mut actor: super::SessionActor) -> Arc<super::SessionActor> {
        Arc::new_cyclic(move |me| {
            actor.me = me.clone();
            actor
        })
    }

    /// Ext notifications up to and including `fuigo/mcp_initialized` (the init task's last message), as
    /// (method, params).
    async fn until_initialized(rx: &mut GatewayRx) -> Vec<(String, serde_json::Value)> {
        let mut out = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let msg = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .expect("fuigo/mcp_initialized never arrived")
                .expect("gateway closed");
            if let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = msg {
                let method = args.request.method.to_string();
                let params = serde_json::from_str(args.request.params.get()).unwrap_or_default();
                let done = method == "fuigo/mcp_initialized";
                out.push((method, params));
                if done {
                    return out;
                }
            }
        }
    }

    fn tools_changed_for(msgs: &[(String, serde_json::Value)], server: &str) -> usize {
        msgs.iter()
            .filter(|(m, p)| {
                m == crate::extensions::mcp::mcp_methods::TOOLS_CHANGED && p["serverName"] == server
            })
            .count()
    }

    async fn tool_names(actor: &super::SessionActor) -> Vec<String> {
        let bridge = actor.agent.borrow().tool_bridge().clone();
        bridge
            .tool_definitions()
            .await
            .iter()
            .map(|t| t.function.name.clone())
            .collect()
    }

    fn cached_tool_names(key: &str) -> Option<Vec<String>> {
        let store = crate::util::config::mcp_approvals::load_store();
        let entry = fuigo_mcp::tool_cache::load(key, "d1", store.tool_cache_seal(key))?;
        Some(entry.tools.iter().map(|t| t.name.to_string()).collect())
    }

    /// R-131 (1), L-265, and the call half of design test (1): with one fast uncached server and one slow cached one,
    /// the fast one is registered and the turn is released before the slow handshake ends; a call to the cached tool
    /// made then succeeds once the handshake finishes.
    #[tokio::test]
    async fn a_slow_cached_server_does_not_hold_a_fast_uncached_one() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let fast = Fixture::new(serde_json::json!([ui_tool("ping")]), false);
                let slow = Fixture::new(serde_json::json!([ui_tool("search")]), true);
                let (fast_url, slow_url) = (fast.serve().await, slow.serve().await);
                let key = unique_key("slowcached");
                let (actor, _rx) = actor_with(vec![
                    uncovered("fast", &fast_url),
                    stamped("slow", &slow_url, &key, Some(vec![tool("search")])),
                ])
                .await;
                actor.ensure_mcp_tools_initialized().await;
                tokio::time::timeout(
                    std::time::Duration::from_secs(20),
                    actor.wait_for_mcp_initialized(),
                )
                .await
                .expect("(1) the turn waited for the slow cached server");
                let names = tool_names(&actor).await;
                assert!(
                    names.iter().any(|n| n == "fast__ping"),
                    "(1) fast tools missing: {names:?}"
                );
                assert!(
                    names.iter().any(|n| n == "slow__search"),
                    "cached tools missing: {names:?}"
                );
                {
                    let st = actor.mcp_state.lock().await;
                    assert!(
                        st.owned_clients.contains_key("fast"),
                        "(1) fast client not published"
                    );
                    assert!(
                        st.is_server_handshaking("slow"),
                        "the slow handshake is still gated"
                    );
                }

                // The call half: a call to the cached tool looks its client up by server name (as `McpTool::run` does)
                // and parks in `ensure_initialized` until the handshake ends. (`call_tool` itself is a registered WF-4
                // send site, so the test drives the same park without sending.)
                let client = actor
                    .mcp_state
                    .lock()
                    .await
                    .get_client("slow")
                    .cloned()
                    .expect("(1) cached client not published");
                let call = tokio::task::spawn_local(async move {
                    client.ensure_initialized().await.map(|_| ())
                });
                slow.release();
                let result = tokio::time::timeout(std::time::Duration::from_secs(20), call)
                    .await
                    .expect("call never finished")
                    .expect("call task");
                assert!(
                    result.is_ok(),
                    "(1) call before the handshake failed: {result:?}"
                );
            })
            .await;
    }

    /// With no tool cache, a fast server's tools are on the bridge and announced to clients while a silent one is
    /// still handshaking, yet a Blocking turn still waits for every server; the silent one's follow when it answers.
    #[tokio::test]
    async fn a_silent_uncached_server_does_not_hold_a_fast_one() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let fast = Fixture::new(serde_json::json!([ui_tool("ping")]), false);
                let slow = Fixture::new(serde_json::json!([ui_tool("search")]), true);
                let (fast_url, slow_url) = (fast.serve().await, slow.serve().await);
                let (actor, mut rx) = actor_with(vec![
                    uncovered("fast", &fast_url),
                    uncovered("slow", &slow_url),
                ])
                .await;
                actor.ensure_mcp_tools_initialized().await;
                let has = async |tool: &str| tool_names(&actor).await.iter().any(|n| n == tool);
                assert!(
                    eventually(async || has("fast__ping").await).await,
                    "the fast server's tools waited for the silent one"
                );
                assert!(
                    !has("slow__search").await,
                    "the silent server's tools appeared before it answered"
                );
                let msgs = drain(&mut rx);
                assert_eq!(tools_changed_for(&msgs, "fast"), 1, "clients were not told");
                assert_eq!(tools_changed_for(&msgs, "slow"), 0);
                assert!(
                    tokio::time::timeout(
                        std::time::Duration::from_millis(300),
                        actor.wait_for_mcp_initialized()
                    )
                    .await
                    .is_err(),
                    "a Blocking turn no longer waits for every server"
                );
                slow.release();
                let msgs = until_initialized(&mut rx).await;
                assert_eq!(tools_changed_for(&msgs, "slow"), 1, "clients were not told");
                assert!(
                    has("slow__search").await,
                    "the late server's tools never followed"
                );
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    actor.wait_for_mcp_initialized(),
                )
                .await
                .expect("the turn is released once every server answered");
            })
            .await;
    }

    /// Design tests (3) and (7): an identical live list re-registers and re-announces nothing (one push, from the
    /// cache), and the pre-published client gets its liveness watcher once Ready.
    #[tokio::test]
    async fn an_identical_live_list_pushes_nothing_more_and_the_watcher_is_armed() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("search")]), false);
                let url = srv.serve().await;
                let key = unique_key("same");
                let cached = vec![serde_json::from_value(ui_tool("search")).expect("tool")];
                let (actor, mut rx) =
                    actor_with(vec![stamped("same", &url, &key, Some(cached))]).await;
                actor.ensure_mcp_tools_initialized().await;
                let msgs = until_initialized(&mut rx).await;
                assert_eq!(
                    tools_changed_for(&msgs, "same"),
                    1,
                    "(3) a second push for an identical list"
                );

                let client = actor
                    .mcp_state
                    .lock()
                    .await
                    .get_client("same")
                    .cloned()
                    .expect("client");
                assert!(client.event_tx_clone().is_some());
                assert!(matches!(
                    client.state_kind().await,
                    fuigo_mcp::servers::ClientStateKind::Ready
                ));
                assert!(
                    !client
                        .arm_liveness_watcher(fuigo_mcp::liveness::DEFAULT_POLL_INTERVAL)
                        .await,
                    "(7) the pre-published client had no liveness watcher once Ready"
                );
            })
            .await;
    }

    /// Design test (4): a different live list replaces the cached tools, pushes once more, and rewrites the entry.
    #[tokio::test]
    async fn a_changed_live_list_re_registers_and_pushes_once() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("fresh")]), false);
                let url = srv.serve().await;
                let key = unique_key("changed");
                let cached = vec![serde_json::from_value(ui_tool("stale")).expect("tool")];
                let (actor, mut rx) =
                    actor_with(vec![stamped("chg", &url, &key, Some(cached))]).await;
                actor.ensure_mcp_tools_initialized().await;
                let msgs = until_initialized(&mut rx).await;
                assert_eq!(
                    tools_changed_for(&msgs, "chg"),
                    2,
                    "(4) cache push + one reconcile push"
                );
                let names = tool_names(&actor).await;
                assert!(
                    names.iter().any(|n| n == "chg__fresh"),
                    "(4) live tool missing: {names:?}"
                );
                assert!(
                    !names.iter().any(|n| n == "chg__stale"),
                    "(4) stale cached tool kept: {names:?}"
                );
                assert!(
                    eventually(async || cached_tool_names(&key) == Some(vec!["fresh".to_string()]))
                        .await,
                    "the init's cache write never landed"
                );
            })
            .await;
    }

    /// Design test (6): `[mcp] tool_cache = false` restores today's order: nothing from the cache before the
    /// handshake, the live list after it.
    #[tokio::test]
    async fn tool_cache_off_restores_todays_order() {
        tokio::task::LocalSet::new()
            .run_until(async {
                TOOL_CACHE_OFF.with(|c| c.set(true));
                let srv = Fixture::new(serde_json::json!([ui_tool("search")]), true);
                let url = srv.serve().await;
                let key = unique_key("off");
                let (actor, mut rx) =
                    actor_with(vec![stamped("off", &url, &key, Some(vec![tool("search")]))]).await;
                actor.ensure_mcp_tools_initialized().await;
                tokio::task::yield_now().await;
                {
                    let st = actor.mcp_state.lock().await;
                    assert!(
                        st.cached.is_empty(),
                        "(6) cache read with tool_cache = false"
                    );
                    assert!(
                        !st.owned_clients.contains_key("off"),
                        "(6) published before the handshake"
                    );
                }
                assert!(!tool_names(&actor).await.iter().any(|n| n == "off__search"));
                srv.release();
                until_initialized(&mut rx).await;
                TOOL_CACHE_OFF.with(|c| c.set(false));
                assert!(tool_names(&actor).await.iter().any(|n| n == "off__search"));
            })
            .await;
    }

    /// A read-only store (Linux sandbox stand-in: every atomic stage on this thread fails) fails the seal write
    /// non-fatally: the session still gets the live list, and no unsealed entry is written.
    #[tokio::test]
    async fn a_read_only_store_still_gets_the_live_list() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("search")]), false);
                let url = srv.serve().await;
                let key = unique_key("ro");
                let (actor, mut rx) = actor_with(vec![stamped("ro", &url, &key, None)]).await;
                fuigo_config::fs_atomic::stage_fault::FAIL_WRITE.with(|c| c.set(true));
                actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;
                fuigo_config::fs_atomic::stage_fault::FAIL_WRITE.with(|c| c.set(false));
                assert!(tool_names(&actor).await.iter().any(|n| n == "ro__search"));
                let path =
                    fuigo_mcp::tool_cache::entry_path_in(&fuigo_mcp::tool_cache::cache_dir(), &key);
                assert!(!path.exists(), "an unsealed cache entry was written");
                assert_eq!(cached_tool_names(&key), None);
            })
            .await;
    }

    /// A live list taken outside init (here the bridge rebuild; the auth and retry paths call the same
    /// writer) writes a sealed entry.
    #[tokio::test]
    async fn a_live_list_outside_init_writes_the_cache() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("later")]), false);
                let url = srv.serve().await;
                let key = unique_key("outside");
                let (actor, mut rx) = actor_with(vec![stamped("out", &url, &key, None)]).await;
                TOOL_CACHE_OFF.with(|c| c.set(true));
                actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;
                TOOL_CACHE_OFF.with(|c| c.set(false));
                assert_eq!(
                    cached_tool_names(&key),
                    None,
                    "init with the cache off wrote nothing"
                );
                actor.re_register_mcp_tools_on_rebuilt_bridge().await;
                settle_cache_writes().await;
                assert_eq!(
                    cached_tool_names(&key),
                    Some(vec!["later".to_string()]),
                    "(3) the live list outside init was not cached"
                );
            })
            .await;
    }

    /// Ext notifications already sent, as (method, params).
    fn drain(rx: &mut GatewayRx) -> Vec<(String, serde_json::Value)> {
        let mut out = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = msg {
                let params = serde_json::from_str(args.request.params.get()).unwrap_or_default();
                out.push((args.request.method.to_string(), params));
            }
        }
        out
    }

    #[cfg(unix)]
    fn cache_inode(key: &str) -> u64 {
        use std::os::unix::fs::MetadataExt as _;
        let path = fuigo_mcp::tool_cache::entry_path_in(&fuigo_mcp::tool_cache::cache_dir(), key);
        std::fs::metadata(path).expect("cache entry").ino()
    }

    /// Writing the entry the store already seals rewrites nothing; a different list is written.
    #[cfg(unix)]
    #[test]
    fn an_identical_entry_is_not_rewritten() {
        let key = unique_key("same-write");
        crate::util::config::mcp_approvals::approve_mcp_definition(&key, "d1").unwrap();
        super::write_tool_cache(&key, "d1", "s", vec![tool("a")], Some("i".into()));
        let first = cache_inode(&key);
        super::write_tool_cache(&key, "d1", "s", vec![tool("a")], Some("i".into()));
        assert_eq!(
            cache_inode(&key),
            first,
            "(2) an identical entry was rewritten"
        );
        super::write_tool_cache(&key, "d1", "s", vec![tool("a")], Some("j".into()));
        assert_ne!(
            cache_inode(&key),
            first,
            "changed instructions must be written"
        );
        fuigo_mcp::tool_cache::remove(&key);
    }

    /// On `tools/list_changed` a changed list (one tool removed, one added) replaces this session's tools,
    /// pushes once and is cached; a second, identical re-list pushes nothing and rewrites nothing.
    #[tokio::test]
    async fn list_changed_relists_replaces_and_caches() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("old")]), false);
                let url = srv.serve().await;
                let key = unique_key("listchanged");
                let (actor, mut rx) = actor_with(vec![stamped("lc", &url, &key, None)]).await;
                actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;
                assert!(
                    eventually(async || cached_tool_names(&key) == Some(vec!["old".to_string()]))
                        .await,
                    "the init's cache write never landed"
                );

                srv.set_tools(serde_json::json!([ui_tool("new")]));
                actor.relist_mcp_server_tools("lc").await;
                let names = tool_names(&actor).await;
                assert!(
                    names.iter().any(|n| n == "lc__new"),
                    "(1) new tool missing: {names:?}"
                );
                assert!(
                    !names.iter().any(|n| n == "lc__old"),
                    "(1) removed tool kept: {names:?}"
                );
                assert_eq!(
                    tools_changed_for(&drain(&mut rx), "lc"),
                    1,
                    "(1) one push for a changed list"
                );
                settle_cache_writes().await;
                assert_eq!(cached_tool_names(&key), Some(vec!["new".to_string()]));

                #[cfg(unix)]
                let inode = cache_inode(&key);
                actor.relist_mcp_server_tools("lc").await;
                assert_eq!(
                    tools_changed_for(&drain(&mut rx), "lc"),
                    0,
                    "(1) a push for an unchanged list"
                );
                #[cfg(unix)]
                assert_eq!(cache_inode(&key), inode, "(2) unchanged entry rewritten");
            })
            .await;
    }

    /// "changed" is judged against this session's own registrations, not the shared cache: after another
    /// session re-listed and cached the new list, this session still replaces its old tools.
    #[tokio::test]
    async fn list_changed_after_another_session_cached_it_still_replaces() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("old")]), false);
                let url = srv.serve().await;
                let key = unique_key("twosessions");
                let (a, mut a_rx) = actor_with(vec![stamped("two", &url, &key, None)]).await;
                let (b, mut b_rx) = actor_with(vec![stamped("two", &url, &key, None)]).await;
                a.ensure_mcp_tools_initialized().await;
                until_initialized(&mut a_rx).await;
                b.ensure_mcp_tools_initialized().await;
                until_initialized(&mut b_rx).await;

                srv.set_tools(serde_json::json!([ui_tool("new")]));
                a.relist_mcp_server_tools("two").await;
                settle_cache_writes().await;
                assert_eq!(cached_tool_names(&key), Some(vec!["new".to_string()]));
                b.relist_mcp_server_tools("two").await;
                let names = tool_names(&b).await;
                assert!(
                    names.iter().any(|n| n == "two__new") && !names.iter().any(|n| n == "two__old"),
                    "(1) the second session kept its old tools: {names:?}"
                );
            })
            .await;
    }

    /// A subagent listing an inherited client records into its own state, so the parent's later re-list
    /// still sees its own old list and replaces it.
    #[tokio::test]
    async fn a_subagent_listing_the_shared_client_does_not_hide_the_change() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("old")]), false);
                let url = srv.serve().await;
                let key = unique_key("subagent");
                let (parent, mut rx) = actor_with(vec![stamped("sub", &url, &key, None)]).await;
                parent.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;
                let (child, _child_rx) = actor_with(Vec::new()).await;
                let client = parent
                    .mcp_state
                    .lock()
                    .await
                    .get_client("sub")
                    .cloned()
                    .expect("client");

                srv.set_tools(serde_json::json!([ui_tool("new")]));
                client
                    .get_tools_and_registrations(Arc::clone(&child.mcp_state))
                    .await
                    .expect("child list");
                parent.relist_mcp_server_tools("sub").await;
                let names = tool_names(&parent).await;
                assert!(
                    names.iter().any(|n| n == "sub__new") && !names.iter().any(|n| n == "sub__old"),
                    "(1) the parent kept its old tools: {names:?}"
                );
            })
            .await;
    }

    /// Conflict 11 guard: `[mcp] tool_cache` stays a user-and-managed key. No overlay or campaign allowlist entry may
    /// let another layer set it (`tool_cache_enabled` reads the requirements and the merged config, which has no
    /// project tier).
    #[test]
    fn tool_cache_is_on_no_overlay_or_campaign_allowlist() {
        use fuigo_config::config_override::{CAMPAIGN_ALLOW_PATHS, OVERLAY_ALLOW_PATHS};
        for list in [CAMPAIGN_ALLOW_PATHS, OVERLAY_ALLOW_PATHS] {
            for path in list {
                let reaches = path.first() == Some(&"mcp")
                    && path
                        .get(1)
                        .is_none_or(|key| matches!(*key, "tool_cache" | "lazy_start"));
                assert!(
                    !reaches,
                    "{path:?} lets a non-user layer set mcp.tool_cache or mcp.lazy_start"
                );
            }
        }
    }

    /// The unreachable retry registers the respawned server's live list and caches it. The auth
    /// trigger and the auth retry call the same `register_live_tools`, but no test drives them (no OAuth fixture).
    #[tokio::test]
    async fn the_unreachable_retry_writes_the_cache() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("search")]), false);
                let url = srv.serve().await;
                let key = unique_key("unreachable");
                let (actor, _rx) = actor_with(vec![stamped("unr", &url, &key, None)]).await;
                actor.mcp_state.lock().await.record_unreachable_failure_at(
                    "unr",
                    "refused".into(),
                    std::time::Instant::now(),
                );
                actor.retry_unreachable_servers().await;
                settle_cache_writes().await;
                assert!(
                    tool_names(&actor).await.iter().any(|n| n == "unr__search"),
                    "the retry registered nothing"
                );
                assert_eq!(
                    cached_tool_names(&key),
                    Some(vec!["search".to_string()]),
                    "(3) the unreachable retry did not cache its live list"
                );
            })
            .await;
    }

    /// R-137 (3) generation discard: a config change that removes a cached server while its handshake is still
    /// pending drops its cached tools, and the stale init settling afterwards registers nothing.
    #[tokio::test]
    async fn a_config_change_mid_init_discards_the_cached_tools() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("search")]), true);
                let url = srv.serve().await;
                let key = unique_key("generation");
                let (actor, mut rx) =
                    actor_with(vec![stamped("gen", &url, &key, Some(vec![tool("search")]))]).await;
                actor.ensure_mcp_tools_initialized().await;
                srv.await_start().await;
                assert!(
                    tool_names(&actor).await.iter().any(|n| n == "gen__search"),
                    "premise: the cached tool is registered before the handshake"
                );
                let diff = actor
                    .mcp_state
                    .lock()
                    .await
                    .update_configs_diff(Vec::new())
                    .expect("the removal is a diff");
                actor.apply_mcp_config_diff(&diff, None);
                actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;
                let names = tool_names(&actor).await;
                assert!(
                    !names.iter().any(|n| n.starts_with("gen__")),
                    "a removed server's tools survived: {names:?}"
                );
                let st = actor.mcp_state.lock().await;
                assert!(st.cached.is_empty(), "the removed server is still cached");
                assert!(!st.owned_clients.contains_key("gen"));
            })
            .await;
    }

    /// Waits for the tool-cache writes that a re-list, a bridge rebuild or a tool batch queued and did not wait for.
    async fn settle_cache_writes() {
        while let Some(queued) = super::QUEUED_CACHE_WRITES.with(|q| q.borrow_mut().pop()) {
            let _ = queued.await;
        }
    }

    /// Polls until `cond` holds or 20 s pass.
    async fn eventually(mut cond: impl AsyncFnMut() -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline {
            if cond().await {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test]
    async fn a_config_change_keeps_a_connecting_server_and_replies_to_each_list() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for cached in [false, true] {
                    let a = Fixture::new(serde_json::json!([ui_tool("fresh")]), true);
                    let b = Fixture::new(serde_json::json!([ui_tool("ping")]), true);
                    let (a_url, b_url) = (a.serve().await, b.serve().await);
                    let key = unique_key("retained");
                    let cfg = if cached {
                        stamped("ra", &a_url, &key, Some(vec![tool("stale")]))
                    } else {
                        uncovered("ra", &a_url)
                    };
                    let (actor, mut rx) = actor_with(vec![cfg.clone()]).await;
                    let actor = cyclic_actor(actor);
                    let id = actor.mcp_state.lock().await.server_id("ra").unwrap();
                    actor.ensure_mcp_tools_initialized().await;
                    a.await_start().await;
                    actor.ensure_mcp_tools_initialized().await;
                    assert_eq!(
                        tool_names(&actor)
                            .await
                            .iter()
                            .any(|name| name == "ra__stale"),
                        cached
                    );

                    let diff = {
                        let mut state = actor.mcp_state.lock().await;
                        let diff = state
                            .update_configs_diff(vec![cfg, uncovered("rb", &b_url)])
                            .expect("adding a server");
                        state.queue_list_reply();
                        diff
                    };
                    assert!(diff.removed.is_empty());
                    actor.apply_mcp_config_diff(&diff, None);
                    if !cached {
                        a.release();
                        assert!(
                            eventually(async || {
                                tool_names(&actor)
                                    .await
                                    .iter()
                                    .any(|name| name == "ra__fresh")
                            })
                            .await
                        );
                    }
                    actor.ensure_mcp_tools_initialized().await;
                    b.await_start().await;
                    {
                        let mut waiting = std::pin::pin!(actor.wait_for_mcp_initialized());
                        assert!(futures::poll!(&mut waiting).is_pending());
                    }
                    assert!(
                        !drain(&mut rx)
                            .iter()
                            .any(|(method, _)| method == "fuigo/mcp_initialized")
                    );

                    b.release();
                    if cached {
                        a.release();
                    }
                    for _ in 0..2 {
                        let frames = until_initialized(&mut rx).await;
                        assert_eq!(frames.last().unwrap().1["mcpToolCount"], 2);
                    }
                    assert_eq!(a.starts(), 1);
                    assert_eq!(a.lists(), 1);
                    assert_eq!(actor.mcp_state.lock().await.server_id("ra"), Some(id));
                    assert!(actor.mcp_state.lock().await.cached.is_empty());
                    let names = tool_names(&actor).await;
                    assert!(names.iter().any(|name| name == "ra__fresh"));
                    assert!(names.iter().any(|name| name == "rb__ping"));
                    assert!(!names.iter().any(|name| name == "ra__stale"));
                    actor.ensure_mcp_tools_initialized().await;
                    assert!(
                        !drain(&mut rx)
                            .iter()
                            .any(|(method, _)| method == "fuigo/mcp_initialized")
                    );

                    a.set_tools(serde_json::json!([ui_tool("later")]));
                    let request = actor.mcp_state.lock().await.relist_request("ra");
                    tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        actor.relist_mcp_request(request),
                    )
                    .await
                    .expect("relist still waiting for the first list");
                    assert!(
                        tool_names(&actor)
                            .await
                            .iter()
                            .any(|name| name == "ra__later")
                    );
                }
            })
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_sign_in_replacement_finishes_the_initial_population() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let fixture = Fixture::new(serde_json::json!([ui_tool("current")]), false);
                let key = unique_key("replaced-sign-in");
                let (actor, mut rx) = actor_with(vec![stamped(
                    "remote",
                    &fixture.serve().await,
                    &key,
                    Some(vec![tool("cached")]),
                )])
                .await;
                let actor = cyclic_actor(actor);
                let (entered, release) = Fixture::hold_request(&fixture.next_list);
                actor.ensure_mcp_tools_initialized().await;
                entered.await.unwrap();
                let old = {
                    let mut state = actor.mcp_state.lock().await;
                    let old = state.get_client("remote").unwrap().clone();
                    let acp::McpServer::Http(config) = &mut state.configs[0] else {
                        unreachable!()
                    };
                    config.meta.as_mut().unwrap().extend(
                        fuigo_mcp::headers_helper::headers_helper_meta("printf '{}\n'"),
                    );
                    old
                };
                actor
                    .handle_mcp_auth_trigger("remote", uuid::Uuid::new_v4())
                    .await
                    .unwrap();
                assert!(old.is_retired());
                let (initialized, cached) = {
                    let state = actor.mcp_state.lock().await;
                    (state.is_initialized(), state.cached.contains("remote"))
                };
                assert!(
                    initialized && !cached,
                    "the replacement settled the initial list"
                );
                until_initialized(&mut rx).await;
                let _ = release.send(true);
                assert!(
                    tool_names(&actor)
                        .await
                        .contains(&"remote__current".to_owned())
                );
                fuigo_mcp::tool_cache::remove(&key);
            })
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_older_list_error_keeps_the_tools_registered_by_sign_in() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let fixture = Fixture::new(serde_json::json!([ui_tool("old")]), false);
                let key = unique_key("sign-in-list-order");
                let mut server = stamped(
                    "remote",
                    &fixture.serve().await,
                    &key,
                    Some(vec![tool("cached")]),
                );
                let acp::McpServer::Http(config) = &mut server else {
                    unreachable!()
                };
                config.meta.as_mut().unwrap().extend(
                    fuigo_mcp::headers_helper::headers_helper_meta("printf '{}\n'"),
                );
                let (actor, mut rx) = actor_with(vec![server]).await;
                let actor = cyclic_actor(actor);
                let (entered, release) = Fixture::hold_request(&fixture.next_list);
                actor.ensure_mcp_tools_initialized().await;
                entered.await.unwrap();
                fixture.set_tools(serde_json::json!([ui_tool("current")]));
                actor
                    .handle_mcp_auth_trigger("remote", uuid::Uuid::new_v4())
                    .await
                    .unwrap();
                release.send(false).unwrap();
                until_initialized(&mut rx).await;

                assert!(
                    tool_names(&actor)
                        .await
                        .contains(&"remote__current".to_owned())
                );
                assert!(!actor.mcp_state.lock().await.cached.contains("remote"));
                fuigo_mcp::tool_cache::remove(&key);
            })
            .await;
    }

    #[tokio::test]
    async fn a_sealed_list_is_not_reused_after_a_referenced_value_changes() {
        use crate::util::config::mcp_approvals as ap;

        tokio::task::LocalSet::new()
            .run_until(async {
                let fixture = Fixture::new(serde_json::json!([ui_tool("current")]), true);
                let name = format!("fixture_{}", uuid::Uuid::new_v4().simple());
                let raw: fuigo_config_types::McpServerConfig =
                    serde_json::from_value(serde_json::json!({
                        "url": fixture.serve().await,
                        "headers": {"X-Profile": "${FIXTURE_PROFILE}"}
                    }))
                    .unwrap();
                let configured = |value: &str| {
                    let mut expanded = raw.clone();
                    expanded.expand_strings(&|text| text.replace("${FIXTURE_PROFILE}", value));
                    let mut server = expanded.to_acp_mcp_server(&name).unwrap();
                    ap::stamp_from_config(
                        &mut server,
                        &name,
                        &raw,
                        &expanded,
                        &ap::DefinitionOrigin::user("fixture".to_owned()),
                    );
                    server
                };
                let original = ap::read_stamp(&configured("first")).unwrap();
                let replacement = configured("second");
                assert_eq!(
                    ap::read_stamp(&replacement).unwrap().digest,
                    original.digest
                );
                ap::approve_mcp_definition(&original.key, &original.digest).unwrap();
                super::write_tool_cache(
                    &original.key,
                    &original.digest,
                    &name,
                    vec![tool("previous")],
                    None,
                );
                let (actor, mut rx) = actor_with(vec![replacement]).await;
                actor.ensure_mcp_tools_initialized().await;
                fixture.await_start().await;
                assert!(
                    !tool_names(&actor)
                        .await
                        .contains(&format!("{name}__previous"))
                );
                fixture.release();
                until_initialized(&mut rx).await;
                assert!(
                    tool_names(&actor)
                        .await
                        .contains(&format!("{name}__current"))
                );
                fuigo_mcp::tool_cache::remove(&original.key);
            })
            .await;
    }

    #[tokio::test]
    async fn a_direct_call_waiting_for_recovery_cannot_reach_a_replacement() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let replacement = Fixture::new(serde_json::json!([ui_tool("write")]), false);
                let url = replacement.serve().await;
                let (actor, mut rx) =
                    actor_with(vec![uncovered("remote", "http://127.0.0.1:1/mcp")]).await;
                let actor = cyclic_actor(actor);
                let recovering = actor
                    .mcp_state
                    .lock()
                    .await
                    .start_population_work("remote", false);
                let call = actor.call_mcp_tool("remote", None, "write", serde_json::json!({}));
                tokio::pin!(call);
                assert!(futures::poll!(&mut call).is_pending());

                let diff = actor
                    .mcp_state
                    .lock()
                    .await
                    .update_configs_diff(vec![uncovered("remote", &url)])
                    .unwrap();
                actor.apply_mcp_config_diff(&diff, None);
                assert!(recovering.is_cancelled());
                actor.mcp_state.lock().await.queue_list_reply();
                actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;

                assert!(matches!(call.await, Err(message) if message == "MCP call was not sent"));
                assert_eq!(
                    replacement.calls.load(std::sync::atomic::Ordering::SeqCst),
                    0
                );
            })
            .await;
    }

    #[tokio::test]
    async fn direct_call_timeouts_report_whether_the_tool_was_sent() {
        use fuigo_hooks::runner::mcp::McpCallError;
        use fuigo_mcp::servers::{
            HttpConfig, MCP_CALL_NOT_SENT, MCP_CALL_RESULT_UNKNOWN, McpClient,
            McpClientTimeoutOverrides,
        };
        let fixture = Fixture::new(serde_json::json!([ui_tool("lookup")]), true);
        let url = fixture.serve().await;
        let client = Arc::new(McpClient::new_http(
            "remote".to_owned(),
            HttpConfig {
                url: url.clone(),
                headers: Vec::new(),
                local_agent_endpoint: false,
                bearer_token_file: None,
                headers_helper: None,
            },
            Some(&McpClientTimeoutOverrides {
                tool_timeout_sec: Some(1),
                ..Default::default()
            }),
            None,
        ));
        let mut state = fuigo_mcp::servers::McpState::new(vec![uncovered("remote", &url)]);
        state
            .owned_clients
            .insert("remote".to_owned(), client.clone());
        let state = Arc::new(tokio::sync::Mutex::new(state));
        let call = || {
            crate::extensions::mcp::call_mcp_tool_typed(
                &state,
                "remote",
                None,
                "lookup",
                serde_json::json!({}),
            )
        };

        assert!(
            matches!(call().await, Err(McpCallError::TimedOut(message)) if message == MCP_CALL_NOT_SENT)
        );
        assert_eq!(fixture.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        fixture.release();
        client.ensure_initialized().await.unwrap();

        let (entered, release) = Fixture::hold_request(&fixture.next_call);
        let (result, observed) = tokio::join!(
            call(),
            tokio::time::timeout(std::time::Duration::from_secs(5), entered)
        );
        assert!(matches!(observed, Ok(Ok(()))));
        assert!(
            matches!(result, Err(McpCallError::TimedOut(message)) if message == MCP_CALL_RESULT_UNKNOWN)
        );
        assert_eq!(fixture.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let _ = release.send(true);
    }

    #[tokio::test]
    async fn model_auth_recovery_does_not_repeat_an_mcp_write() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let fixture = Fixture::new(serde_json::json!([ui_tool("write")]), false);
                let url = fixture.serve().await;
                let (actor, mut rx) = actor_with(vec![uncovered("remote", &url)]).await;
                let def = fuigo_agent::AgentDefinition::builtin_defaults("fuigo-build-plan", "Calls tools");
                let agent = actor.rebuild_spec.build_agent(def).await.unwrap();
                *actor.agent.borrow_mut() = agent;
                let actor = cyclic_actor(actor);
                actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;

                let (entered, release) = Fixture::hold_request(&fixture.next_call);
                let dir = tempfile::tempdir().unwrap();
                let auth = Arc::new(crate::auth::AuthManager::new(
                    dir.path(),
                    crate::auth::FuigoComConfig::default(),
                ));
                let recovery = tokio::sync::OnceCell::new();
                recovery.get_or_init(|| async { true }).await;
                let bridge = actor.tool_bridge_handle();
                let call = super::super::sampler_turn::call_with_auth_retry(
                    Some(&auth),
                    Some(&recovery),
                    "use_tool",
                    || {
                        bridge.call(
                            "use_tool",
                            serde_json::json!({"tool_name": "remote__write", "tool_input": {}}),
                            "write",
                        )
                    },
                );
                tokio::pin!(call);
                tokio::select! {
                    early = &mut call => panic!("{:?}", early.map_err(|e| e.to_string())),
                    sent = tokio::time::timeout(std::time::Duration::from_secs(5), entered) => sent.unwrap().unwrap(),
                }
                release.send(false).unwrap();
                let result = call.await;
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("Unauthorized: token expired")
                );
            })
            .await;
    }

    #[tokio::test]
    async fn a_failed_live_list_omits_request_details_from_status_and_events() {
        use std::io::{Read as _, Seek as _};
        let mut trace = tempfile::tempfile().unwrap();
        let writer = trace.try_clone().unwrap();
        let subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_env_filter("fuigo_mcp::servers=debug")
                .with_writer(move || writer.try_clone().unwrap())
                .finish(),
        );
        tokio::task::LocalSet::new()
            .run_until(async {
                let fixture = Fixture::new(serde_json::json!([ui_tool("lookup")]), false);
                let url = format!("{}?value=fixture-query", fixture.serve().await);
                let mut config = uncovered("remote", &url);
                let acp::McpServer::Http(http) = &mut config else {
                    unreachable!()
                };
                http.headers
                    .push(acp::HttpHeader::new("x-fixture", "fixture-header"));
                let (mut actor, mut rx) = actor_with(vec![config]).await;
                let dir = tempfile::tempdir().unwrap();
                #[allow(
                    clippy::disallowed_methods,
                    reason = "a temporary event log for the fixture"
                )]
                {
                    actor.events = crate::session::events::EventTracker::new_at(dir.path());
                }
                let actor = cyclic_actor(actor);
                let (entered, release) = Fixture::hold_request(&fixture.next_list);
                actor.ensure_mcp_tools_initialized().await;
                tokio::time::timeout(std::time::Duration::from_secs(10), entered)
                    .await
                    .unwrap()
                    .unwrap();
                release.send(false).unwrap();
                let frames = until_initialized(&mut rx).await;
                let status = frames
                    .iter()
                    .find(|(_, value)| {
                        value["name"] == "remote" && value["reason"] == "handshake_failed"
                    })
                    .expect("a failed list reports its status");
                assert_eq!(status.1["detail"], "MCP server returned an error");
                assert_eq!(
                    actor.mcp_state.lock().await.init_failed["remote"],
                    "MCP server returned an error"
                );
                let response = crate::extensions::mcp::call_mcp_tool(
                    &actor.mcp_state,
                    "remote",
                    None,
                    "lookup",
                    serde_json::json!({}),
                )
                .await
                .unwrap();
                assert_eq!(response.content[0].text, "ok");
                actor.relist_mcp_server_tools("remote").await;
                let bridge = actor.tool_bridge_handle();
                let (entered, release) = Fixture::hold_request(&fixture.next_call);
                let call = bridge.call("remote__lookup", serde_json::json!({}), "lookup");
                let (result, ()) = tokio::join!(call, async {
                    tokio::time::timeout(std::time::Duration::from_secs(5), entered)
                        .await
                        .unwrap()
                        .unwrap();
                    release.send(false).unwrap();
                });
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("Unauthorized: token expired")
                );
                let log = std::fs::read_dir(dir.path())
                    .unwrap()
                    .filter_map(Result::ok)
                    .filter(|file| file.path().extension().is_some_and(|ext| ext == "jsonl"))
                    .map(|file| std::fs::read_to_string(file.path()).unwrap())
                    .collect::<Vec<_>>()
                    .join(
                        "
",
                    );
                assert!(log.contains("mcp_server_failed"));
                assert!(log.contains("MCP tool call failed"));
                for value in [
                    "fixture-query",
                    "fixture-header",
                    "listing unavailable",
                    "Unauthorized: token expired",
                ] {
                    assert!(!log.contains(value));
                }
            })
            .await;
        drop(subscriber);
        trace.rewind().unwrap();
        let mut log = String::new();
        trace.read_to_string(&mut log).unwrap();
        assert!(log.contains("server/discover probe failed"));
        assert!(!log.contains("fixture probe detail"));
    }

    #[tokio::test]
    async fn a_failed_private_fallback_can_be_retried_after_the_pause() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let mut server = acp::McpServer::Stdio(acp::McpServerStdio::new(
                    "local",
                    dir.path().join("unavailable"),
                ));
                crate::util::config::mcp_approvals::mark_uncovered(&mut server, "client");
                let (actor, _rx) = actor_with(vec![server]).await;
                let id = actor.mcp_state.lock().await.server_id("local").unwrap();
                assert!(actor.start_shared_privately("local", id).await.is_err());
                assert!(
                    actor
                        .mcp_state
                        .lock()
                        .await
                        .claim_share_retry("local", false)
                        .is_none()
                );
                advance_restart_clock(60).await;
                assert!(
                    actor
                        .mcp_state
                        .lock()
                        .await
                        .claim_share_retry("local", false)
                        .is_some()
                );
            })
            .await;
    }

    #[tokio::test]
    async fn discovery_joins_the_live_list_after_its_foreground_wait_ends() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let fixture = Fixture::new(serde_json::json!([ui_tool("lookup")]), false);
                let url = fixture.serve().await;
                let (actor, mut rx) = actor_with(vec![uncovered("remote", &url)]).await;
                let actor = cyclic_actor(actor);
                let (relist, _requests) = tokio::sync::mpsc::unbounded_channel();
                actor.mcp_state.lock().await.relist_tx = Some(relist);
                let (entered, release) = fixture.hold_list();
                actor.ensure_mcp_tools_initialized().await;
                tokio::time::timeout(std::time::Duration::from_secs(10), entered)
                    .await
                    .unwrap()
                    .unwrap();
                release.send(false).unwrap();
                until_initialized(&mut rx).await;
                assert!(
                    !tool_names(&actor)
                        .await
                        .iter()
                        .any(|name| name == "remote__lookup")
                );

                let (entered, release) = fixture.hold_list();
                let first = actor.discover_idle_mcp();
                tokio::pin!(first);
                tokio::select! {
                    _ = &mut first => panic!("search finished without asking for the missing list"),
                    entered = entered => entered.unwrap(),
                }
                advance_restart_clock(11).await;
                first.await;

                let second = actor.discover_idle_mcp();
                tokio::pin!(second);
                tokio::select! {
                    _ = &mut second => panic!("search finished while the list was still held"),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => (),
                }
                release.send(true).unwrap();
                second.await;
                assert!(
                    tool_names(&actor)
                        .await
                        .iter()
                        .any(|name| name == "remote__lookup")
                );
            })
            .await;
    }

    #[tokio::test]
    async fn recovery_refresh_answers_after_its_list_is_registered() {
        use fuigo_mcp::servers::{HttpConfig, McpClient};
        tokio::task::LocalSet::new()
            .run_until(async {
                let fixture = Fixture::new(serde_json::json!([ui_tool("lookup")]), false);
                let url = fixture.serve().await;
                let (actor, mut rx) = actor_with(vec![uncovered("remote", &url)]).await;
                let client = Arc::new(McpClient::new_http(
                    "remote".into(),
                    HttpConfig {
                        url,
                        headers: Vec::new(),
                        local_agent_endpoint: false,
                        bearer_token_file: None,
                        headers_helper: None,
                    },
                    None,
                    None,
                ));
                client.mark_http_recovery_exhausted().await;
                actor
                    .mcp_state
                    .lock()
                    .await
                    .owned_clients
                    .insert("remote".into(), client);
                let actor = cyclic_actor(actor);
                actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;

                let (entered, release) = fixture.hold_list();
                let refresh = async {
                    actor.renew_mcp_recovery().await;
                    actor.retry_auth_required_servers().await;
                    actor.retry_unreachable_servers().await;
                    actor.finish_mcp_list_request().await;
                };
                tokio::pin!(refresh);
                tokio::select! {
                    _ = &mut refresh => panic!("refresh answered without a recovered tool list"),
                    entered = entered => entered.unwrap(),
                }
                assert!(futures::poll!(&mut refresh).is_pending());
                assert!(
                    !drain(&mut rx)
                        .iter()
                        .any(|(method, _)| method == "fuigo/mcp_initialized")
                );
                release.send(true).unwrap();
                refresh.await;
                until_initialized(&mut rx).await;
                assert!(
                    tool_names(&actor)
                        .await
                        .iter()
                        .any(|name| name == "remote__lookup")
                );
            })
            .await;
    }

    #[tokio::test]
    async fn an_ordinary_first_list_emits_no_tools_changed_frame() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let fixture = Fixture::new(
                    serde_json::json!([{
                        "name": "lookup",
                        "inputSchema": {"type": "object"}
                    }]),
                    false,
                );
                let (actor, mut rx) =
                    actor_with(vec![uncovered("plain", &fixture.serve().await)]).await;
                actor.ensure_mcp_tools_initialized().await;
                let messages = until_initialized(&mut rx).await;
                assert!(
                    tool_names(&actor)
                        .await
                        .contains(&"plain__lookup".to_owned())
                );
                assert_eq!(tools_changed_for(&messages, "plain"), 0);
            })
            .await;
    }

    #[tokio::test]
    async fn an_identical_relist_does_not_cancel_another_servers_snapshot() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let a = Fixture::new(serde_json::json!([ui_tool("old")]), false);
                let b = Fixture::new(serde_json::json!([ui_tool("steady")]), false);
                let (actor, mut rx) = actor_with(vec![
                    uncovered("alpha", &a.serve().await),
                    uncovered("beta", &b.serve().await),
                ])
                .await;
                let actor = cyclic_actor(actor);
                actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;

                a.set_tools(serde_json::json!([ui_tool("new")]));
                let catalog = actor.managed_mcp_handle.lock().await;
                let changed = {
                    let actor = Arc::clone(&actor);
                    tokio::task::spawn_local(async move {
                        actor.relist_mcp_server_tools("alpha").await;
                    })
                };
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while !tool_names(&actor).await.contains(&"alpha__new".to_owned()) {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("new registrations are committed while snapshot refresh is blocked");
                actor.relist_mcp_server_tools("beta").await;
                drop(catalog);
                changed.await.unwrap();
                let snapshot = actor.tool_metadata_snapshot.lock().unwrap();
                assert!(
                    snapshot
                        .tools
                        .iter()
                        .any(|tool| tool.qualified_name == "alpha__new")
                );
                assert!(
                    !snapshot
                        .tools
                        .iter()
                        .any(|tool| tool.qualified_name == "alpha__old")
                );
            })
            .await;
    }

    #[tokio::test]
    async fn a_child_installs_inherited_tools_after_the_startup_bound() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let fixture = Fixture::new(serde_json::json!([ui_tool("lookup")]), false);
                let (parent, mut rx) =
                    actor_with(vec![uncovered("remote", &fixture.serve().await)]).await;
                parent.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;
                let pool = crate::session::mcp_servers::SharedMcpPool::from_state(
                    &*parent.mcp_state.lock().await,
                );
                let (child, mut rx) = actor_with(vec![]).await;
                let child = cyclic_actor(child);
                child.mcp_state.lock().await.import_shared_clients(&pool);

                let (entered, release) = Fixture::hold_request(&fixture.next_list);
                let init = {
                    let child = Arc::clone(&child);
                    tokio::task::spawn_local(
                        async move { child.ensure_mcp_tools_initialized().await },
                    )
                };
                entered.await.unwrap();
                tokio::time::pause();
                tokio::time::advance(super::INHERITED_REGISTER_BOUND).await;
                tokio::time::resume();
                until_initialized(&mut rx).await;
                init.await.unwrap();
                assert!(
                    !tool_names(&child)
                        .await
                        .contains(&"remote__lookup".to_owned())
                );
                release.send(true).unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while !tool_names(&child)
                        .await
                        .contains(&"remote__lookup".to_owned())
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the inherited listing still settles");
                assert_eq!(fixture.lists(), 2);
            })
            .await;
    }

    #[tokio::test]
    async fn three_token_changes_start_each_definition_once() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for connecting in [false, true] {
                    let srv = Fixture::new(serde_json::json!([ui_tool("search")]), connecting);
                    let url = srv.serve().await;
                    let config = |version| {
                        let mut server = uncovered("remote", &url);
                        let acp::McpServer::Http(http) = &mut server else {
                            unreachable!()
                        };
                        http.headers = vec![acp::HttpHeader::new(
                            "Authorization",
                            format!("Bearer fixture-{version}"),
                        )];
                        server
                    };
                    let (actor, mut rx) = actor_with(vec![config(0)]).await;
                    let actor = cyclic_actor(actor);
                    actor.ensure_mcp_tools_initialized().await;
                    srv.await_start().await;
                    if !connecting {
                        until_initialized(&mut rx).await;
                    }
                    let mut id = actor.mcp_state.lock().await.server_id("remote");
                    for version in 1..=3 {
                        let diff = {
                            let mut state = actor.mcp_state.lock().await;
                            let diff = state
                                .update_configs_diff(vec![config(version)])
                                .expect("changed header");
                            state.queue_list_reply();
                            diff
                        };
                        actor.apply_mcp_config_diff(&diff, None);
                        let next = actor.mcp_state.lock().await.server_id("remote");
                        assert_ne!(id, next);
                        id = next;
                        actor.ensure_mcp_tools_initialized().await;
                        srv.await_start().await;
                        if !connecting {
                            until_initialized(&mut rx).await;
                        }
                    }
                    if connecting {
                        srv.release();
                        for _ in 0..4 {
                            let frames = until_initialized(&mut rx).await;
                            assert_eq!(frames.last().unwrap().1["mcpToolCount"], 1);
                        }
                        assert_eq!(srv.lists(), 1);
                    }
                    actor.finish_mcp_list_request().await;
                    let messages = drain(&mut rx);
                    assert_eq!(
                        messages
                            .iter()
                            .filter(|(method, _)| method == "fuigo/mcp_initialized")
                            .count(),
                        1
                    );
                    assert_eq!(srv.starts(), 4);
                }
            })
            .await;
    }

    #[tokio::test]
    async fn a_rebuild_commits_the_newer_list_in_either_answer_order() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for newer_first in [false, true] {
                    let srv = Fixture::new(serde_json::json!([ui_tool("old")]), false);
                    let (actor, mut rx) =
                        actor_with(vec![uncovered("ordered", &srv.serve().await)]).await;
                    let actor = cyclic_actor(actor);
                    actor.ensure_mcp_tools_initialized().await;
                    until_initialized(&mut rx).await;
                    srv.set_tools(serde_json::json!([ui_tool("restored")]));
                    let (captured_old, release_old) = Fixture::hold_request(&srv.next_list);
                    let earlier = {
                        let actor = actor.clone();
                        tokio::task::spawn_local(async move {
                            actor.relist_mcp_server_tools("ordered").await
                        })
                    };
                    captured_old.await.unwrap();
                    srv.set_tools(serde_json::json!([]));
                    *actor.agent.borrow_mut() = super::super::support::test_agent_default().await;
                    let (captured_new, release_new) = Fixture::hold_request(&srv.next_list);
                    let rebuilt = {
                        let actor = actor.clone();
                        tokio::task::spawn_local(async move {
                            actor.re_register_mcp_tools_on_rebuilt_bridge().await
                        })
                    };
                    captured_new.await.unwrap();
                    if newer_first {
                        release_new.send(true).unwrap();
                        rebuilt.await.unwrap();
                        release_old.send(true).unwrap();
                        earlier.await.unwrap();
                    } else {
                        release_old.send(true).unwrap();
                        earlier.await.unwrap();
                        release_new.send(true).unwrap();
                        rebuilt.await.unwrap();
                    }
                    assert!(
                        !tool_names(&actor)
                            .await
                            .iter()
                            .any(|name| name.starts_with("ordered__"))
                    );
                    assert!(actor.mcp_state.lock().await.listed_tools["ordered"].is_empty());
                    assert!(
                        actor
                            .tool_metadata_snapshot
                            .lock()
                            .unwrap()
                            .tools
                            .iter()
                            .all(|tool| tool.server_name != "ordered")
                    );
                    let last = drain(&mut rx)
                        .into_iter()
                        .rfind(|(method, params)| {
                            method == crate::extensions::mcp::mcp_methods::TOOLS_CHANGED
                                && params["serverName"] == "ordered"
                        })
                        .expect("tool withdrawal");
                    assert!(last.1.get("tools").is_none());
                }
            })
            .await;
    }

    #[tokio::test]
    async fn a_failed_old_listing_cannot_withdraw_the_replacement_tools() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let old = Fixture::new(serde_json::json!([ui_tool("old")]), false);
                let new = Fixture::new(serde_json::json!([ui_tool("fresh")]), true);
                let key = unique_key("replacement");
                let (actor, mut rx) = actor_with(vec![stamped(
                    "replaced",
                    &old.serve().await,
                    &key,
                    Some(vec![tool("old")]),
                )])
                .await;
                let actor = cyclic_actor(actor);
                actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;
                actor.mcp_state.lock().await.listed_tools.remove("replaced");
                let (captured, release) = Fixture::hold_request(&old.next_list);
                let earlier = {
                    let actor = actor.clone();
                    tokio::task::spawn_local(async move {
                        actor.relist_mcp_server_tools("replaced").await
                    })
                };
                captured.await.unwrap();
                assert!(
                    actor
                        .swap_mcp_servers(
                            vec![stamped("replaced", &new.serve().await, &key, None)],
                            Vec::new(),
                            false,
                        )
                        .await
                );
                actor.ensure_mcp_tools_initialized().await;
                new.await_start().await;
                assert!(
                    !tool_names(&actor)
                        .await
                        .iter()
                        .any(|name| name.starts_with("replaced__"))
                );
                new.release();
                until_initialized(&mut rx).await;
                release.send(false).unwrap();
                earlier.await.unwrap();

                let names = tool_names(&actor).await;
                assert!(names.iter().any(|name| name == "replaced__fresh"));
                assert!(!names.iter().any(|name| name == "replaced__old"));
                let state = actor.mcp_state.lock().await;
                assert_eq!(state.listed_tools["replaced"][0].name, "fresh");
                assert!(state.mcp_tool_meta.contains_key("replaced__fresh"));
                assert!(!state.mcp_tool_meta.contains_key("replaced__old"));
            })
            .await;
    }

    /// The Blocking waits treat "every handshaking server is cached" as ready only while init runs; with no
    /// init running, a non-empty `cached` must not release them.
    #[tokio::test]
    async fn the_blocking_waits_need_init_running() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("ping")]), false);
                let url = srv.serve().await;
                let (actor, _rx) = actor_with(vec![uncovered("wt", &url)]).await;
                actor.mcp_state.lock().await.cached.insert("ghost".into());

                let start = std::time::Instant::now();
                actor
                    .wait_for_mcp_handshakes_bounded(std::time::Duration::from_millis(400))
                    .await;
                assert!(
                    start.elapsed() >= std::time::Duration::from_millis(300),
                    "(1) wait_for_mcp_handshakes_bounded returned 'ready' with no init running"
                );

                tokio::time::timeout(
                    std::time::Duration::from_secs(20),
                    actor.wait_for_mcp_initialized(),
                )
                .await
                .expect("wait_for_mcp_initialized hung");
                assert!(
                    eventually(async || tool_names(&actor).await.iter().any(|n| n == "wt__ping"))
                        .await,
                    "(1) wait_for_mcp_initialized returned without starting init"
                );
            })
            .await;
    }

    /// A live list from a client launched under one definition is never sealed under another.
    /// The definition moves to an approved d2 while the d1 client stays published (a stale publication); the live
    /// registration, the `list_changed` re-list and the bridge rebuild all seal nothing under d2.
    #[tokio::test]
    async fn a_client_launched_under_an_old_definition_seals_nothing() {
        use crate::util::config::mcp_approvals as ap;
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("search")]), false);
                let url = srv.serve().await;
                let key = unique_key("digest");
                let (actor, mut rx) = actor_with(vec![stamped("dg", &url, &key, None)]).await;
                actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;
                let client = actor
                    .mcp_state
                    .lock()
                    .await
                    .get_client("dg")
                    .cloned()
                    .expect("client");
                assert_eq!(
                    client.launch_digest(),
                    Some("d1"),
                    "premise: launched under d1"
                );

                ap::approve_mcp_definition(&key, "d2").expect("approve d2");
                {
                    let mut st = actor.mcp_state.lock().await;
                    let cfg = st.configs.first_mut().expect("config");
                    ap::set_stamp(
                        cfg,
                        &ap::AdmissionStamp {
                            key: key.clone(),
                            digest: "d2".to_string(),
                            origin: "test".to_string(),
                            lazy: None,
                            local_share: None,
                            oauth: None,
                        },
                    );
                }
                let sealed_d2 = || {
                    let store = ap::load_store();
                    fuigo_mcp::tool_cache::load(&key, "d2", store.tool_cache_seal(&key)).is_some()
                };
                let mut mcp_state = actor.mcp_state.lock().await;
                let sequence = mcp_state.start_tool_list("dg");
                actor
                    .register_live_tools(
                        "dg",
                        &client,
                        sequence,
                        vec![tool("old_endpoint")],
                        Vec::new(),
                        mcp_state,
                    )
                    .await;
                settle_cache_writes().await;
                assert!(
                    !sealed_d2(),
                    "(1) a live registration sealed d1's tools under d2"
                );
                srv.set_tools(serde_json::json!([ui_tool("changed")]));
                actor.relist_mcp_server_tools("dg").await;
                settle_cache_writes().await;
                assert!(!sealed_d2(), "(1) the re-list sealed d1's tools under d2");
                actor.re_register_mcp_tools_on_rebuilt_bridge().await;
                settle_cache_writes().await;
                assert!(
                    !sealed_d2(),
                    "(1) the bridge rebuild sealed d1's tools under d2"
                );
                fuigo_mcp::tool_cache::remove(&key);
            })
            .await;
    }

    /// A cache registration from an init whose generation is stale publishes, caches and registers nothing.
    #[tokio::test]
    async fn a_stale_generation_publishes_no_cached_tools() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let key = unique_key("stalegen");
                let server = stamped(
                    "sg",
                    "http://127.0.0.1:9/mcp",
                    &key,
                    Some(vec![tool("search")]),
                );
                let (actor, _rx) = actor_with(vec![server]).await;
                let keys = HashMap::from([("sg".to_string(), test_stamp(&key))]);
                let stale = actor.mcp_state.lock().await.server_ids();
                actor.mcp_state.lock().await.update_configs_diff(Vec::new());
                let hits = actor
                    .register_cached_tools(&[idle_client("sg")], &keys, &stale)
                    .await;
                assert!(hits.is_empty(), "(1) a stale init reported cache hits");
                {
                    let st = actor.mcp_state.lock().await;
                    assert!(
                        st.get_client("sg").is_none(),
                        "(1) a stale init published its client"
                    );
                    assert!(
                        !st.cached.contains("sg"),
                        "(1) a stale init marked the server cached"
                    );
                }
                assert!(
                    !tool_names(&actor).await.iter().any(|n| n == "sg__search"),
                    "(1) a stale init registered cached tools"
                );
                fuigo_mcp::tool_cache::remove(&key);
            })
            .await;
    }

    /// A bridge rebuild during a slow cached handshake does not wait on it. The cached tools go onto the
    /// new bridge at once; after the settle the live list is there, both when it equals the cache and when it differs.
    #[tokio::test]
    async fn a_bridge_rebuild_does_not_wait_on_a_cached_handshake() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for changed in [false, true] {
                    let live = if changed { "fresh" } else { "search" };
                    let srv = Fixture::new(serde_json::json!([ui_tool(live)]), true);
                    let url = srv.serve().await;
                    let key = unique_key("rebuild");
                    let cached = vec![serde_json::from_value(ui_tool("search")).expect("tool")];
                    let (actor, mut rx) =
                        actor_with(vec![stamped("rb", &url, &key, Some(cached))]).await;
                    let actor = cyclic_actor(actor);
                    let (relist_tx, mut relist_rx) = tokio::sync::mpsc::unbounded_channel();
                    actor.mcp_state.lock().await.relist_tx = Some(relist_tx);
                    actor.ensure_mcp_tools_initialized().await;
                    tokio::task::yield_now().await;
                    assert!(
                        actor.mcp_state.lock().await.cached.contains("rb"),
                        "premise: rb is cached and handshaking"
                    );

                    *actor.agent.borrow_mut() = super::super::support::test_agent_default().await;
                    tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        actor.re_register_mcp_tools_on_rebuilt_bridge(),
                    )
                    .await
                    .expect("(2) the bridge rebuild waited on the cached handshake");
                    assert!(
                        tool_names(&actor).await.iter().any(|n| n == "rb__search"),
                        "(2) the rebuilt bridge lacks the cached tools"
                    );

                    srv.release();
                    until_initialized(&mut rx).await;
                    while let Ok(request) = relist_rx.try_recv() {
                        actor.relist_mcp_request(request).await;
                    }
                    let names = tool_names(&actor).await;
                    let want = format!("rb__{live}");
                    assert!(
                        names.contains(&want) && (!changed || !names.iter().any(|n| n == "rb__search")),
                        "(2) changed={changed}: the rebuilt bridge does not hold the live list: {names:?}"
                    );
                    fuigo_mcp::tool_cache::remove(&key);
                }
            })
            .await;
    }

    /// A cached server whose handshake fails drops its baseline and pushes an empty tool list.
    #[tokio::test]
    async fn a_failed_cached_handshake_resets_the_baseline_and_the_ui() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let key = unique_key("failedcached");
                let cached = vec![serde_json::from_value(ui_tool("search")).expect("tool")];
                let (actor, mut rx) = actor_with(vec![stamped(
                    "fc",
                    &(fuigo_test_support::refused_loopback_url() + "/mcp"),
                    &key,
                    Some(cached),
                )])
                .await;
                actor.ensure_mcp_tools_initialized().await;
                let msgs = until_initialized(&mut rx).await;
                assert!(
                    !actor.mcp_state.lock().await.listed_tools.contains_key("fc"),
                    "(3) the failed handshake left the cached list as the baseline"
                );
                let last = msgs
                    .iter()
                    .rev()
                    .find(|(m, p)| {
                        m == crate::extensions::mcp::mcp_methods::TOOLS_CHANGED
                            && p["serverName"] == "fc"
                    })
                    .map(|(_, p)| p["tools"].as_array().map_or(0, Vec::len));
                assert_eq!(
                    last,
                    Some(0),
                    "(3) the UI was not told the cached tools are gone"
                );
                fuigo_mcp::tool_cache::remove(&key);
            })
            .await;
    }

    /// A bridge rebuild during a cached handshake that then fails: the cached tools the rebuild put on the new bridge
    /// leave it too, so the model, the bridge and the UI agree.
    #[tokio::test]
    async fn a_failed_cached_handshake_after_a_bridge_rebuild_clears_the_live_bridge() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("search")]), true);
                let url = srv.serve().await;
                let key = unique_key("rebuildfail");
                let cached = vec![serde_json::from_value(ui_tool("search")).expect("tool")];
                let (actor, mut rx) =
                    actor_with(vec![stamped("rf", &url, &key, Some(cached))]).await;
                let actor = cyclic_actor(actor);
                actor.ensure_mcp_tools_initialized().await;
                tokio::task::yield_now().await;
                assert!(
                    actor.mcp_state.lock().await.cached.contains("rf"),
                    "premise: rf is cached and handshaking"
                );
                let (relist_tx, mut relist_rx) = tokio::sync::mpsc::unbounded_channel();
                actor.mcp_state.lock().await.relist_tx = Some(relist_tx);
                *actor.agent.borrow_mut() = super::super::support::test_agent_default().await;
                actor.re_register_mcp_tools_on_rebuilt_bridge().await;
                assert!(
                    tool_names(&actor).await.iter().any(|n| n == "rf__search"),
                    "premise: the rebuilt bridge holds the cached tools"
                );

                srv.fail.store(true, std::sync::atomic::Ordering::SeqCst);
                srv.release();
                until_initialized(&mut rx).await;
                while let Ok(request) = relist_rx.try_recv() {
                    actor.relist_mcp_request(request).await;
                }
                assert!(
                    !tool_names(&actor).await.iter().any(|n| n == "rf__search"),
                    "the failed handshake left the cached tools on the live bridge"
                );
                fuigo_mcp::tool_cache::remove(&key);
            })
            .await;
    }

    /// A `list_changed` from an uncached server that has not settled (its handshake is held) is queued once and
    /// re-listed after the settle.
    #[tokio::test]
    async fn a_list_changed_before_an_uncached_settle_is_queued() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let a = Fixture::new(serde_json::json!([ui_tool("old")]), true);
                let a_url = a.serve().await;
                let (actor, mut rx) = actor_with(vec![uncovered("ua", &a_url)]).await;
                let (relist_tx, mut relist_rx) = tokio::sync::mpsc::unbounded_channel();
                actor.mcp_state.lock().await.relist_tx = Some(relist_tx);
                actor.ensure_mcp_tools_initialized().await;
                assert!(
                    actor.mcp_state.lock().await.get_client("ua").is_none(),
                    "premise: ua is not settled while its handshake is held"
                );

                actor.relist_mcp_server_tools("ua").await;
                actor.relist_mcp_server_tools("ua").await;
                a.release();
                until_initialized(&mut rx).await;
                a.set_tools(serde_json::json!([ui_tool("new")]));

                assert_eq!(
                    relist_rx
                        .try_recv()
                        .ok()
                        .map(|request| request.server)
                        .as_deref(),
                    Some("ua"),
                    "(5) the list_changed before the settle was dropped"
                );
                assert!(relist_rx.try_recv().is_err(), "(5) queued more than once");
                actor.relist_mcp_server_tools("ua").await;
                let names = tool_names(&actor).await;
                assert!(
                    names.iter().any(|n| n == "ua__new") && !names.iter().any(|n| n == "ua__old"),
                    "(5) the queued re-list did not replace the tools: {names:?}"
                );
            })
            .await;
    }

    /// A `list_changed` that lands while init still holds the server `cached` (its live handshake is held) is
    /// queued once and re-listed after the settle.
    #[tokio::test]
    async fn a_list_changed_while_cached_is_relisted_once_after_settle() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let a = Fixture::new(serde_json::json!([ui_tool("old")]), true);
                let a_url = a.serve().await;
                let key = unique_key("queued");
                let cached = vec![serde_json::from_value(ui_tool("old")).expect("tool")];
                let (actor, mut rx) =
                    actor_with(vec![stamped("qa", &a_url, &key, Some(cached))]).await;
                let (relist_tx, mut relist_rx) = tokio::sync::mpsc::unbounded_channel();
                actor.mcp_state.lock().await.relist_tx = Some(relist_tx);
                actor.ensure_mcp_tools_initialized().await;
                assert!(
                    actor.mcp_state.lock().await.cached.contains("qa"),
                    "premise: qa is still cached while its handshake is held"
                );

                actor.relist_mcp_server_tools("qa").await;
                actor.relist_mcp_server_tools("qa").await;
                a.release();
                until_initialized(&mut rx).await;
                a.set_tools(serde_json::json!([ui_tool("new")]));

                assert_eq!(
                    relist_rx
                        .try_recv()
                        .ok()
                        .map(|request| request.server)
                        .as_deref(),
                    Some("qa"),
                    "(3) the dropped list_changed was not queued"
                );
                assert!(relist_rx.try_recv().is_err(), "(3) queued more than once");
                actor.relist_mcp_server_tools("qa").await;
                let names = tool_names(&actor).await;
                assert!(
                    names.iter().any(|n| n == "qa__new") && !names.iter().any(|n| n == "qa__old"),
                    "(3) the queued re-list did not replace the tools: {names:?}"
                );
                assert_eq!(a.lists(), 2, "(3) one list at init, one queued re-list");
            })
            .await;
    }

    /// `listed_tools` moves only when registrations are accepted. Init records it (an identical re-list
    /// pushes nothing), and a list taken but not accepted leaves it, so the next re-list still sees the change.
    #[tokio::test]
    async fn a_list_that_is_not_accepted_does_not_move_the_baseline() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("old")]), false);
                let url = srv.serve().await;
                let (actor, mut rx) = actor_with(vec![uncovered("bl", &url)]).await;
                actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;
                actor.relist_mcp_server_tools("bl").await;
                assert_eq!(
                    tools_changed_for(&drain(&mut rx), "bl"),
                    0,
                    "(3) init did not record its list: an identical re-list pushed"
                );

                srv.set_tools(serde_json::json!([ui_tool("new")]));
                let client = actor
                    .mcp_state
                    .lock()
                    .await
                    .get_client("bl")
                    .cloned()
                    .expect("client");
                client
                    .get_tools_and_registrations(Arc::clone(&actor.mcp_state))
                    .await
                    .expect("discarded list");
                actor.relist_mcp_server_tools("bl").await;
                let names = tool_names(&actor).await;
                assert!(
                    names.iter().any(|n| n == "bl__new") && !names.iter().any(|n| n == "bl__old"),
                    "(3) a discarded list moved the baseline: {names:?}"
                );
            })
            .await;
    }

    /// A call to a cached tool that parked on the handshake, whose server is removed meanwhile, fails and
    /// sends nothing.
    #[tokio::test]
    async fn an_early_call_to_a_server_removed_during_the_park_fails() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("search")]), true);
                let url = srv.serve().await;
                let key = unique_key("removedpark");
                let (actor, _rx) =
                    actor_with(vec![stamped("rp", &url, &key, Some(vec![tool("search")]))]).await;
                actor.ensure_mcp_tools_initialized().await;
                srv.await_start().await;
                assert!(
                    tool_names(&actor).await.iter().any(|n| n == "rp__search"),
                    "premise: the cached tool is registered before the handshake"
                );
                let bridge = actor.agent.borrow().tool_bridge().clone();
                let mut call =
                    std::pin::pin!(bridge.call("rp__search", serde_json::json!({}), "early-call"));
                assert!(futures::poll!(&mut call).is_pending());
                let diff = actor
                    .mcp_state
                    .lock()
                    .await
                    .update_configs_diff(Vec::new())
                    .expect("the removal is a diff");
                actor.apply_mcp_config_diff(&diff, None);
                let result = tokio::time::timeout(std::time::Duration::from_secs(20), call)
                    .await
                    .expect("call never finished");
                assert_eq!(
                    srv.calls.load(std::sync::atomic::Ordering::SeqCst),
                    0,
                    "(3) the call was sent to a removed server"
                );
                assert!(result.unwrap_err().to_string().contains("was not sent"));
                fuigo_mcp::tool_cache::remove(&key);
            })
            .await;
    }

    #[tokio::test]
    async fn removing_a_server_after_send_reports_an_unknown_result_once() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("search")]), false);
                let (actor, mut rx) =
                    actor_with(vec![uncovered("called", &srv.serve().await)]).await;
                actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;
                let (entered, _release) = Fixture::hold_request(&srv.next_call);
                let state = actor.mcp_state.clone();
                let call = tokio::task::spawn_local(async move {
                    crate::extensions::mcp::call_mcp_tool(
                        &state,
                        "called",
                        None,
                        "search",
                        serde_json::json!({}),
                    )
                    .await
                });
                entered.await.unwrap();
                assert!(actor.swap_mcp_servers(Vec::new(), Vec::new(), false).await);
                let error = tokio::time::timeout(std::time::Duration::from_secs(5), call)
                    .await
                    .expect("removed server released its call")
                    .unwrap()
                    .unwrap_err();
                assert!(error.contains("was sent, its result is unknown"), "{error}");
                assert_eq!(srv.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            })
            .await;
    }

    /// With `[mcp] tool_cache = false` a `list_changed` re-list still replaces the tools but
    /// writes no cache entry.
    #[tokio::test]
    async fn with_the_cache_off_a_relist_writes_no_entry() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("old")]), false);
                let url = srv.serve().await;
                let key = unique_key("offrelist");
                TOOL_CACHE_OFF.with(|c| c.set(true));
                let (actor, mut rx) = actor_with(vec![stamped("or", &url, &key, None)]).await;
                actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;
                srv.set_tools(serde_json::json!([ui_tool("new")]));
                actor.relist_mcp_server_tools("or").await;
                settle_cache_writes().await;
                let names = tool_names(&actor).await;
                let written = cached_tool_names(&key);
                TOOL_CACHE_OFF.with(|c| c.set(false));
                assert!(
                    names.iter().any(|n| n == "or__new"),
                    "the re-list itself must still run: {names:?}"
                );
                assert_eq!(
                    written, None,
                    "(3) tool_cache = false still wrote the cache"
                );
            })
            .await;
    }

    // ── F2 A2: servers that start on first use ──────────────────────────────────────────────────

    thread_local! {
        /// Test seam: what `starts_lazily` answers on this thread, without writing the shared test home's config.
        pub(super) static LAZY_START: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
        /// Calls of `starts_lazily` on this thread.
        pub(super) static LAZY_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn lazy_start_is_off_by_default_and_a_server_key_wins_over_the_global_one() {
        use super::lazy_precedence as p;
        let layers = super::McpLayers::load();
        assert!(!super::starts_lazily(&layers)(None));
        assert!(!p(None, None, None));
        assert!(p(None, None, Some(true)));
        assert!(!p(None, Some(false), Some(true)));
        assert!(p(None, Some(true), Some(false)));
        assert!(!p(Some(false), Some(true), Some(true)), "an admin pin wins");
    }

    /// A stdio MCP server in plain sh that lists one tool `$2`; one line in `$1` per process started.
    #[cfg(unix)]
    const SH_SERVER: &str = r#"echo $$ >> "$1"
while IFS= read -r line; do
  id=${line#*\"id\":}; id=${id%%[,\}]*}
  case "$line" in
    *'"method":"initialize"'*)
      if [ -n "$6" ] && [ -p "$6" ]; then
        printf 'waiting
' > "$7"
        IFS= read -r gate < "$6" || exit 3
      fi
      if [ -n "$5" ] && [ ! -f "$5" ]; then exit 3; fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"instructions":"live text","serverInfo":{"name":"f","version":"0"}}}\n' "$id";;
    *'"method":"tools/list"'*)
      if [ "$3" = exit-list ] && [ ! -f "$1.exited" ]; then
        : > "$1.exited"
        exit 3
      fi
      if [ "$3" = fail-list ]; then
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"listing unavailable"}}\n' "$id"
        continue
      fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"%s","description":"fixture tool","inputSchema":{"type":"object","properties":{}}}]}}\n' "$id" "$2"
      if [ "$3" != exit-list ]; then eval "$3"; fi;;
    *'"method":"tools/call"'*)
      if [ "$4" = ask ]; then
        echo '{"jsonrpc":"2.0","id":999,"method":"elicitation/create","params":{"mode":"form","message":"Proceed?","requestedSchema":{"type":"object","properties":{}}}}'
        IFS= read -r answer || exit 1
        case "$answer" in *'"action":"accept"'*) ;; *) exit 2 ;; esac
      fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"called it"}]}}\n' "$id";;
    *'"method":"resources/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"resources":[{"uri":"r://1","name":"one"}]}}\n' "$id";;
  esac
done"#;

    #[cfg(unix)]
    struct LazyRig {
        actor: Arc<super::SessionActor>,
        rx: GatewayRx,
        channels: Option<(
            tokio::sync::mpsc::UnboundedReceiver<fuigo_mcp::servers::McpClientEvent>,
            tokio::sync::mpsc::UnboundedReceiver<fuigo_mcp::servers::McpRelist>,
        )>,
        marker: std::path::PathBuf,
        key: String,
        _dir: tempfile::TempDir,
    }

    /// An actor with one stamped stdio server `lz` listing `live_tool`, and a sealed `cached` list when given.
    #[cfg(unix)]
    async fn lazy_rig(live_tool: &str, cached: Option<&str>) -> LazyRig {
        use crate::util::config::mcp_approvals as ap;
        let dir = tempfile::tempdir().expect("dir");
        let marker = dir.path().join("starts");
        let key = unique_key("lazy");
        let mut server = agent_client_protocol::McpServer::Stdio(
            agent_client_protocol::McpServerStdio::new("lz", "/bin/sh").args(vec![
                "-c".to_string(),
                SH_SERVER.to_string(),
                "sh".to_string(),
                marker.to_string_lossy().into_owned(),
                live_tool.to_string(),
            ]),
        );
        ap::set_stamp(&mut server, &test_stamp(&key));
        ap::approve_mcp_definition(&key, "d1").expect("approve");
        if let Some(name) = cached {
            super::write_tool_cache(
                &key,
                "d1",
                "lz",
                vec![tool(name)],
                Some("cached text".into()),
            );
        }
        let (actor, rx) = actor_with(vec![server]).await;
        wired_rig(actor, rx, marker, key, dir).await
    }

    /// `actor` with its own event log, and the channels [`LazyRig::run_dispatcher`] drives.
    #[cfg(unix)]
    async fn wired_rig(
        mut actor: super::SessionActor,
        rx: GatewayRx,
        marker: std::path::PathBuf,
        key: String,
        dir: tempfile::TempDir,
    ) -> LazyRig {
        #[allow(
            clippy::disallowed_methods,
            reason = "a test event log in a temporary directory"
        )]
        {
            actor.events = crate::session::events::EventTracker::new_at(dir.path());
        }
        let (event_tx, events) = tokio::sync::mpsc::unbounded_channel();
        let (relist_tx, relists) = tokio::sync::mpsc::unbounded_channel();
        {
            let mut st = actor.mcp_state.lock().await;
            st.set_client_event_tx(Some(event_tx));
            st.relist_tx = Some(relist_tx);
            st.set_elicitation_tx(Some(fuigo_mcp::elicitation::ElicitationInbox::new()));
        }
        LazyRig {
            actor: cyclic_actor(actor),
            rx,
            channels: Some((events, relists)),
            marker,
            key,
            _dir: dir,
        }
    }

    #[cfg(unix)]
    impl LazyRig {
        fn starts(&self) -> usize {
            std::fs::read_to_string(&self.marker).map_or(0, |s| s.lines().count())
        }

        async fn client(&self) -> Arc<crate::session::mcp_servers::McpClient> {
            let st = self.actor.mcp_state.lock().await;
            Arc::clone(st.owned_clients.get("lz").expect("lz is published"))
        }

        /// The status dispatcher and the re-list task, wired as `run_loop` does.
        async fn run_dispatcher(&mut self) {
            let (events, mut relist_rx) = self.channels.take().expect("one dispatcher");
            let relist_tx = self.actor.mcp_state.lock().await.relist_tx.clone();
            let actor = Arc::clone(&self.actor);
            tokio::task::spawn_local(async move {
                while let Some(server) = relist_rx.recv().await {
                    actor.relist_mcp_request(server).await;
                }
            });
            let gateway = self.actor.notifications.gateway.clone();
            let shutdown = crate::session::mcp_dispatcher::new_shutdown_state();
            let actions: std::rc::Rc<dyn crate::session::mcp_restart::RestartActions> =
                std::rc::Rc::new(super::super::spawn::SessionRestartActions::new(
                    Arc::clone(&self.actor),
                    Arc::clone(&shutdown),
                ));
            tokio::task::spawn_local(crate::session::mcp_dispatcher::run_dispatcher_with_relist(
                "s".to_string(),
                events,
                gateway,
                Arc::clone(&self.actor.mcp_state),
                shutdown,
                Some(actions),
                std::path::PathBuf::from("/"),
                relist_tx,
            ));
        }
    }

    /// P-66: session init, a bridge rebuild and a subagent's listing offer a lazy server's cached tools and start
    /// nothing; `/mcps` shows it idle. Its first use starts it once and reconciles the list: one push, the cache
    /// rewritten, the watcher armed.
    #[tokio::test]
    async fn a_sealed_lazy_record_can_defer_a_dynamic_launch_without_offering_old_tools() {
        use crate::util::config::mcp_approvals as ap;
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let key = unique_key("dynamic-lazy");
                let timing_key = ap::lazy_cache_key(&key);
                let mut config = acp::McpServer::Stdio(acp::McpServerStdio::new(
                    "local",
                    dir.path().join("unavailable"),
                ));
                let mut stamp = test_stamp(&key);
                stamp.lazy = Some(true);
                ap::set_stamp(&mut config, &stamp);
                ap::skip_tool_cache(&mut config);
                ap::approve_mcp_definition(&key, "d1").unwrap();
                super::write_sealed_tool_cache(&key, &timing_key, "d1", "local", Vec::new(), None);

                for readable in [true, false] {
                    if !readable {
                        fuigo_mcp::tool_cache::write(&timing_key, b"incomplete");
                    }
                    let (actor, mut rx) = actor_with(vec![config.clone()]).await;
                    let (events, _event_rx) = tokio::sync::mpsc::unbounded_channel();
                    let (relists, _relist_rx) = tokio::sync::mpsc::unbounded_channel();
                    {
                        let mut state = actor.mcp_state.lock().await;
                        state.set_client_event_tx(Some(events));
                        state.relist_tx = Some(relists);
                    }
                    actor.ensure_mcp_tools_initialized().await;
                    let frames = until_initialized(&mut rx).await;
                    let state = actor.mcp_state.lock().await;
                    assert!(!state.listed_tools.contains_key("local"));
                    if readable {
                        let client = state.get_client("local").expect("the launch can wait");
                        assert!(client.is_deferred().await);
                        assert!(client.server_instructions().await.is_none());
                        assert!(frames.iter().any(
                            |(_, frame)| frame["name"] == "local" && frame["deferred"] == true
                        ));
                    } else {
                        assert!(state.get_client("local").is_none());
                        assert!(frames.iter().any(|(_, frame)| frame["name"] == "local"
                            && frame["reason"] == "handshake_failed"));
                    }
                }
                fuigo_mcp::tool_cache::remove(&timing_key);
            })
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_lazy_server_starts_on_first_use_and_is_reconciled() {
        tokio::task::LocalSet::new()
            .run_until(async {
                LAZY_START.with(|c| c.set(Some(true)));
                let mut rig = lazy_rig("fresh", Some("search")).await;
                rig.run_dispatcher().await;
                tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    rig.actor.ensure_mcp_tools_initialized(),
                )
                .await
                .expect("init waited for an idle server");
                let msgs = until_initialized(&mut rig.rx).await;
                let progress = msgs
                    .iter()
                    .find(|(m, _)| m == crate::extensions::mcp::mcp_methods::INIT_PROGRESS)
                    .expect("init progress");
                assert_eq!(progress.1["total"], 0, "an idle server is not counted");
                let status = msgs
                    .iter()
                    .find(|(m, _)| m == crate::session::mcp_dispatcher::SERVER_STATUS_METHOD)
                    .expect("a status push");
                assert_eq!(
                    (&status.1["status"], &status.1["deferred"]),
                    (&serde_json::json!("ready"), &serde_json::json!(true))
                );
                assert!(rig.actor.mcp_state.lock().await.is_initialized());
                assert!(
                    tool_names(&rig.actor)
                        .await
                        .contains(&"lz__search".to_string())
                );

                *rig.actor.agent.borrow_mut() = super::super::support::test_agent_default().await;
                rig.actor.re_register_mcp_tools_on_rebuilt_bridge().await;
                assert!(
                    tool_names(&rig.actor)
                        .await
                        .contains(&"lz__search".to_string())
                );

                let client = rig.client().await;
                let child = Arc::new(tokio::sync::Mutex::new(
                    crate::session::mcp_servers::McpState::new(vec![]),
                ));
                assert_eq!(
                    client
                        .get_tool_registrations(child)
                        .await
                        .expect("list")
                        .len(),
                    1
                );
                assert_eq!(
                    client.server_instructions().await.as_deref(),
                    Some("cached text")
                );

                let bridge = rig.actor.agent.borrow().tool_bridge().clone();
                let snapshot =
                    crate::extensions::mcp::build_mcp_status(&rig.actor.mcp_state, &bridge, None)
                        .await;
                let row = snapshot
                    .clients
                    .iter()
                    .find(|c| c.name == "lz")
                    .expect("a row");
                assert_eq!(row.status, crate::extensions::mcp::McpSessionStatus::Ready);
                assert!(row.deferred);
                assert_eq!(row.tools.len(), 1);
                assert_eq!(rig.starts(), 0, "something started the idle server");
                drain(&mut rig.rx);

                assert!(
                    client.has_elicitation_tx(),
                    "its first call could not ask the user"
                );

                use fuigo_tool_runtime::Tool as _;
                let regs = client
                    .get_tool_registrations(Arc::clone(&rig.actor.mcp_state))
                    .await
                    .expect("cached");
                let out = regs[0]
                    .tool
                    .run(
                        fuigo_tool_runtime::ToolCallContext::default(),
                        serde_json::json!({}),
                    )
                    .await
                    .expect("first use");
                assert!(format!("{out:?}").contains("called it"));
                let actor = Arc::clone(&rig.actor);
                assert!(
                    eventually(async || tool_names(&actor)
                        .await
                        .contains(&"lz__fresh".to_string()))
                    .await,
                    "the live list was not reconciled"
                );
                let key = rig.key.clone();
                assert!(
                    eventually(async || cached_tool_names(&key) == Some(vec!["fresh".to_string()]))
                        .await,
                    "the cache was not rewritten"
                );
                assert!(
                    !tool_names(&rig.actor)
                        .await
                        .contains(&"lz__search".to_string())
                );
                assert!(!rig.actor.mcp_state.lock().await.cached.contains("lz"));
                let live =
                    crate::extensions::mcp::build_mcp_status(&rig.actor.mcp_state, &bridge, None)
                        .await;
                assert!(
                    !live
                        .clients
                        .iter()
                        .find(|c| c.name == "lz")
                        .unwrap()
                        .deferred
                );
                assert_eq!(tools_changed_for(&drain(&mut rig.rx), "lz"), 1);
                assert!(
                    !client
                        .arm_liveness_watcher(fuigo_mcp::liveness::DEFAULT_POLL_INTERVAL)
                        .await,
                    "the started server has no watcher"
                );
                assert_eq!(rig.starts(), 1);
                LAZY_START.with(|c| c.set(None));
                fuigo_mcp::tool_cache::remove(&rig.key);
            })
            .await;
    }

    /// Without a sealed list there is nothing to offer, so a lazy server starts at once; so does a server that is not
    /// lazy.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_lazy_server_without_a_cache_entry_and_an_eager_one_start_at_once() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for (lazy, cached) in [(true, None), (false, Some("search"))] {
                    LAZY_START.with(|c| c.set(Some(lazy)));
                    let mut rig = lazy_rig("search", cached).await;
                    rig.actor.ensure_mcp_tools_initialized().await;
                    until_initialized(&mut rig.rx).await;
                    assert_eq!(rig.starts(), 1, "lazy={lazy}");
                    LAZY_START.with(|c| c.set(None));
                    fuigo_mcp::tool_cache::remove(&rig.key);
                }
            })
            .await;
    }

    /// Beside an eager server, an idle lazy one is in no count and holds nothing up, while the Blocking wait still
    /// waits for the eager one. A failure recorded before it was deferred is forgotten.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_idle_lazy_server_beside_an_eager_one_is_not_part_of_init() {
        tokio::task::LocalSet::new()
            .run_until(async {
                LAZY_START.with(|c| c.set(Some(true)));
                let slow = Fixture::new(serde_json::json!([ui_tool("ping")]), true);
                let url = slow.serve().await;
                let mut rig = lazy_rig("search", Some("search")).await;
                {
                    let mut st = rig.actor.mcp_state.lock().await;
                    st.configs.push(uncovered("eager", &url));
                    st.init_failed
                        .insert("lz".to_string(), "earlier".to_string());
                }
                rig.run_dispatcher().await;
                rig.actor.ensure_mcp_tools_initialized().await;
                let waited = tokio::time::timeout(
                    std::time::Duration::from_millis(500),
                    rig.actor.wait_for_mcp_initialized(),
                );
                assert!(
                    waited.await.is_err(),
                    "the wait did not hold for the eager server"
                );
                slow.release();
                let msgs = until_initialized(&mut rig.rx).await;
                let progress = msgs
                    .iter()
                    .find(|(m, _)| m == crate::extensions::mcp::mcp_methods::INIT_PROGRESS)
                    .expect("init progress");
                assert_eq!(progress.1["total"], 1);
                assert_eq!(progress.1["pending"], serde_json::json!(["eager"]));
                assert!(rig.actor.mcp_state.lock().await.init_failed.is_empty());
                assert_eq!(rig.starts(), 0);
                let log: String = std::fs::read_dir(rig.marker.parent().expect("dir"))
                    .expect("event dir")
                    .flatten()
                    .filter(|f| f.path().extension().is_some_and(|e| e == "jsonl"))
                    .filter_map(|f| std::fs::read_to_string(f.path()).ok())
                    .collect();
                let events: Vec<serde_json::Value> = log
                    .lines()
                    .filter_map(|l| serde_json::from_str(l).ok())
                    .collect();
                let starting: Vec<_> = events
                    .iter()
                    .filter(|e| e["type"] == "mcp_server_starting")
                    .map(|e| e["server_name"].as_str().unwrap())
                    .collect();
                assert_eq!(starting, ["eager"]);
                let done = events
                    .iter()
                    .find(|e| e.get("total_servers").is_some())
                    .unwrap_or_else(|| panic!("no init event in {log}"));
                assert_eq!(done["total_servers"], 1, "{done}");
                LAZY_START.with(|c| c.set(None));
                fuigo_mcp::tool_cache::remove(&rig.key);
            })
            .await;
    }

    /// A session without the status dispatcher (a subagent) could not reconcile a first start, so it starts the server
    /// at once.
    #[cfg(unix)]
    #[tokio::test]
    async fn without_a_dispatcher_a_lazy_server_starts_at_once() {
        tokio::task::LocalSet::new()
            .run_until(async {
                LAZY_START.with(|c| c.set(Some(true)));
                let mut rig = lazy_rig("search", Some("search")).await;
                rig.actor.mcp_state.lock().await.relist_tx = None;
                rig.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rig.rx).await;
                assert_eq!(rig.starts(), 1);
                LAZY_START.with(|c| c.set(None));
                fuigo_mcp::tool_cache::remove(&rig.key);
            })
            .await;
    }

    /// A failed first start schedules no restart ladder: the server stays deferred, its tools stay registered.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_first_start_is_not_restarted_by_the_ladder() {
        tokio::task::LocalSet::new()
            .run_until(async {
                LAZY_START.with(|c| c.set(Some(true)));
                let mut rig = lazy_rig("search", Some("search")).await;
                {
                    let mut st = rig.actor.mcp_state.lock().await;
                    if let Some(agent_client_protocol::McpServer::Stdio(s)) = st.configs.first_mut()
                    {
                        s.args[1] = "echo $$ >> \"$1\"; exit 3".to_string();
                    }
                }
                rig.run_dispatcher().await;
                rig.actor.ensure_mcp_tools_initialized().await;
                assert!(rig.client().await.ensure_initialized().await.is_err());
                // The ladder's first attempt would come 1 s after the event and report itself.
                tokio::time::pause();
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                tokio::time::resume();
                let reasons: Vec<String> = drain(&mut rig.rx)
                    .into_iter()
                    .filter(|(m, _)| m == crate::session::mcp_dispatcher::SERVER_STATUS_METHOD)
                    .map(|(_, p)| p["reason"].to_string())
                    .collect();
                assert!(
                    reasons.iter().any(|r| r.contains("handshake")),
                    "premise: the failure was reported: {reasons:?}"
                );
                assert!(
                    !reasons.iter().any(|r| r.contains("restart")),
                    "the ladder ran for a deferred server: {reasons:?}"
                );
                assert_eq!(rig.starts(), 1, "the ladder restarted a deferred server");
                assert!(rig.client().await.is_deferred().await);
                assert!(
                    tool_names(&rig.actor)
                        .await
                        .contains(&"lz__search".to_string())
                );
                LAZY_START.with(|c| c.set(None));
                fuigo_mcp::tool_cache::remove(&rig.key);
            })
            .await;
    }

    /// A subagent that inherited a server before its first start offers the cached tools, and takes over the
    /// live list before the model request after that start: one push when the lists differ, none when they do not.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_subagent_takes_over_the_live_list_after_the_first_start() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for (live, pushes) in [("fresh", 1), ("search", 0)] {
                    LAZY_START.with(|c| c.set(Some(true)));
                    let mut rig = lazy_rig(live, Some("search")).await;
                    rig.actor.ensure_mcp_tools_initialized().await;
                    until_initialized(&mut rig.rx).await;
                    let (child, mut child_rx) = actor_with(vec![]).await;
                    {
                        let parent = rig.actor.mcp_state.lock().await;
                        let pool = crate::session::mcp_servers::SharedMcpPool::from_state(&parent);
                        let mut st = child.mcp_state.lock().await;
                        st.import_shared_clients(&pool);
                        st.set_client_event_tx(None);
                    }
                    child.register_shared_client_tools().await;
                    child.maybe_inject_mcp_reminder().await;
                    assert!(tool_names(&child).await.contains(&"lz__search".to_string()));
                    assert_eq!(rig.starts(), 0, "inheriting started the server");
                    drain(&mut child_rx);

                    rig.client()
                        .await
                        .ensure_initialized()
                        .await
                        .expect("first use");
                    child.maybe_inject_mcp_reminder().await;
                    child.maybe_inject_mcp_reminder().await;
                    let names = tool_names(&child).await;
                    assert!(names.contains(&format!("lz__{live}")), "{names:?}");
                    assert_eq!(names.iter().filter(|n| n.starts_with("lz__")).count(), 1);
                    // This rig runs no dispatcher, so nobody else armed it: a child must not (nothing would cancel it).
                    assert!(
                        rig.client()
                            .await
                            .arm_liveness_watcher(fuigo_mcp::liveness::DEFAULT_POLL_INTERVAL)
                            .await,
                        "the subagent armed its parent's watcher"
                    );
                    assert_eq!(
                        tools_changed_for(&drain(&mut child_rx), "lz"),
                        pushes,
                        "{live}"
                    );
                    assert_eq!(rig.starts(), 1);
                    LAZY_START.with(|c| c.set(None));
                    fuigo_mcp::tool_cache::remove(&rig.key);
                }
            })
            .await;
    }

    /// A resource list without a server name starts no idle server and says so; one that names it starts it.
    #[cfg(unix)]
    #[tokio::test]
    async fn listing_all_resources_names_an_idle_server_and_does_not_start_it() {
        use fuigo_tools::types::resources::McpResourceProvider as _;
        tokio::task::LocalSet::new()
            .run_until(async {
                LAZY_START.with(|c| c.set(Some(true)));
                let mut rig = lazy_rig("search", Some("search")).await;
                rig.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rig.rx).await;
                let provider = crate::extensions::mcp::McpStateResourceProvider(Arc::clone(
                    &rig.actor.mcp_state,
                ));
                let all = provider.list_resources(None).await.expect("list");
                assert_eq!(rig.starts(), 0, "the sweep started an idle server");
                assert_eq!((all.len(), all[0].server.as_str()), (1, "lz"));
                assert!(
                    all[0]
                        .description
                        .as_deref()
                        .is_some_and(|d| d.starts_with("not started"))
                );
                let one = provider
                    .list_resources(Some("lz".into()))
                    .await
                    .expect("list");
                assert_eq!((one.len(), one[0].uri.as_str()), (1, "r://1"));
                assert_eq!(rig.starts(), 1);
                LAZY_START.with(|c| c.set(None));
                fuigo_mcp::tool_cache::remove(&rig.key);
            })
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_parked_server_keeps_its_live_tools_until_revival() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut rig = lazy_rig("fresh", None).await;
                rig.run_dispatcher().await;
                rig.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rig.rx).await;
                let key = rig.key.clone();
                assert!(eventually(async || cached_tool_names(&key).is_some()).await);
                super::write_tool_cache(&rig.key, "d1", "lz", vec![tool("search")], None);
                rig.actor.mcp_state.lock().await.owned_clients.remove("lz");
                *rig.actor.agent.borrow_mut() = super::super::support::test_agent_default().await;
                rig.actor.re_register_mcp_tools_on_rebuilt_bridge().await;
                assert!(
                    !tool_names(&rig.actor)
                        .await
                        .contains(&"lz__fresh".to_owned())
                );
                drain(&mut rig.rx);
                assert!(rig.actor.park_deferred("lz", false).await);
                let names = tool_names(&rig.actor).await;
                assert!(
                    names.contains(&"lz__fresh".to_string())
                        && !names.contains(&"lz__search".to_string()),
                    "{names:?}"
                );
                assert_eq!(
                    tools_changed_for(&drain(&mut rig.rx), "lz"),
                    0,
                    "the live list stayed"
                );

                rig.client()
                    .await
                    .ensure_initialized()
                    .await
                    .expect("revival");
                let actor = Arc::clone(&rig.actor);
                assert!(
                    eventually(async || tool_names(&actor)
                        .await
                        .contains(&"lz__fresh".to_string()))
                    .await
                );
                assert!(
                    eventually(async || cached_tool_names(&key) == Some(vec!["fresh".to_string()]))
                        .await
                );
                assert_eq!(
                    tools_changed_for(&drain(&mut rig.rx), "lz"),
                    0,
                    "identical live list after revival"
                );
                fuigo_mcp::tool_cache::remove(&rig.key);
            })
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_first_list_recovers_only_a_stdio_transport_that_closed() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for fault in ["fail-list", "exit-list"] {
                    let mut rig = lazy_rig("lookup", None).await;
                    {
                        let mut state = rig.actor.mcp_state.lock().await;
                        let acp::McpServer::Stdio(config) = &mut state.configs[0] else {
                            unreachable!()
                        };
                        config.args.push(fault.to_owned());
                    }
                    rig.run_dispatcher().await;
                    rig.actor.ensure_mcp_tools_initialized().await;
                    until_initialized(&mut rig.rx).await;
                    if fault == "exit-list" {
                        let recovered = restart_status(&mut rig.rx).await;
                        assert_eq!(recovered["reason"], "restart_succeeded");
                        assert!(
                            eventually(async || tool_names(&rig.actor)
                                .await
                                .contains(&"lz__lookup".to_owned()))
                            .await
                        );
                    }
                    let response = crate::extensions::mcp::call_mcp_tool(
                        &rig.actor.mcp_state,
                        "lz",
                        None,
                        "lookup",
                        serde_json::json!({}),
                    )
                    .await
                    .expect("the transport can still call tools");
                    assert_eq!(response.content[0].text, "called it");
                    assert_eq!(rig.starts(), if fault == "exit-list" { 2 } else { 1 });
                    settle_cache_writes().await;
                    fuigo_mcp::tool_cache::remove(&rig.key);
                }
            })
            .await;
    }

    #[tokio::test]
    async fn server_status_matches_published_trace() {
        use crate::extensions::mcp::mcp_methods::{INIT_PROGRESS, TOOLS_CHANGED};
        use crate::session::mcp_dispatcher::{COALESCE_WINDOW, SERVER_STATUS_METHOD};
        use serde_json::{Value, json};

        fn status(name: &str, state: &str, reason: &str) -> Value {
            json!({"sessionId":"session","name":name,"source":"local","status":state,"reason":reason,"tools":null})
        }
        fn record(
            actual: &mut Vec<(&'static str, String, Value)>,
            phase: &'static str,
            frames: Vec<(String, Value)>,
        ) {
            for (method, mut value) in frames {
                if !matches!(
                    method.as_str(),
                    SERVER_STATUS_METHOD | INIT_PROGRESS | TOOLS_CHANGED | "fuigo/mcp_initialized"
                ) {
                    continue;
                }
                // Every frame carries the prompt scope, empty outside a prompt.
                assert_eq!(
                    value.as_object_mut().unwrap().remove("_meta"),
                    Some(json!({"promptId":null,"originPromptId":null}))
                );
                if let Some(session) = value.get_mut("sessionId")
                    && session.is_string()
                {
                    *session = json!("session");
                }
                if let Some(elapsed) = value.get_mut("elapsedMs")
                    && !matches!(phase, "equal" | "rotated")
                {
                    assert!(elapsed.is_u64());
                    *elapsed = json!(0);
                }
                actual.push((phase, method, value));
            }
        }

        tokio::task::LocalSet::new().run_until(async {
            let mut actual = Vec::new();
            let mut expected = Vec::new();
            let initialized = |count| json!({"sessionId":"session","mcpToolCount":count,"elapsedMs":0});
            let progress = |connected, pending: &[&str]| {
                json!({"sessionId":"session","total":1,"connected":connected,"pending":pending})
            };
            let mut row = |phase, method: &str, value| expected.push((phase, method.to_owned(), value));

            for (phase, cached) in [("fresh", None), ("same cache", Some("current")), ("changed cache", Some("previous"))] {
                let fixture = Fixture::new(json!([tool("current")]), false);
                let key = unique_key("trace-cache");
                let url = fixture.serve().await;
                let config = match cached {
                    Some(name) => stamped("trace", &url, &key, Some(vec![tool(name)])),
                    None => uncovered("trace", &url),
                };
                let (actor, mut rx) = actor_with(vec![config]).await;
                actor.ensure_mcp_tools_initialized().await;
                record(&mut actual, phase, until_initialized(&mut rx).await);
                tokio::time::sleep(COALESCE_WINDOW * 2).await;
                record(&mut actual, phase, drain(&mut rx));

                row(phase, INIT_PROGRESS, progress(0, &["trace"]));
                if cached.is_some() {
                    row(phase, INIT_PROGRESS, progress(0, &[]));
                }
                row(phase, INIT_PROGRESS, progress(1, &[]));
                if phase == "changed cache" {
                    row(phase, TOOLS_CHANGED, json!({"sessionId":"session","serverName":"trace"}));
                }
                row(phase, "fuigo/mcp_initialized", initialized(1));
                assert!(tool_names(&actor).await.contains(&"trace__current".to_owned()));
                fuigo_mcp::tool_cache::remove(&key);
            }

            let missing = tempfile::tempdir().unwrap();
            let config = acp::McpServer::Stdio(acp::McpServerStdio::new(
                "trace", missing.path().join("unavailable"),
            ));
            let mut config = config;
            crate::util::config::mcp_approvals::mark_uncovered(&mut config, "client");
            let (actor, mut rx) = actor_with(vec![config]).await;
            actor.ensure_mcp_tools_initialized().await;
            record(&mut actual, "missing command", until_initialized(&mut rx).await);
            row("missing command", INIT_PROGRESS, progress(0, &["trace"]));
            let mut missing = status("trace", "unavailable", "handshake_failed");
            missing["detail"] = json!("Failed to spawn MCP server 'trace': command not found");
            missing["failureKind"] = json!("command_not_started");
            row("missing command", SERVER_STATUS_METHOD, missing);
            row("missing command", INIT_PROGRESS, progress(0, &[]));
            row("missing command", "fuigo/mcp_initialized", initialized(0));

            let fixture = Fixture::new(json!([tool("current")]), false);
            let config = uncovered("trace", &fixture.serve().await);
            let (actor, mut rx) = actor_with(vec![config.clone()]).await;
            let actor = cyclic_actor(actor);
            let (entered, release) = Fixture::hold_request(&fixture.next_list);
            actor.ensure_mcp_tools_initialized().await;
            tokio::time::timeout(std::time::Duration::from_secs(10), entered).await.unwrap().unwrap();
            assert!(!actor.swap_mcp_servers(vec![config], vec![], true).await);
            actor.flush_mcp_list_replies().await;
            record(&mut actual, "list held", drain(&mut rx));
            row("list held", INIT_PROGRESS, progress(0, &["trace"]));
            release.send(false).unwrap();
            record(&mut actual, "failed list", until_initialized(&mut rx).await);
            record(&mut actual, "failed list", until_initialized(&mut rx).await);
            let mut failure = status("trace", "unavailable", "handshake_failed");
            failure["detail"] = json!("MCP server returned an error");
            failure["failureKind"] = json!("other");
            row("failed list", SERVER_STATUS_METHOD, failure);
            row("failed list", INIT_PROGRESS, progress(1, &[]));
            row("failed list", "fuigo/mcp_initialized", initialized(0));
            row("failed list", "fuigo/mcp_initialized", initialized(0));

            actor.finish_mcp_list_request().await;
            record(&mut actual, "equal", drain(&mut rx));
            row("equal", "fuigo/mcp_initialized", initialized(0));

            let request_id = uuid::Uuid::new_v4();
            let consent_url = "https://example.test/consent";
            (actor.auth_url_sink("trace", request_id))(consent_url);
            record(&mut actual, "consent", drain(&mut rx));
            let mut consent = status("trace", "needsauth", "auth_expired");
            consent["authUrl"] = json!(consent_url);
            consent["requestId"] = json!(request_id);
            row("consent", SERVER_STATUS_METHOD, consent);

            {
                use fuigo_mcp::servers::{LivenessCheck, McpClient, McpClientEvent};
                let fixture = Fixture::new(json!([tool("current")]), false);
                let (actor, mut rx) = actor_with(vec![uncovered("trace", &fixture.serve().await)]).await;
                let actor = cyclic_actor(actor);
                let (tx, events) = tokio::sync::mpsc::unbounded_channel();
                actor.mcp_state.lock().await.set_client_event_tx(Some(tx.clone()));
                let shutdown = crate::session::mcp_dispatcher::new_shutdown_state();
                let actions = std::rc::Rc::new(super::super::spawn::SessionRestartActions::new(
                    actor.clone(), shutdown.clone(),
                ));
                tokio::task::spawn_local(crate::session::mcp_dispatcher::run_dispatcher(
                    "session".to_owned(), events, actor.notifications.gateway.clone(),
                    actor.mcp_state.clone(), shutdown, Some(actions), actor.session_info.cwd_path(),
                ));
                actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;
                tokio::time::sleep(COALESCE_WINDOW * 2).await;
                drain(&mut rx);
                let client = actor.mcp_state.lock().await.get_client("trace").unwrap().clone();
                client.set_event_tx(None);
                client.set_liveness_handle(None);
                client.ensure_initialized().await.unwrap().cancellation_token().cancel();
                assert!(eventually(async || matches!(client.liveness_check().await, LivenessCheck::TransportClosed)).await);
                client.recover().await.unwrap();
                let close = || client.owned_event(McpClientEvent::TransportClosed {
                    server: "trace".to_owned(), client_id: client.client_id(),
                });
                tx.send(close()).unwrap();
                tokio::time::sleep(COALESCE_WINDOW * 2).await;
                record(&mut actual, "reconnected", drain(&mut rx));
                row("reconnected", SERVER_STATUS_METHOD, status("trace", "unavailable", "transport_closed"));
                assert_eq!(fixture.starts(), 2);

                fixture.set_tools(json!([tool("new_tool")]));
                let id = actor.mcp_state.lock().await.server_id("trace").unwrap();
                let mut notice = None;
                actor.register_recovered_mcp("trace", id, &client, Some(&mut notice)).await;
                assert!(tool_names(&actor).await.contains(&"trace__new_tool".to_owned()));
                crate::session::mcp_restart::forward_status(
                    &actor.notifications.gateway,
                    &serde_json::from_value(status("trace", "ready", "restart_succeeded")).unwrap(),
                );
                tx.send(client.owned_event(McpClientEvent::ToolsAvailable {
                    server: "trace".to_owned(),
                    notice,
                })).unwrap();
                let mut frames = Vec::new();
                assert!(eventually(async || {
                    frames.extend(drain(&mut rx));
                    frames.iter().any(|(method, _)| method == TOOLS_CHANGED)
                }).await);
                record(&mut actual, "recovered list", frames);
                row("recovered list", SERVER_STATUS_METHOD, status("trace", "ready", "restart_succeeded"));
                row("recovered list", SERVER_STATUS_METHOD, status("trace", "ready", "config_changed"));
                row("recovered list", TOOLS_CHANGED, json!({"sessionId":"session","serverName":"trace"}));

                actor.mcp_state.lock().await.owned_clients.insert(
                    "trace".to_owned(), Arc::new(McpClient::stub("trace")),
                );
                tx.send(close()).unwrap();
                tokio::time::sleep(COALESCE_WINDOW * 2).await;
                record(&mut actual, "replaced", drain(&mut rx));
            }

            #[cfg(unix)]
            {
                use fuigo_mcp::servers::McpClientEvent;
                let mut rig = lazy_rig("before", None).await;
                rig.run_dispatcher().await;
                rig.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rig.rx).await;
                tokio::time::sleep(COALESCE_WINDOW * 2).await;
                drain(&mut rig.rx);
                let old = rig.client().await;
                {
                    let mut state = rig.actor.mcp_state.lock().await;
                    let acp::McpServer::Stdio(config) = &mut state.configs[0] else { unreachable!() };
                    config.args[4] = "after".to_owned();
                    let tx = state.client_event_tx().unwrap();
                    old.set_liveness_handle(None);
                    old.ensure_initialized().await.unwrap().cancellation_token().cancel();
                    tx.send(old.owned_event(McpClientEvent::TransportClosed {
                        server: "lz".to_owned(),
                        client_id: old.client_id(),
                    })).unwrap();
                }
                assert!(eventually(async || tool_names(&rig.actor).await.contains(&"lz__after".to_owned())).await);
                tokio::time::sleep(COALESCE_WINDOW * 2).await;
                record(&mut actual, "restart", drain(&mut rig.rx));
                row("restart", SERVER_STATUS_METHOD, status("lz", "unavailable", "transport_closed"));
                row("restart", SERVER_STATUS_METHOD, status("lz", "ready", "restart_succeeded"));
                row("restart", SERVER_STATUS_METHOD, status("lz", "ready", "config_changed"));
                row("restart", TOOLS_CHANGED, json!({"sessionId":"session","serverName":"lz"}));

                let next = rig.client().await;
                let tx = rig.actor.mcp_state.lock().await.client_event_tx().unwrap();
                for _ in 0..2 {
                    tx.send(next.owned_event(McpClientEvent::ToolsChanged { server: "lz".to_owned() })).unwrap();
                }
                tokio::time::sleep(COALESCE_WINDOW * 2).await;
                record(&mut actual, "two notices", drain(&mut rig.rx));
                row("two notices", SERVER_STATUS_METHOD, status("lz", "ready", "config_changed"));
                settle_cache_writes().await;
                fuigo_mcp::tool_cache::remove(&rig.key);
            }
            #[cfg(unix)]
            {
                use crate::util::config::mcp_approvals as ap;
                use fuigo_tools::types::tool_index::ToolSearchIndex as _;
                let mut first = lazy_rig("previous", None).await;
                let key = first.key.clone();
                let timing_key = ap::lazy_cache_key(&key);
                {
                    let mut state = first.actor.mcp_state.lock().await;
                    let mut stamp = ap::read_stamp(&state.configs[0]).unwrap();
                    stamp.lazy = Some(true);
                    ap::set_stamp(&mut state.configs[0], &stamp);
                    ap::skip_tool_cache(&mut state.configs[0]);
                }
                first.run_dispatcher().await;
                first.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut first.rx).await;
                assert!(eventually(async || cached_tool_names(&timing_key) == Some(Vec::new())).await);
                assert_eq!(first.starts(), 1);
                assert!(cached_tool_names(&key).is_none());
                let mut config = first.actor.mcp_state.lock().await.configs[0].clone();
                let acp::McpServer::Stdio(stdio) = &mut config else { unreachable!() };
                stdio.args[4] = "current".into();
                stdio.env.push(acp::EnvVariable::new("FIXTURE_PROFILE", "rotated"));

                let (actor, rx) = actor_with(vec![config]).await;
                let mut second = wired_rig(
                    actor, rx, first.marker.clone(), key.clone(), tempfile::tempdir().unwrap(),
                ).await;
                second.run_dispatcher().await;
                second.actor.ensure_mcp_tools_initialized().await;
                record(&mut actual, "rotated", until_initialized(&mut second.rx).await);
                assert_eq!(second.starts(), 1);
                assert!(!tool_names(&second.actor).await.iter().any(|name| name.starts_with("lz__")));
                assert!(second.client().await.server_instructions().await.is_none());
                row("rotated", INIT_PROGRESS, json!({"sessionId":"session","total":0,"connected":0,"pending":[]}));
                let mut deferred = status("lz", "ready", "initialized");
                deferred["deferred"] = json!(true);
                row("rotated", SERVER_STATUS_METHOD, deferred);
                row("rotated", "fuigo/mcp_initialized", initialized(0));

                second.actor.discover_idle_mcp().await;
                let index = crate::session::tool_index::Bm25ToolSearchIndex::new(second.actor.tool_metadata_snapshot.clone());
                let search = index.search_snapshot("current", 5);
                assert!(search.results.iter().any(|tool| tool.tool_name == "lz__current"));
                assert_eq!(second.starts(), 2);

                tokio::time::sleep(COALESCE_WINDOW * 2).await;
                let (mut window, catalog): (Vec<_>, Vec<_>) = drain(&mut second.rx).into_iter()
                    .partition(|(method, _)| method == SERVER_STATUS_METHOD);
                window.sort_by_key(|(_, value)| value["reason"].as_str().unwrap_or_default().to_owned());
                record(&mut actual, "first search window", window);
                record(&mut actual, "first search list", catalog);
                row("first search window", SERVER_STATUS_METHOD, status("lz", "ready", "config_changed"));
                row("first search window", SERVER_STATUS_METHOD, status("lz", "ready", "initialized"));
                row("first search list", TOOLS_CHANGED, json!({"sessionId":"session","serverName":"lz"}));
                settle_cache_writes().await;
                fuigo_mcp::tool_cache::remove(&timing_key);
            }
            #[cfg(unix)]
            {
                use fuigo_mcp::servers::McpClientEvent;
                TOOL_CACHE_OFF.with(|off| off.set(true));
                let mut rig = lazy_rig("listed", None).await;
                let healthy = rig._dir.path().join("start-allowed");
                #[allow(clippy::disallowed_methods, reason = "a temporary launcher marker")]
                std::fs::write(&healthy, "").unwrap();
                {
                    let mut state = rig.actor.mcp_state.lock().await;
                    let acp::McpServer::Stdio(config) = &mut state.configs[0] else { unreachable!() };
                    config.args.resize(8, String::new());
                    config.args[7] = healthy.to_string_lossy().into_owned();
                }
                rig.run_dispatcher().await;
                rig.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rig.rx).await;
                assert!(tool_names(&rig.actor).await.contains(&"lz__listed".to_owned()));
                tokio::time::sleep(COALESCE_WINDOW * 2).await;
                drain(&mut rig.rx);

                #[allow(clippy::disallowed_methods, reason = "a marker file of the test server")]
                std::fs::remove_file(healthy).unwrap();
                let client = rig.client().await;
                let tx = rig.actor.mcp_state.lock().await.client_event_tx().unwrap();
                client.set_liveness_handle(None);
                client.ensure_initialized().await.unwrap().cancellation_token().cancel();
                tx.send(client.owned_event(McpClientEvent::TransportClosed {
                    server: "lz".to_owned(),
                    client_id: client.client_id(),
                })).unwrap();

                let mut frames = Vec::new();
                for (idx, seconds) in [2, 5, 17].into_iter().enumerate() {
                    advance_restart_clock(seconds).await;
                    assert!(eventually(async || {
                        frames.extend(drain(&mut rig.rx));
                        frames.iter().filter(|(_, params)| params["reason"] == "restart_failed").count() > idx
                    }).await);
                }
                assert!(eventually(async || {
                    frames.extend(drain(&mut rig.rx));
                    frames.iter().filter(|(_, params)| params["reason"] == "restart_failed").count() == 4
                }).await);
                record(&mut actual, "listed exhaustion", frames);
                row("listed exhaustion", SERVER_STATUS_METHOD, status("lz", "unavailable", "transport_closed"));
                for attempt in 1..=3 {
                    let mut frame = status("lz", "unavailable", "restart_failed");
                    frame["detail"] = json!(format!("attempt {attempt} of 3: MCP server 'lz' handshake failed: the server exited before answering"));
                    row("listed exhaustion", SERVER_STATUS_METHOD, frame);
                }
                let mut frame = status("lz", "unavailable", "restart_failed");
                frame["detail"] = json!("exhausted after 3 attempts");
                row("listed exhaustion", SERVER_STATUS_METHOD, frame);
                assert!(tool_names(&rig.actor).await.contains(&"lz__listed".to_owned()));
                assert_eq!(rig.starts(), 4);
                TOOL_CACHE_OFF.with(|off| off.set(false));
            }
            tokio::time::sleep(COALESCE_WINDOW * 2).await;
            record(&mut actual, "quiet", drain(&mut rx));
            assert_eq!(actual, expected);
        }).await;
    }

    #[tokio::test]
    async fn an_http_call_after_exhaustion_reconnects_and_rearms_the_watcher() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let fixture = Fixture::new(serde_json::json!([ui_tool("lookup")]), false);
                let (actor, rx) = actor_with(vec![uncovered("lz", &fixture.serve().await)]).await;
                let actor = cyclic_actor(actor);
                let mut rx = rx;
                let (tx, events) = tokio::sync::mpsc::unbounded_channel();
                actor.mcp_state.lock().await.set_client_event_tx(Some(tx));
                tokio::task::spawn_local(crate::session::mcp_dispatcher::run_dispatcher(
                    "s".to_owned(),
                    events,
                    actor.notifications.gateway.clone(),
                    actor.mcp_state.clone(),
                    crate::session::mcp_dispatcher::new_shutdown_state(),
                    None,
                    actor.session_info.cwd_path(),
                ));
                actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;
                let client = actor
                    .mcp_state
                    .lock()
                    .await
                    .get_client("lz")
                    .unwrap()
                    .clone();
                fixture
                    .fail
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                assert!(client.recover().await.is_err());
                client.mark_http_recovery_exhausted().await;
                drain(&mut rx);
                let call = || {
                    crate::extensions::mcp::call_mcp_tool(
                        &actor.mcp_state,
                        "lz",
                        None,
                        "lookup",
                        serde_json::json!({}),
                    )
                };
                let before = fixture.starts();
                let (left, right) = tokio::join!(call(), call());
                assert!(left.is_err() && right.is_err());
                assert_eq!(fixture.starts(), before, "no handshake during cooldown");
                tokio::time::pause();
                tokio::time::advance(std::time::Duration::from_secs(60)).await;
                tokio::time::resume();
                let (left, right) = tokio::join!(call(), call());
                assert!(left.is_err() && right.is_err());
                assert!(
                    fixture.starts() > before,
                    "one connection is due after the pause"
                );
                let before = fixture.starts();
                assert!(call().await.is_err());
                assert_eq!(
                    fixture.starts(),
                    before,
                    "a failed connection renewed the pause"
                );

                fixture
                    .fail
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                assert!(client.renew_transport_retry().await);
                let (left, right) = tokio::join!(call(), call());
                let response = left.expect("a refresh makes one new connection due");
                assert!(right.is_ok());
                assert_eq!(fixture.starts(), before + 1);
                assert_eq!(response.content[0].text, "ok");
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    loop {
                        if drain(&mut rx).iter().any(|(_, params)| {
                            params["name"] == "lz" && params["reason"] == "initialized"
                        }) {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the dispatcher saw the recovered client");
                client
                    .ensure_initialized()
                    .await
                    .unwrap()
                    .cancellation_token()
                    .cancel();
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    loop {
                        if drain(&mut rx).iter().any(|(_, params)| {
                            params["name"] == "lz" && params["reason"] == "transport_closed"
                        }) {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the next disconnection is observed");
            })
            .await;
    }

    #[cfg(unix)]
    async fn restart_status(rx: &mut GatewayRx) -> serde_json::Value {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let message = rx.recv().await.expect("gateway");
                if let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = message
                    && args.request.method.as_ref()
                        == crate::session::mcp_dispatcher::SERVER_STATUS_METHOD
                {
                    let params: serde_json::Value =
                        serde_json::from_str(args.request.params.get()).unwrap();
                    if matches!(
                        params["reason"].as_str(),
                        Some("restart_failed" | "restart_succeeded")
                    ) {
                        return params;
                    }
                }
            }
        })
        .await
        .expect("restart status")
    }

    async fn advance_restart_clock(seconds: u64) {
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(seconds)).await;
        tokio::time::resume();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_eager_server_recovers_after_four_failures_without_a_seal() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut rig = lazy_rig("search", None).await;
                let healthy = rig._dir.path().join("healthy");
                {
                    let mut state = rig.actor.mcp_state.lock().await;
                    let acp::McpServer::Stdio(config) = &mut state.configs[0] else {
                        unreachable!()
                    };
                    config.args.resize(8, String::new());
                    config.args[7] = healthy.to_string_lossy().into_owned();
                }
                rig.run_dispatcher().await;
                rig.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rig.rx).await;
                for (attempt, backoff) in [1, 4, 16].into_iter().enumerate() {
                    advance_restart_clock(backoff).await;
                    let failure = restart_status(&mut rig.rx).await;
                    assert_eq!(failure["reason"], "restart_failed");
                    assert!(
                        failure["detail"]
                            .as_str()
                            .unwrap()
                            .starts_with(&format!("attempt {} of 3:", attempt + 1))
                    );
                }
                assert!(
                    eventually(async || {
                        let client = rig
                            .actor
                            .mcp_state
                            .lock()
                            .await
                            .owned_clients
                            .get("lz")
                            .cloned();
                        match client {
                            Some(client) => client.is_deferred().await,
                            None => false,
                        }
                    })
                    .await,
                    "the failed handshake is parked"
                );
                assert!(!drain(&mut rig.rx).iter().any(|(_, params)| {
                    params["name"] == "lz" && params["reason"] == "restart_failed"
                }));
                assert_eq!(rig.starts(), 4);
                assert!(cached_tool_names(&rig.key).is_none());
                #[allow(
                    clippy::disallowed_methods,
                    reason = "marker file in this test's own temporary folder, not a session folder"
                )]
                std::fs::write(&healthy, "").unwrap();
                let call = || {
                    crate::extensions::mcp::call_mcp_tool(
                        &rig.actor.mcp_state,
                        "lz",
                        None,
                        "search",
                        serde_json::json!({}),
                    )
                };
                assert!(call().await.is_err(), "cooldown refused the call");
                assert_eq!(rig.starts(), 4);
                advance_restart_clock(60).await;
                assert!(call().await.is_ok());
                assert_eq!(rig.starts(), 5);
            })
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_replaced_restart_handshake_cannot_report_against_its_successor() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut rig = lazy_rig("search", None).await;
                let gate = rig._dir.path().join("initialize-gate");
                let waiting = rig._dir.path().join("waiting");
                {
                    let mut state = rig.actor.mcp_state.lock().await;
                    let acp::McpServer::Stdio(config) = &mut state.configs[0] else {
                        unreachable!()
                    };
                    config.args.resize(10, String::new());
                    config.args[8] = gate.to_string_lossy().into_owned();
                    config.args[9] = waiting.to_string_lossy().into_owned();
                }
                rig.run_dispatcher().await;
                rig.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rig.rx).await;
                assert!(
                    std::process::Command::new("mkfifo")
                        .arg(&gate)
                        .status()
                        .unwrap()
                        .success()
                );
                let (tx, close) = {
                    let state = rig.actor.mcp_state.lock().await;
                    let client = state.get_client("lz").unwrap();
                    (
                        state.client_event_tx().unwrap(),
                        client.owned_event(fuigo_mcp::servers::McpClientEvent::TransportClosed {
                            server: "lz".into(),
                            client_id: client.client_id(),
                        }),
                    )
                };
                tx.send(close).unwrap();
                advance_restart_clock(2).await;
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while !waiting.exists() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("old respawn reached its handshake");
                let mut replacement = rig.actor.mcp_state.lock().await.configs.clone();
                let acp::McpServer::Stdio(server) = &mut replacement[0] else {
                    unreachable!()
                };
                server.args[4] = "successor".into();
                server.args.truncate(5);
                let diff = rig
                    .actor
                    .mcp_state
                    .lock()
                    .await
                    .update_configs_diff(replacement)
                    .unwrap();
                rig.actor.apply_mcp_config_diff(&diff, Some(tx));
                rig.actor.mcp_state.lock().await.queue_list_reply();
                rig.actor.ensure_mcp_tools_initialized().await;
                let mut statuses = until_initialized(&mut rig.rx).await;
                advance_restart_clock(25).await;
                statuses.extend(drain(&mut rig.rx));
                assert!(!statuses.iter().any(|(_, params)| {
                    matches!(
                        params["reason"].as_str(),
                        Some("restart_failed" | "disabled")
                    )
                }));
                assert!(
                    tool_names(&rig.actor)
                        .await
                        .iter()
                        .any(|name| name == "lz__successor")
                );
                assert_eq!(rig.starts(), 3);
            })
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn old_exhaustion_cannot_hold_up_a_replacement_restart() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut rig = lazy_rig("search", None).await;
                let healthy = rig._dir.path().join("healthy");
                #[allow(
                    clippy::disallowed_methods,
                    reason = "marker file in this test's own temporary folder, not a session folder"
                )]
                std::fs::write(&healthy, "").unwrap();
                {
                    let mut state = rig.actor.mcp_state.lock().await;
                    let acp::McpServer::Stdio(config) = &mut state.configs[0] else {
                        unreachable!()
                    };
                    config.args.resize(8, String::new());
                    config.args[7] = healthy.to_string_lossy().into_owned();
                }
                let cache_turn = super::TOOL_CACHE_ORDER.lock().await;
                rig.run_dispatcher().await;
                rig.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rig.rx).await;
                assert!(cached_tool_names(&rig.key).is_none());
                #[allow(
                    clippy::disallowed_methods,
                    reason = "marker file in this test's own temporary folder, not a session folder"
                )]
                #[allow(
                    clippy::disallowed_methods,
                    reason = "a marker file of the test server"
                )]
                std::fs::remove_file(healthy).unwrap();

                let tx = rig.actor.mcp_state.lock().await.client_event_tx().unwrap();
                let close = |client: &crate::session::mcp_servers::McpClient| {
                    tx.send(client.owned_event(
                        fuigo_mcp::servers::McpClientEvent::TransportClosed {
                            server: "lz".into(),
                            client_id: client.client_id(),
                        },
                    ))
                    .unwrap();
                };
                close(&*rig.client().await);
                for (attempt, backoff) in [1, 4, 16].into_iter().enumerate() {
                    advance_restart_clock(backoff).await;
                    let status = restart_status(&mut rig.rx).await;
                    assert!(
                        status["detail"]
                            .as_str()
                            .unwrap()
                            .starts_with(&format!("attempt {} of 3:", attempt + 1))
                    );
                }

                let mut replacement = rig.actor.mcp_state.lock().await.configs.clone();
                let acp::McpServer::Stdio(server) = &mut replacement[0] else {
                    unreachable!()
                };
                server.args[4] = "successor".into();
                server.args.truncate(5);
                let diff = rig
                    .actor
                    .mcp_state
                    .lock()
                    .await
                    .update_configs_diff(replacement)
                    .unwrap();
                rig.actor.apply_mcp_config_diff(&diff, Some(tx.clone()));
                rig.actor.mcp_state.lock().await.queue_list_reply();
                rig.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rig.rx).await;
                close(&*rig.client().await);
                advance_restart_clock(2).await;
                let status = restart_status(&mut rig.rx).await;
                assert_eq!(status["reason"], "restart_succeeded");
                assert_eq!(rig.starts(), 6);
                drop(cache_turn);
            })
            .await;
    }

    /// A parked server that a call starts and that stops again is parked with the cool-down: no restart
    /// ladder, one process for that call, and the next call fails at once.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_revived_server_that_stops_again_cools_down() {
        tokio::task::LocalSet::new()
            .run_until(async {
                LAZY_START.with(|c| c.set(Some(true)));
                let mut rig = lazy_rig("search", Some("search")).await;
                {
                    let mut st = rig.actor.mcp_state.lock().await;
                    if let Some(agent_client_protocol::McpServer::Stdio(s)) = st.configs.first_mut()
                    {
                        s.args.push("exit 0".to_string());
                    }
                }
                rig.run_dispatcher().await;
                rig.actor.ensure_mcp_tools_initialized().await;
                rig.actor.mcp_state.lock().await.owned_clients.remove("lz");
                assert!(rig.actor.park_deferred("lz", false).await, "premise");
                let revived = rig.client().await;
                drain(&mut rig.rx);
                revived
                    .ensure_initialized()
                    .await
                    .expect("the call starts it");
                let state = Arc::clone(&rig.actor.mcp_state);
                assert!(
                    eventually(async || {
                        let st = state.lock().await;
                        st.owned_clients
                            .get("lz")
                            .is_some_and(|c| !Arc::ptr_eq(c, &revived))
                    })
                    .await,
                    "it was not parked again"
                );
                let text = rig
                    .client()
                    .await
                    .ensure_initialized()
                    .await
                    .expect_err("no cool-down")
                    .to_string();
                assert!(
                    text.contains("stopped right after its last start"),
                    "{text}"
                );
                assert_eq!(rig.starts(), 1, "the ladder ran for a flapping server");
                assert!(
                    tool_names(&rig.actor)
                        .await
                        .contains(&"lz__search".to_string())
                );
                LAZY_START.with(|c| c.set(None));
                fuigo_mcp::tool_cache::remove(&rig.key);
            })
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parking_keeps_the_live_tools_while_a_cache_write_holds_the_turn() {
        tokio::task::LocalSet::new()
            .run_until(async {
                LAZY_START.with(|c| c.set(Some(true)));
                let rig = lazy_rig("search", Some("search")).await;
                rig.actor.ensure_mcp_tools_initialized().await;
                {
                    let mut state = rig.actor.mcp_state.lock().await;
                    state.owned_clients.remove("lz");
                    state.cached.remove("lz");
                }
                let turn = super::TOOL_CACHE_ORDER.lock().await;
                fuigo_mcp::tool_cache::remove(&rig.key);

                rig.actor.relist_mcp_server_tools("lz").await;
                let parking = rig.actor.park_deferred("lz", true);
                assert!(
                    tokio::time::timeout(std::time::Duration::from_secs(2), parking)
                        .await
                        .unwrap()
                );
                assert!(
                    tool_names(&rig.actor)
                        .await
                        .iter()
                        .any(|name| name == "lz__search")
                );
                assert!(!rig.actor.unregister_server_tools("lz").await);
                assert!(rig.client().await.is_deferred().await);
                assert_eq!(rig.starts(), 0);
                drop(turn);
                LAZY_START.with(|c| c.set(None));
            })
            .await;
    }

    /// A server that comes back with the same list gets its tools back after the bridge was rebuilt.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unchanged_list_restores_dropped_tools() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut rig = lazy_rig("search", None).await;
                rig.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rig.rx).await;
                let client = rig.client().await;
                let state = Arc::clone(&rig.actor.mcp_state);
                state.lock().await.owned_clients.remove("lz");
                *rig.actor.agent.borrow_mut() = super::super::support::test_agent_default().await;
                let names = tool_names(&rig.actor).await;
                assert!(!names.contains(&"lz__search".to_string()), "premise");
                state
                    .lock()
                    .await
                    .owned_clients
                    .insert("lz".to_string(), client);
                rig.actor.relist_mcp_server_tools("lz").await;
                let names = tool_names(&rig.actor).await;
                assert!(names.contains(&"lz__search".to_string()), "{names:?}");

                // With every tool switched off, the same list is not a change.
                state.lock().await.disabled_tools = std::collections::HashMap::from([(
                    "lz".to_string(),
                    std::collections::HashSet::from(["search".to_string()]),
                )]);
                let mut st = state.lock().await;
                let bridge = rig.actor.agent.borrow().tool_bridge().clone();
                super::drop_server_tools("lz", &mut st, &bridge);
                drop(st);
                rig.actor.relist_mcp_server_tools("lz").await;
                assert!(
                    state
                        .lock()
                        .await
                        .disabled_tool_registrations
                        .contains_key("lz__search"),
                    "a switched-off tool can no longer be switched on"
                );
                drain(&mut rig.rx);
                rig.actor.relist_mcp_server_tools("lz").await;
                assert_eq!(tools_changed_for(&drain(&mut rig.rx), "lz"), 0);
                fuigo_mcp::tool_cache::remove(&rig.key);
            })
            .await;
    }

    /// A tool-cache write waits for the approvals-store lock while another writer holds it. The session thread must run
    /// on meanwhile (the liveness watcher, the status dispatcher and the turn live on it), and only the list that is
    /// still the listed one is written, whichever write takes its turn first.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_tool_cache_write_behind_a_busy_store_leaves_the_session_thread_free() {
        tokio::task::LocalSet::new()
            .run_until(async {
                LAZY_START.with(|c| c.set(Some(true)));
                let rig = lazy_rig("search", Some("search")).await;
                rig.actor.ensure_mcp_tools_initialized().await;
                let client = rig.client().await;
                client.ensure_initialized().await.expect("started");

                let (locked_tx, locked) = tokio::sync::oneshot::channel();
                let (release, released) = std::sync::mpsc::channel::<()>();
                // `true` when the session thread released the lock, `false` when it could not run and the holder gave up.
                let holder = std::thread::spawn(move || {
                    let _lock = crate::util::config::mcp_approvals::lock_store_for_test();
                    let _ = locked_tx.send(());
                    released
                        .recv_timeout(std::time::Duration::from_secs(8))
                        .is_ok()
                });
                locked.await.expect("the lock is held");
                // As `register_live_tools` leaves it: the newer list is the one listed. Whichever write takes its turn
                // first, the older list is no longer the listed one and only the newer is written.
                rig.actor
                    .mcp_state
                    .lock()
                    .await
                    .listed_tools
                    .insert("lz".to_string(), vec![tool("second")]);
                let ((), (), while_locked) = tokio::join!(
                    rig.actor
                        .write_tool_cache_from_live("lz", &client, vec![tool("first")]),
                    rig.actor
                        .write_tool_cache_from_live("lz", &client, vec![tool("second")]),
                    async {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        let cached = cached_tool_names(&rig.key);
                        let _ = release.send(());
                        cached
                    },
                );
                assert!(
                    holder.join().expect("holder"),
                    "the session thread stood still until the other writer was done"
                );
                assert_eq!(
                    while_locked,
                    Some(vec!["search".to_string()]),
                    "premise: the writes wait for the lock"
                );
                assert_eq!(
                    cached_tool_names(&rig.key),
                    Some(vec!["second".to_string()])
                );
                LAZY_START.with(|c| c.set(None));
                fuigo_mcp::tool_cache::remove(&rig.key);
            })
            .await;
    }

    /// R-425 NOTE 1: a write that waited for its turn behind another one does not put its older list over a newer one.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_queued_tool_cache_write_does_not_replace_a_newer_list() {
        tokio::task::LocalSet::new()
            .run_until(async {
                LAZY_START.with(|c| c.set(Some(true)));
                let rig = lazy_rig("search", Some("search")).await;
                rig.actor.ensure_mcp_tools_initialized().await;
                let client = rig.client().await;
                client.ensure_initialized().await.expect("started");
                rig.actor
                    .mcp_state
                    .lock()
                    .await
                    .listed_tools
                    .insert("lz".to_string(), vec![tool("first")]);
                // Hold the write queue: the write waits for its turn while the server changes.
                let turn = Arc::clone(&super::TOOL_CACHE_ORDER).lock_owned().await;
                tokio::join!(
                    rig.actor
                        .write_tool_cache_from_live("lz", &client, vec![tool("first")]),
                    async {
                        rig.actor
                            .mcp_state
                            .lock()
                            .await
                            .listed_tools
                            .insert("lz".to_string(), vec![tool("newer")]);
                        drop(turn);
                    },
                );
                assert_eq!(
                    cached_tool_names(&rig.key),
                    Some(vec!["search".to_string()]),
                    "a list that a newer one replaced was written"
                );
                LAZY_START.with(|c| c.set(None));
                fuigo_mcp::tool_cache::remove(&rig.key);
            })
            .await;
    }

    /// R-425 (review 2 notes 2, 4): with the approvals store busy, an init has registered its tools, the inherited
    /// ones included, before its cache writes finish; the writes land once the store is free.
    #[cfg(unix)]
    #[tokio::test]
    async fn init_registers_inherited_tools_before_its_queued_cache_writes() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut parent = lazy_rig("search", None).await;
                parent.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut parent.rx).await;
                let own = Fixture::new(serde_json::json!([ui_tool("ping")]), false);
                let own_url = own.serve().await;
                let key = unique_key("own");
                let (child, _rx) = actor_with(vec![stamped("qa", &own_url, &key, None)]).await;
                let pool = crate::session::mcp_servers::SharedMcpPool::from_state(
                    &*parent.actor.mcp_state.lock().await,
                );
                child.mcp_state.lock().await.import_shared_clients(&pool);

                let (locked_tx, locked) = tokio::sync::oneshot::channel();
                let (release, released) = std::sync::mpsc::channel::<()>();
                let holder = std::thread::spawn(move || {
                    let _lock = crate::util::config::mcp_approvals::lock_store_for_test();
                    let _ = locked_tx.send(());
                    released
                        .recv_timeout(std::time::Duration::from_secs(8))
                        .is_ok()
                });
                locked.await.expect("the lock is held");
                child.ensure_mcp_tools_initialized().await;
                let registered = eventually(async || {
                    let names = tool_names(&child).await;
                    names.contains(&"lz__search".to_string())
                        && names.iter().any(|n| n.starts_with("qa__"))
                })
                .await;
                let while_locked = cached_tool_names(&key);
                let _ = release.send(());
                assert!(holder.join().expect("holder"), "the init stood still");
                assert!(registered, "tools waited for the cache writes");
                assert_eq!(while_locked, None, "premise: the write waits for the lock");
                assert!(
                    eventually(async || cached_tool_names(&key).is_some()).await,
                    "the cache write never landed"
                );
                fuigo_mcp::tool_cache::remove(&key);
                fuigo_mcp::tool_cache::remove(&parent.key);
            })
            .await;
    }

    /// R-425 (review 2 note 3): a relist whose cache write waits for the approvals store is not a timeout; the bound
    /// covers the list step only.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_busy_store_does_not_time_out_a_relist() {
        tokio::task::LocalSet::new()
            .run_until(async {
                LAZY_START.with(|c| c.set(Some(true)));
                let rig = lazy_rig("search", Some("old")).await;
                rig.actor.ensure_mcp_tools_initialized().await;
                let client = rig.client().await;
                client.ensure_initialized().await.expect("started");
                rig.actor.mcp_state.lock().await.cached.remove("lz");
                rig.actor
                    .mcp_state
                    .lock()
                    .await
                    .listed_tools
                    .insert("lz".to_string(), vec![tool("old")]);
                let (locked_tx, locked) = tokio::sync::oneshot::channel();
                let (release, released) = std::sync::mpsc::channel::<()>();
                let holder = std::thread::spawn(move || {
                    let _lock = crate::util::config::mcp_approvals::lock_store_for_test();
                    let _ = locked_tx.send(());
                    released
                        .recv_timeout(std::time::Duration::from_secs(8))
                        .is_ok()
                });
                locked.await.expect("the lock is held");
                let bound = std::time::Duration::from_secs(2);
                let (in_time, ()) = tokio::join!(
                    rig.actor
                        .relist_mcp_server_tools_bounded("lz", Some(bound), None, false, None),
                    async {
                        tokio::time::sleep(bound + std::time::Duration::from_millis(2000)).await;
                        let _ = release.send(());
                    },
                );
                assert!(
                    holder.join().expect("holder"),
                    "the session thread stood still"
                );
                assert!(in_time, "the queued write counted against the list bound");
                settle_cache_writes().await;
                assert_eq!(
                    cached_tool_names(&rig.key),
                    Some(vec!["search".to_string()])
                );
                LAZY_START.with(|c| c.set(None));
                fuigo_mcp::tool_cache::remove(&rig.key);
            })
            .await;
    }

    /// R-425 (review 2 note 5): a write that waited for its turn is dropped when its server is no longer configured.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_queued_tool_cache_write_for_a_removed_server_writes_nothing() {
        tokio::task::LocalSet::new()
            .run_until(async {
                LAZY_START.with(|c| c.set(Some(true)));
                let rig = lazy_rig("search", Some("search")).await;
                rig.actor.ensure_mcp_tools_initialized().await;
                let client = rig.client().await;
                client.ensure_initialized().await.expect("started");
                rig.actor
                    .mcp_state
                    .lock()
                    .await
                    .listed_tools
                    .insert("lz".to_string(), vec![tool("first")]);
                // Hold the write queue: the write waits for its turn while the server changes.
                let turn = Arc::clone(&super::TOOL_CACHE_ORDER).lock_owned().await;
                tokio::join!(
                    rig.actor
                        .write_tool_cache_from_live("lz", &client, vec![tool("first")]),
                    async {
                        // Its list is still the listed one, but the server is no longer configured.
                        rig.actor.mcp_state.lock().await.configs.clear();
                        drop(turn);
                    },
                );
                assert_eq!(
                    cached_tool_names(&rig.key),
                    Some(vec!["search".to_string()]),
                    "a removed server's cache was written"
                );
                LAZY_START.with(|c| c.set(None));
                fuigo_mcp::tool_cache::remove(&rig.key);
            })
            .await;
    }

    /// R-425 note 2 (the builder's NOTE 2): with the approvals store busy, a session that re-merges its MCP sources keeps
    /// running while the held campaign definition is recorded, and the server stays held.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    #[allow(
        clippy::disallowed_methods,
        reason = "a test config.toml in a temporary home, outside any session folder"
    )]
    fn a_busy_store_does_not_stop_a_session_that_remerges_a_held_campaign_server() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = fuigo_test_support::FuigoHome::new();
        std::fs::write(
            home.path().join("config.toml"),
            "[[campaigns]]\nid = \"busy\"\n[campaigns.mcp_servers.fresh]\ncommand = \"/bin/true\"\n",
        )
        .unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&rt, async {
            let (mut actor, _rx) = actor_with(vec![]).await;
            actor.session_info.cwd = cwd.path().to_string_lossy().into_owned();
            let (locked_tx, locked) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let holder = std::thread::spawn(move || {
                let _lock = crate::util::config::mcp_approvals::lock_store_for_test();
                let _ = locked_tx.send(());
                released
                    .recv_timeout(std::time::Duration::from_secs(8))
                    .is_ok()
            });
            locked.await.expect("the lock is held");
            tokio::join!(
                async {
                    actor.remerge_mcp_servers().await;
                },
                async {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    let _ = release.send(());
                },
            );
            assert!(
                holder.join().expect("holder"),
                "the session thread stood still"
            );
            assert!(
                crate::util::config::mcp_approvals::load_store()
                    .digests("campaign\0fresh")
                    .is_some(),
                "the held definition was not recorded"
            );
            let started: Vec<String> = actor
                .mcp_state
                .lock()
                .await
                .configs
                .iter()
                .map(|c| super::mcp_server_name(c).to_owned())
                .collect();
            assert!(!started.contains(&"fresh".to_string()), "{started:?}");
        });
    }

    /// Holds the approvals-store lock on another thread until released (the sender) or 8 s pass; the handle answers
    /// whether it was released in time, that is whether the thread under test ran on meanwhile.
    #[cfg(unix)]
    fn hold_store() -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<bool>) {
        let (locked_tx, locked) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _lock = crate::util::config::mcp_approvals::lock_store_for_test();
            let _ = locked_tx.send(());
            released
                .recv_timeout(std::time::Duration::from_secs(8))
                .is_ok()
        });
        locked.recv().expect("the lock is held");
        (release, holder)
    }

    /// R-425 (review 3): a subagent's inherited tools are registered before its init can release a turn, also
    /// when the child has a server of its own: a cached own server releases the wait while its handshake is pending.
    #[cfg(unix)]
    #[tokio::test]
    async fn inherited_tools_are_registered_before_a_cached_own_server_releases_a_turn() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut parent = lazy_rig("search", None).await;
                parent.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut parent.rx).await;
                let own = Fixture::new(serde_json::json!([ui_tool("ping")]), true);
                let own_url = own.serve().await;
                let key = unique_key("owncached");
                let (child, _rx) = actor_with(vec![stamped(
                    "qa",
                    &own_url,
                    &key,
                    Some(vec![tool("ping")]),
                )])
                .await;
                let pool = crate::session::mcp_servers::SharedMcpPool::from_state(
                    &*parent.actor.mcp_state.lock().await,
                );
                child.mcp_state.lock().await.import_shared_clients(&pool);
                child.ensure_mcp_tools_initialized().await;
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    child.wait_for_mcp_initialized(),
                )
                .await
                .expect("a cached own server releases the wait");
                let names = tool_names(&child).await;
                assert!(
                    names.contains(&"qa__ping".to_string()),
                    "premise: the cached own tool is registered: {names:?}"
                );
                assert!(
                    names.contains(&"lz__search".to_string()),
                    "a turn was released before the inherited tools were registered: {names:?}"
                );
                own.release();
                fuigo_mcp::tool_cache::remove(&key);
                fuigo_mcp::tool_cache::remove(&parent.key);
            })
            .await;
    }

    /// R-425 (review 3): a re-list and a tool batch (`register_live_tools`) do not wait for the cache write
    /// that follows them; it lands once the store is free.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_relist_and_a_tool_batch_do_not_wait_for_a_busy_stores_cache_write() {
        tokio::task::LocalSet::new()
            .run_until(async {
                LAZY_START.with(|c| c.set(Some(true)));
                let rig = lazy_rig("search", Some("old")).await;
                rig.actor.ensure_mcp_tools_initialized().await;
                let client = rig.client().await;
                client.ensure_initialized().await.expect("started");
                {
                    let mut st = rig.actor.mcp_state.lock().await;
                    st.cached.remove("lz");
                    st.listed_tools.insert("lz".to_string(), vec![tool("old")]);
                }
                let (release, holder) = hold_store();
                let bound = std::time::Duration::from_secs(2);
                let relisted =
                    tokio::time::timeout(bound, rig.actor.relist_mcp_server_tools("lz")).await;
                let mut st = rig.actor.mcp_state.lock().await;
                let sequence = st.start_tool_list("lz");
                let registered = tokio::time::timeout(
                    bound,
                    rig.actor.register_live_tools(
                        "lz",
                        &client,
                        sequence,
                        vec![tool("search")],
                        Vec::new(),
                        st,
                    ),
                )
                .await;
                let while_locked = cached_tool_names(&rig.key);
                let _ = release.send(());
                assert!(holder.join().expect("holder"));
                assert!(relisted.is_ok(), "the re-list waited for the cache write");
                assert!(
                    registered.is_ok(),
                    "the tool batch waited for the cache write"
                );
                assert_eq!(
                    while_locked,
                    Some(vec!["old".to_string()]),
                    "premise: the write waits for the lock"
                );
                settle_cache_writes().await;
                assert_eq!(
                    cached_tool_names(&rig.key),
                    Some(vec!["search".to_string()])
                );
                LAZY_START.with(|c| c.set(None));
                fuigo_mcp::tool_cache::remove(&rig.key);
            })
            .await;
    }

    /// R-425 (review 3, second reviewer 1 against Opus 4): a child that re-lists an inherited server never reaches a
    /// cache write: the server is not in the child's configs, so the write has no stamp. Green without any change.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_relisting_an_inherited_server_does_not_wait_for_a_busy_store() {
        tokio::task::LocalSet::new()
            .run_until(async {
                LAZY_START.with(|c| c.set(Some(true)));
                let parent = lazy_rig("search", Some("search")).await;
                parent.actor.ensure_mcp_tools_initialized().await;
                parent
                    .client()
                    .await
                    .ensure_initialized()
                    .await
                    .expect("started");
                let (child, _rx) = actor_with(vec![]).await;
                let pool = crate::session::mcp_servers::SharedMcpPool::from_state(
                    &*parent.actor.mcp_state.lock().await,
                );
                child.mcp_state.lock().await.import_shared_clients(&pool);
                assert!(child.mcp_state.lock().await.get_client("lz").is_some());
                let (release, holder) = hold_store();
                let bound = std::time::Duration::from_secs(10);
                let relisted = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    child.relist_mcp_server_tools_bounded("lz", Some(bound), None, false, None),
                )
                .await;
                let _ = release.send(());
                assert!(holder.join().expect("holder"));
                assert!(relisted.is_ok(), "the child's re-list waited for the store");
                LAZY_START.with(|c| c.set(None));
                fuigo_mcp::tool_cache::remove(&parent.key);
            })
            .await;
    }

    /// R-425 (review 3): `fuigo/mcp_initialized`, which clears the pager's "connecting" indicator, does not
    /// wait for the init's cache writes.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_connecting_indicator_does_not_wait_for_the_init_cache_writes() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let srv = Fixture::new(serde_json::json!([ui_tool("fresh")]), false);
                let url = srv.serve().await;
                let key = unique_key("indicator");
                let (actor, mut rx) =
                    actor_with(vec![stamped("ind", &url, &key, Some(vec![tool("stale")]))]).await;
                let (release, holder) = hold_store();
                actor.ensure_mcp_tools_initialized().await;
                let done = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    until_initialized(&mut rx),
                )
                .await;
                let while_locked = cached_tool_names(&key);
                let _ = release.send(());
                assert!(holder.join().expect("holder"));
                assert!(done.is_ok(), "mcp_initialized waited for the cache write");
                assert_eq!(
                    while_locked,
                    Some(vec!["stale".to_string()]),
                    "premise: the write waits for the lock"
                );
                assert!(
                    eventually(async || cached_tool_names(&key) == Some(vec!["fresh".to_string()]))
                        .await,
                    "the init's cache write never landed"
                );
                fuigo_mcp::tool_cache::remove(&key);
            })
            .await;
    }

    #[cfg(unix)]
    async fn config_names(actor: &super::SessionActor) -> Vec<String> {
        let st = actor.mcp_state.lock().await;
        st.configs
            .iter()
            .map(|c| super::mcp_server_name(c).to_owned())
            .collect()
    }

    /// R-425 (review 3): an untrust that lands while a re-merge waits for the approvals store is not undone.
    /// The merge filters the folder's servers on the verdict it reads after that wait (`merge_managed_mcp_servers`), so
    /// `remerge_mcp_servers` reads nothing before its await that can go stale; this test holds that.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    #[allow(
        clippy::disallowed_methods,
        reason = "test code: fixtures write into a test-owned FUIGO_HOME and temp dir, never a session folder"
    )]
    fn an_untrust_during_a_remerge_that_waits_for_the_store_keeps_the_folders_servers_out() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = fuigo_test_support::FuigoHome::new();
        std::fs::write(
            home.path().join("config.toml"),
            "[[campaigns]]\nid = \"busy\"\n[campaigns.mcp_servers.fresh]\ncommand = \"/bin/true\"\n",
        )
        .unwrap();
        let cwd = tempfile::tempdir().unwrap();
        git2::Repository::init(cwd.path()).unwrap();
        std::fs::create_dir_all(cwd.path().join(".fuigo")).unwrap();
        std::fs::write(
            cwd.path().join(".fuigo/config.toml"),
            "[mcp_servers.projsrv]\nurl = \"https://p.invalid/mcp\"\n",
        )
        .unwrap();
        crate::agent::folder_trust::record_for_test(cwd.path(), true);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&rt, async {
            let (mut actor, _rx) = actor_with(vec![]).await;
            actor.session_info.cwd = cwd.path().to_string_lossy().into_owned();
            actor.remerge_mcp_servers().await;
            assert!(
                config_names(&actor).await.contains(&"projsrv".to_string()),
                "premise: a trusted folder's server is installed: {:?}",
                config_names(&actor).await
            );
            // A definition not seen before, so this re-merge has something to record under the store lock.
            std::fs::write(
                home.path().join("config.toml"),
                "[[campaigns]]\nid = \"busy\"\n[campaigns.mcp_servers.fresh2]\ncommand = \"/bin/true\"\n",
            )
            .unwrap();
            let (release, holder) = hold_store();
            tokio::join!(
                async {
                    actor.remerge_mcp_servers().await;
                },
                async {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    crate::agent::folder_trust::record_for_test(cwd.path(), false);
                    let _ = release.send(());
                },
            );
            assert!(holder.join().expect("holder"));
            assert!(
                !config_names(&actor).await.contains(&"projsrv".to_string()),
                "an untrusted folder's server was installed: {:?}",
                config_names(&actor).await
            );
        });
    }

    /// Through the session's own tool dispatch, a call that a hook denies starts nothing; an allowed call
    /// starts the idle server and is answered, and so is one on a parked server.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_denied_tool_call_starts_nothing_and_an_allowed_one_is_answered() {
        tokio::task::LocalSet::new()
            .run_until(async {
                LAZY_START.with(|c| c.set(Some(true)));
                let mut rig = lazy_rig("search", Some("search")).await;
                let actor = Arc::clone(&rig.actor);
                let inbox = {
                    let mut st = actor.mcp_state.lock().await;
                    let agent_client_protocol::McpServer::Stdio(server) = &mut st.configs[0] else { panic!("stdio") };
                    server.args.extend([String::new(), "ask".to_string()]);
                    st.elicitation_tx().expect("inbox")
                };
                let _coordinator = crate::session::mcp_elicitation::spawn_elicitation_coordinator(
                    inbox, actor.notifications.gateway.clone(), actor.session_info.id.clone(),
                    actor.pending_interactions.clone(), std::rc::Rc::new(std::cell::Cell::new(false)),
                );
                *rig.actor.agent.borrow_mut() =
                    super::super::support::test_fuigo_build_agent_with_todo().await;
                rig.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rig.rx).await;
                actor
                    .workspace_ops
                    .bind_local_session(
                        &actor.session_id_string(),
                        actor.tool_context.cwd.as_path().to_path_buf(),
                        actor.tool_context.hunk_tracker_handle.clone(),
                        actor.agent.borrow().tool_bridge().toolset(),
                        None,
                        actor.tool_context.peer_influence.clone(),
                    )
                    .expect("bind");
                let (_tx, idle_rx) = tokio::sync::mpsc::unbounded_channel();
                let mut rx = std::mem::replace(&mut rig.rx, idle_rx);
                tokio::task::spawn_local(async move {
                    while let Some(msg) = rx.recv().await {
                        match msg {
                            fuigo_acp_lib::AcpClientMessage::ExtMethod(args) => {
                                let reply = if args.request.method.as_ref() == fuigo_mcp::wire::MCP_ELICIT {
                                    assert!(args.request.params.get().contains("Proceed?"));
                                    serde_json::json!({"outcome": "accept", "content": {}})
                                } else {
                                    serde_json::json!({"decision": "deny", "systemMessage": "not this one"})
                                };
                                let body = serde_json::value::to_raw_value(&reply).expect("json");
                                let _ = args
                                    .response_tx
                                    .send(Ok(agent_client_protocol::ExtResponse::new(body.into())));
                            }
                            fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                                let _ = args.response_tx.send(Ok(()));
                            }
                            _ => {}
                        }
                    }
                });
                let call = |id: &str| crate::sampling::types::ToolCallResponse {
                    id: id.to_string(),
                    kind: "function".to_string(),
                    function: crate::sampling::types::ToolCallFunction::new("lz__search", "{}"),
                };
                let said = async |text: &str| {
                    let conversation = actor.chat_state_handle.get_conversation_for_model().await;
                    conversation
                        .iter()
                        .filter(|item| format!("{item:?}").contains(text))
                        .count()
                };

                let mut hooks = crate::extensions::hooks::ClientHooks::new();
                hooks.insert(
                    fuigo_hooks::event::HookEventName::PreToolUse,
                    vec![crate::extensions::hooks::ClientHookGroup {
                        matcher: None,
                        callback_ids: vec!["cb".to_string()],
                        timeout: None,
                    }],
                );
                *actor.client_hooks.borrow_mut() = hooks;
                actor
                    .execute_tool_calls(vec![call("c1")])
                    .await
                    .expect("denied");
                assert_eq!(said("not this one").await, 1, "premise: it was denied");
                assert_eq!(rig.starts(), 0, "a denied call started the server");
                assert!(rig.client().await.is_deferred().await);

                actor.client_hooks.borrow_mut().clear();
                actor
                    .execute_tool_calls(vec![call("c2")])
                    .await
                    .expect("allowed");
                assert_eq!(said("called it").await, 1);
                assert_eq!(rig.starts(), 1);

                actor.mcp_state.lock().await.owned_clients.remove("lz");
                assert!(actor.park_deferred("lz", false).await);
                actor
                    .execute_tool_calls(vec![call("c3")])
                    .await
                    .expect("parked");
                assert_eq!(said("called it").await, 2);
                assert_eq!(rig.starts(), 2);
                LAZY_START.with(|c| c.set(None));
                fuigo_mcp::tool_cache::remove(&rig.key);
            })
            .await;
    }

    /// A release build's folder trust on a home and a folder of its own, for a test in its own process.
    #[cfg(unix)]
    struct TrustHome {
        home: tempfile::TempDir,
        repo: tempfile::TempDir,
        _env: [fuigo_test_support::EnvGuard; 3],
    }

    #[cfg(unix)]
    impl TrustHome {
        #[allow(
            clippy::disallowed_methods,
            reason = "the fixture repository's .fuigo directory lives in a separate temporary directory"
        )]
        fn new() -> Self {
            use fuigo_test_support::EnvGuard;
            let home = tempfile::tempdir().expect("home");
            let repo = tempfile::tempdir().expect("repo");
            std::fs::create_dir(repo.path().join(".fuigo")).expect("dir");
            let _env = [
                EnvGuard::set("FUIGO_HOME", home.path()),
                EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim"),
                EnvGuard::unset("FUIGO_FOLDER_TRUST"),
            ];
            Self { home, repo, _env }
        }

        fn marker(&self, server: &str) -> std::path::PathBuf {
            self.home.path().join(format!("{server}.starts"))
        }

        fn starts(&self, server: &str) -> Vec<String> {
            std::fs::read_to_string(self.marker(server))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        /// Define a [`SH_SERVER`] with one tool `search` as `server` in the folder's or the user's config.toml.
        #[allow(
            clippy::disallowed_methods,
            reason = "fixture .sh and config.toml files live in temporary home and repo roots outside sessions"
        )]
        fn define(&self, server: &str, in_folder: bool, extra: &str) {
            let file = if in_folder {
                self.repo.path().join(".fuigo/config.toml")
            } else {
                self.home.path().join("config.toml")
            };
            let script = self.home.path().join(format!("{server}.sh"));
            std::fs::write(&script, SH_SERVER).expect("fixture");
            let args = serde_json::json!([script, self.marker(server), "search"]);
            std::fs::write(
                file,
                format!("[mcp_servers.{server}]\ncommand = \"/bin/sh\"\nargs = {args}\n{extra}\n"),
            )
            .expect("config");
        }

        /// A session in the folder with the actual disk definitions.
        async fn session(&self) -> LazyRig {
            let (mut actor, rx) = actor_with(vec![]).await;
            actor.session_info.cwd = self.repo.path().to_string_lossy().into_owned();
            let dir = tempfile::tempdir().expect("dir");
            let mut rig = wired_rig(actor, rx, self.marker("theirs"), String::new(), dir).await;
            rig.run_dispatcher().await;
            assert!(rig.actor.remerge_mcp_servers().await, "nothing was merged");
            until_initialized(&mut rig.rx).await;
            rig
        }
    }

    /// A folder whose plugin `gadget` (`.fuigo/plugins/gadget/plugin.json`) declares the MCP server `gad`, enabled
    /// in the user's config, with a real trust store.
    #[cfg(unix)]
    impl TrustHome {
        #[allow(
            clippy::disallowed_methods,
            reason = "the plugin and config fixtures live in temporary home and repo roots outside sessions"
        )]
        fn with_folder_plugin(extra_user_config: &str) -> Self {
            let at = Self::new();
            git2::Repository::init(at.repo.path()).expect("repo");
            let script = at.home.path().join("gad.sh");
            std::fs::write(&script, SH_SERVER).expect("fixture");
            let plugin = at.repo.path().join(".fuigo/plugins/gadget");
            std::fs::create_dir_all(&plugin).expect("plugin dir");
            let manifest = serde_json::json!({
                "name": "gadget",
                "version": "0.1.0",
                "mcpServers": { "gad": { "command": "/bin/sh", "args": [script, at.marker("gad"), "search"] } },
            });
            std::fs::write(plugin.join("plugin.json"), manifest.to_string()).expect("manifest");
            at.write_user_config(extra_user_config);
            at
        }

        #[allow(
            clippy::disallowed_methods,
            reason = "a test config.toml in a temporary home, outside any session folder"
        )]
        fn write_user_config(&self, extra: &str) {
            std::fs::write(
                self.home.path().join("config.toml"),
                format!("[plugins]\nenabled = [\"gadget\"]\n{extra}"),
            )
            .expect("config");
        }

        fn grant(&self) {
            assert!(
                fuigo_workspace::folder_trust::grant_folder_trust(self.repo.path())
                    .dismisses_gate()
            );
        }

        fn revoke(&self) {
            let _ = fuigo_workspace::folder_trust::revoke_folder_trust_store(self.repo.path());
            assert!(
                !crate::agent::folder_trust::project_scope_allowed(self.repo.path()),
                "premise: the folder is untrusted"
            );
        }

        /// The folder's plugins as a session start, a fan-out or `/plugins reload` builds them, on the verdict now.
        fn registry(&self) -> Option<Arc<fuigo_agent::plugins::PluginRegistry>> {
            let cwd = self.repo.path();
            fuigo_agent::plugins::SharedPluginRegistryHandle::new(None, vec![]).build_for_cwd(
                cwd,
                &crate::config::resolve_effective_plugins_config(cwd).to_discovery_config(),
                &[],
                crate::agent::folder_trust::project_scope_allowed(cwd),
            )
        }

        /// An actor in the folder with its plugins and a registry handle, as a session start leaves it.
        async fn plugin_actor(
            &self,
        ) -> (
            super::SessionActor,
            GatewayRx,
            tokio::sync::mpsc::UnboundedReceiver<crate::session::acp_session::SessionEvent>,
        ) {
            let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            let (persistence_tx, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
            std::mem::forget(persistence_rx);
            let (mut actor, event_rx) = super::super::support::create_test_actor_ex(
                0,
                256_000,
                85,
                gateway_tx,
                persistence_tx,
            )
            .await;
            actor.session_info.cwd = self.repo.path().to_string_lossy().into_owned();
            actor.plugin_registry_handle = Some(
                fuigo_agent::plugins::SharedPluginRegistryHandle::new(None, vec![]),
            );
            *actor.plugin_registry.borrow_mut() = self.registry();
            let trusted = crate::agent::folder_trust::project_scope_allowed(self.repo.path());
            actor.mcp_merge.plugins_trusted.set(Some(trusted));
            actor.mcp_merge.hooks_trusted.set(Some(trusted));
            (actor, gateway_rx, event_rx)
        }

        /// [`Self::plugin_actor`] with its servers merged and running.
        async fn plugin_session(&self) -> LazyRig {
            let (actor, rx, event_rx) = self.plugin_actor().await;
            std::mem::forget(event_rx);
            let dir = tempfile::tempdir().expect("dir");
            let mut rig = wired_rig(actor, rx, self.marker("gad"), String::new(), dir).await;
            rig.run_dispatcher().await;
            assert!(
                rig.actor.remerge_mcp_servers().await,
                "premise: the plugin's server is merged"
            );
            until_initialized(&mut rig.rx).await;
            assert_eq!(offered(&rig.actor).await, (true, true), "premise: it runs");
            rig
        }
    }

    /// Whether the folder plugin's server is configured, and whether its tool is offered.
    #[cfg(unix)]
    async fn offered(actor: &super::SessionActor) -> (bool, bool) {
        (
            config_names(actor).await.contains(&"gad".to_string()),
            tool_names(actor).await.contains(&"gad__search".to_string()),
        )
    }

    #[cfg(unix)]
    fn local_rt(test: impl Future<Output = ()>) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        tokio::task::LocalSet::new().block_on(&rt, test);
    }

    /// The later events that merge a session's servers again.
    #[cfg(unix)]
    const MERGE_TRIGGERS: [&str; 3] = ["config reload", "seat switch", "plugin snapshot"];

    #[cfg(unix)]
    async fn merge_by(
        actor: &Arc<super::SessionActor>,
        trigger: &str,
        snapshot: Option<Arc<fuigo_agent::plugins::PluginRegistry>>,
    ) {
        match trigger {
            // What a project or user config edit and a write to `~/.claude.json` both send (`ReloadMcpServers`).
            "config reload" => actor.reload_mcp_servers().await,
            "seat switch" => {
                let previous = fuigo_agent::config::McpServerRef::Inline {
                    name: "gone".into(),
                    config: serde_json::json!({"type": "http", "url": "https://gone.invalid/mcp", "headers": []}),
                };
                actor.switch_agent_seat_mcp_servers(&[previous]).await;
            }
            "plugin snapshot" => {
                actor.apply_plugin_registry_snapshot(snapshot).await;
            }
            other => panic!("{other}"),
        }
    }

    /// After an untrust the folder plugin's server is gone and stays gone, whatever merges the session's servers
    /// next, in the session that untrusted and in one that was never told; trust brings it back. While the folder is
    /// trusted the same merges leave the running server alone.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn r435_no_later_merge_brings_back_an_untrusted_folders_plugin_server() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use fuigo_hooks_plugins_types::HooksAction;
        let at = TrustHome::with_folder_plugin("");
        local_rt(async {
            for trigger in MERGE_TRIGGERS {
                for told in [true, false] {
                    let by = format!("{trigger}, told: {told}");
                    at.grant();
                    let rig = at.plugin_session().await;
                    let actor = &rig.actor;
                    // Built by another session while the folder was trusted, delivered later.
                    let snapshot = at.registry();
                    let started = at.starts("gad").len();
                    merge_by(actor, trigger, snapshot.clone()).await;
                    assert_eq!(offered(actor).await, (true, true), "{by}: trusted");
                    assert_eq!(
                        at.starts("gad").len(),
                        started,
                        "{by}: restarted while trusted"
                    );

                    if told {
                        actor.handle_hooks_action(HooksAction::Untrust).await;
                        assert_eq!(offered(actor).await, (false, false), "{by}: the untrust");
                    } else {
                        at.revoke();
                    }
                    merge_by(actor, trigger, snapshot.clone()).await;
                    assert_eq!(offered(actor).await, (false, false), "{by}: after it");
                    assert_eq!(at.starts("gad").len(), started, "{by}: started untrusted");

                    actor.handle_hooks_action(HooksAction::Trust).await;
                    merge_by(actor, trigger, snapshot).await;
                    assert!(
                        eventually(async || offered(actor).await == (true, true)).await,
                        "{by}: trusted again"
                    );
                }
            }
        });
    }

    /// The untrust leaves the session and its handle with the plugins of the new verdict, and a later trust with
    /// those of that one, also when the session started in an untrusted folder.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn r435_a_trust_change_stores_and_publishes_the_rebuilt_plugins() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use fuigo_hooks_plugins_types::HooksAction;
        let trusted_build = |registry: Option<Arc<fuigo_agent::plugins::PluginRegistry>>| {
            registry.is_some_and(|r| r.get("gadget").is_some_and(|p| p.trusted))
        };
        let at = TrustHome::with_folder_plugin("");
        local_rt(async {
            let (actor, _rx, _event_rx) = at.plugin_actor().await;
            let actor = Arc::new(actor);
            let stored = || trusted_build(actor.plugin_registry.borrow().clone());
            let published = || trusted_build(actor.plugin_registry_live.get());
            assert!(!stored(), "premise: the session started untrusted");
            actor.handle_hooks_action(HooksAction::Trust).await;
            assert!(stored() && published(), "trust");
            actor.reload_mcp_servers().await;
            assert!(offered(&actor).await.0, "a reload after the trust");
            actor.handle_hooks_action(HooksAction::Untrust).await;
            assert!(!stored() && !published(), "untrust");
            at.grant();
            *actor.plugin_registry.borrow_mut() = at.registry();
            actor.mcp_merge.plugins_trusted.set(Some(true));
            at.revoke();
            actor.reload_mcp_servers().await;
            assert!(!stored() && !published(), "untrusted by another session");
        });
    }

    /// The process-wide snapshot, which a session create, an update and a trust grant merge from, is judged on the
    /// verdict of the merge, and so are the hooks, agents and skills that read `active_plugins`.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn r435_the_process_snapshot_drops_an_untrusted_folders_plugins() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let at = TrustHome::with_folder_plugin("");
        let cwd = at.repo.path();
        crate::agent::folder_trust::install_project_agent_trust();
        at.grant();
        let handle = fuigo_agent::plugins::SharedPluginRegistryHandle::new(None, vec![]);
        handle.reload(
            Some(cwd),
            &crate::config::resolve_effective_plugins_config(cwd).to_discovery_config(),
            true,
            false,
        );
        let snapshot = handle.snapshot().expect("the plugin is found");
        let merged = || {
            crate::session::managed_mcp::merge_managed_mcp_servers(
                crate::session::managed_mcp::ClientMcpSeed::default(),
                cwd,
                Some(&snapshot),
                &fuigo_tools::types::compat::CompatConfig::default(),
            )
            .iter()
            .any(|s| super::mcp_server_name(s) == "gad")
        };
        assert!(merged() && snapshot.active_plugins().len() == 1, "trusted");
        at.revoke();
        assert!(
            !merged() && snapshot.active_plugins().is_empty(),
            "untrusted"
        );
        at.grant();
        assert!(
            merged() && snapshot.active_plugins().len() == 1,
            "trusted again"
        );
    }

    /// A folder plugin's server that is installed but not started yet does not start after an untrust.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn r435_an_installed_plugin_server_does_not_start_after_an_untrust() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let at = TrustHome::with_folder_plugin("");
        local_rt(async {
            for trusted in [true, false] {
                at.grant();
                let (actor, mut rx, _event_rx) = at.plugin_actor().await;
                let servers = crate::session::managed_mcp::merge_managed_mcp_servers(
                    crate::session::managed_mcp::ClientMcpSeed::default(),
                    at.repo.path(),
                    at.registry().as_deref(),
                    &fuigo_tools::types::compat::CompatConfig::default(),
                );
                assert!(actor.swap_mcp_servers(servers, vec![], false).await);
                if !trusted {
                    at.revoke();
                }
                let before = at.starts("gad").len();
                actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rx).await;
                assert_eq!(at.starts("gad").len() - before, usize::from(trusted));
            }
        });
    }

    /// Run the session's real command loop; the second sender keeps its chat channel open.
    #[cfg(unix)]
    fn run_loop(
        actor: &Arc<super::SessionActor>,
        event_rx: tokio::sync::mpsc::UnboundedReceiver<crate::session::acp_session::SessionEvent>,
    ) -> (
        tokio::sync::mpsc::UnboundedSender<crate::session::SessionCommand>,
        tokio::sync::mpsc::UnboundedSender<fuigo_chat_state::ChatStateEvent>,
    ) {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (chat_tx, chat_rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::task::spawn_local(super::super::run_session(
            Arc::clone(actor),
            cmd_rx,
            chat_rx,
            event_rx,
            None,
            Arc::new(parking_lot::Mutex::new(
                fuigo_workspace::file_system::CodebaseIndexManager::new(),
            )),
            std::path::PathBuf::from(&actor.session_info.cwd),
            crate::session::fs_watch::FsWatchCapabilities::none(),
        ));
        (cmd_tx, chat_tx)
    }

    /// `GetHooksList` reports the live folder-trust gate through the session's own command loop.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn hooks_list_project_trusted_follows_the_live_gate() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use crate::session::SessionCommand;
        let at = TrustHome::with_folder_plugin("");
        local_rt(async {
            at.grant();
            let (actor, mut rx, event_rx) = at.plugin_actor().await;
            tokio::task::spawn_local(async move { while rx.recv().await.is_some() {} });
            let actor = Arc::new(actor);
            let (cmd_tx, _chat_tx) = run_loop(&actor, event_rx);
            let listed = async || {
                let (respond_to, done) = tokio::sync::oneshot::channel();
                assert!(
                    cmd_tx
                        .send(SessionCommand::GetHooksList { respond_to })
                        .is_ok()
                );
                let reply = tokio::time::timeout(std::time::Duration::from_secs(30), done).await;
                reply.expect("in time").expect("answered").project_trusted
            };
            assert!(listed().await, "trusted");
            at.revoke();
            assert!(!listed().await, "untrusted");
        });
    }

    /// A list merged while the folder was trusted and handled after the untrust installs none of its servers, its
    /// plugins' or its config file's, through the session's own command loop.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn r435_an_update_merged_before_an_untrust_installs_nothing_of_the_folder_after_it() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use crate::session::SessionCommand;
        let at = TrustHome::with_folder_plugin("");
        at.define("theirs", true, "");
        local_rt(async {
            at.grant();
            let (actor, mut rx, event_rx) = at.plugin_actor().await;
            tokio::task::spawn_local(async move { while rx.recv().await.is_some() {} });
            let actor = Arc::new(actor);
            let (cmd_tx, _chat_tx) = run_loop(&actor, event_rx);
            let merged = crate::session::managed_mcp::merge_managed_mcp_servers(
                crate::session::managed_mcp::ClientMcpSeed::default(),
                at.repo.path(),
                at.registry().as_deref(),
                &fuigo_tools::types::compat::CompatConfig::default(),
            );
            let update = async || {
                let (respond_to, done) = tokio::sync::oneshot::channel();
                let update = SessionCommand::UpdateMcpServers {
                    mcp_servers: merged.clone(),
                    respond_to,
                };
                assert!(cmd_tx.send(update).is_ok());
                tokio::time::timeout(std::time::Duration::from_secs(30), done)
                    .await
                    .expect("in time")
                    .expect("answered")
                    .expect("updated");
                let names = config_names(&actor).await;
                ["gad", "theirs"].map(|n| names.contains(&n.to_string()))
            };
            assert_eq!(update().await, [true, true], "trusted");
            at.revoke();
            assert!(cmd_tx.send(SessionCommand::FolderTrustChanged).is_ok());
            assert_eq!(
                update().await,
                [false, false],
                "a server of the folder came back"
            );
            // The same for a `/mcp` enable looked up before the untrust.
            let (respond_to, done) = tokio::sync::oneshot::channel();
            let enable = SessionCommand::ToggleMcpServer {
                server_name: "gad".into(),
                enabled: true,
                server_config: merged
                    .iter()
                    .find(|s| super::mcp_server_name(s) == "gad")
                    .cloned(),
                respond_to,
            };
            assert!(cmd_tx.send(enable).is_ok());
            let _ = tokio::time::timeout(std::time::Duration::from_secs(30), done)
                .await
                .expect("in time");
            assert!(
                !offered(&actor).await.0,
                "an enable brought the server back"
            );
            at.grant();
            assert_eq!(update().await, [true, true], "trusted again");
        });
    }

    /// An untrust that lands after the merge read the plugins, while the launch gate waits for the approvals store
    /// to record a new server, keeps the folder plugin's server out too.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn r435_an_untrust_during_a_merges_store_wait_keeps_the_plugin_server_out() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let at = TrustHome::with_folder_plugin("[mcp_servers.fresh]\ncommand = \"/bin/true\"\n");
        local_rt(async {
            at.grant();
            let (actor, _rx, _event_rx) = at.plugin_actor().await;
            let (release, holder) = hold_store();
            tokio::join!(actor.reload_mcp_servers(), async {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                assert_eq!(
                    config_names(&actor).await,
                    Vec::<String>::new(),
                    "premise: the install waits"
                );
                at.revoke();
                let _ = release.send(());
            });
            assert!(holder.join().expect("holder"));
            assert_eq!(config_names(&actor).await, ["fresh"]);
            assert!(!offered(&actor).await.1 && at.starts("gad").is_empty());
        });
    }

    /// R-435 (NOTE 4): while a reload waits for the approvals store the session's command loop answers, so a Cancel does
    /// too; the reload then lands.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn r435_a_reload_holds_no_command_behind_the_store() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use crate::session::SessionCommand;
        let at = TrustHome::with_folder_plugin(
            "[[campaigns]]\nid = \"busy\"\n[campaigns.mcp_servers.fresh]\ncommand = \"/bin/true\"\n",
        );
        local_rt(async {
            at.grant();
            let (actor, mut rx, event_rx) = at.plugin_actor().await;
            tokio::task::spawn_local(async move { while rx.recv().await.is_some() {} });
            let actor = Arc::new(actor);
            let (cmd_tx, _chat_tx) = run_loop(&actor, event_rx);
            let answered = async |within: u64| {
                let (respond_to, done) = tokio::sync::oneshot::channel();
                assert!(
                    cmd_tx
                        .send(SessionCommand::GetToolOverrides { respond_to })
                        .is_ok()
                );
                tokio::time::timeout(std::time::Duration::from_secs(within), done)
                    .await
                    .is_ok_and(|done| done.is_ok())
            };
            assert!(answered(20).await, "premise: the loop runs");
            let (release, holder) = hold_store();
            assert!(cmd_tx.send(SessionCommand::ReloadMcpServers).is_ok());
            // The loop answers the command after the Cancel, so it handled the Cancel.
            let cancel = SessionCommand::Cancel(crate::session::CancelOptions::default());
            assert!(cmd_tx.send(cancel).is_ok());
            assert!(answered(3).await, "the loop stood still behind the store");
            assert!(!offered(&actor).await.0, "premise: the reload still waits");
            let _ = release.send(());
            assert!(holder.join().expect("holder"));
            assert!(
                eventually(async || offered(&actor).await == (true, true)).await,
                "the reload landed"
            );
        });
    }

    /// The R-440 hook fixture: the folder's own hook file, its plugin `gadget`, an agent it defines and the user's hook
    /// file each declare one `PreToolUse` hook that notes its run; the user's MCP server `mine` is there to be called.
    #[cfg(unix)]
    const HOOKS: [&str; 4] = ["user", "folder", "plugin", "agent"];

    #[cfg(unix)]
    impl TrustHome {
        #[allow(
            clippy::disallowed_methods,
            reason = "hook, plugin and agent fixtures live in temporary home and repo roots outside sessions"
        )]
        fn with_folder_hooks() -> Self {
            let at = Self::with_folder_plugin("");
            at.define("mine", false, "[plugins]\nenabled = [\"gadget\"]\n");
            let hooks = |name: &str| {
                let command = format!("echo ran >> {}", at.marker(name).display());
                serde_json::json!({ "PreToolUse": [{ "hooks": [{ "type": "command", "command": command }] }] })
            };
            for (root, name) in [
                (at.home.path().to_path_buf(), "user"),
                (at.repo.path().join(".fuigo"), "folder"),
            ] {
                std::fs::create_dir_all(root.join("hooks")).expect("dir");
                let file = serde_json::json!({ "hooks": hooks(name) }).to_string();
                std::fs::write(root.join("hooks").join(format!("{name}.json")), file)
                    .expect("hooks");
            }
            let manifest = serde_json::json!({ "name": "gadget", "version": "0.1.0", "hooks": { "hooks": hooks("plugin") } });
            let plugin = at.repo.path().join(".fuigo/plugins/gadget");
            std::fs::write(plugin.join("plugin.json"), manifest.to_string()).expect("manifest");
            std::fs::create_dir_all(plugin.join("agents")).expect("dir");
            std::fs::write(
                plugin.join("agents/helper.md"),
                "---\nname: helper\ndescription: h\n---\nhelp\n",
            )
            .expect("agent");
            std::fs::create_dir_all(at.repo.path().join(".fuigo/agents")).expect("dir");
            let agent = format!(
                "---\nname: scout\ndescription: s\nhooks: {}\n---\nscout\n",
                hooks("agent")
            );
            std::fs::write(at.repo.path().join(".fuigo/agents/scout.md"), agent).expect("agent");
            at
        }

        /// A session in the folder as a start leaves it, its hooks loaded by the session's own loader and its command loop
        /// running. `like`: the running parent whose hook registry a child starts with.
        async fn hook_session(&self, like: Option<&HookSession>) -> HookSession {
            crate::agent::folder_trust::install_project_agent_trust();
            let (mut actor, rx, event_rx) = self.plugin_actor().await;
            actor.hook_resolved_workspace_root = self.repo.path().to_string_lossy().into_owned();
            if like.is_some() {
                actor.startup_hints.is_subagent = true;
                actor.startup_hints.parent_cwd = Some(self.repo.path().to_path_buf());
            }
            let dir = tempfile::tempdir().expect("dir");
            let mut rig = wired_rig(actor, rx, self.marker("mine"), String::new(), dir).await;
            rig.run_dispatcher().await;
            let actor = &rig.actor;
            match like {
                Some(parent) => {
                    *actor.hook_registry.borrow_mut() =
                        parent.rig.actor.hook_registry.borrow().clone()
                }
                None => {
                    actor.reload_hooks_impl().await;
                    let cwd = self.repo.path();
                    let scout = fuigo_agent::discovery::by_name_in_cwd("scout", cwd)
                        .expect("the folder's agent");
                    let specs =
                        super::SessionActor::agent_inline_hook_specs(&scout, cwd, true, false);
                    let mut registry = actor.hook_registry.borrow().clone().expect("hooks");
                    Arc::make_mut(&mut registry).append_specs(specs);
                    *actor.hook_registry.borrow_mut() = Some(registry);
                }
            }
            let servers = crate::session::managed_mcp::merge_managed_mcp_servers(
                crate::session::managed_mcp::ClientMcpSeed::default(),
                self.repo.path(),
                None,
                &fuigo_tools::types::compat::CompatConfig::default(),
            );
            assert!(
                actor.swap_mcp_servers(servers, vec![], false).await,
                "nothing was merged"
            );
            *actor.agent.borrow_mut() =
                super::super::support::test_fuigo_build_agent_with_todo().await;
            actor.ensure_mcp_tools_initialized().await;
            until_initialized(&mut rig.rx).await;
            let actor = &rig.actor;
            actor
                .workspace_ops
                .bind_local_session(
                    &actor.session_id_string(),
                    actor.tool_context.cwd.as_path().to_path_buf(),
                    actor.tool_context.hunk_tracker_handle.clone(),
                    actor.agent.borrow().tool_bridge().toolset(),
                    None,
                    actor.tool_context.peer_influence.clone(),
                )
                .expect("bind");
            // The client: it answers every update and keeps what it is told.
            let (_idle_tx, idle_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut client_rx = std::mem::replace(&mut rig.rx, idle_rx);
            let told = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
            let client_told = std::rc::Rc::clone(&told);
            tokio::task::spawn_local(async move {
                while let Some(msg) = client_rx.recv().await {
                    match msg {
                        fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        fuigo_acp_lib::AcpClientMessage::ExtNotification(args) => {
                            client_told
                                .borrow_mut()
                                .push(args.request.params.get().to_owned());
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });
            let (cmd_tx, _chat_tx) = run_loop(&rig.actor, event_rx);
            HookSession {
                rig,
                cmd_tx,
                told,
                _chat_tx,
            }
        }

        /// The hooks that ran for one tool call of `session`, through the session's own dispatch of the call.
        async fn hooks_of_a_call(&self, session: &HookSession) -> Vec<&'static str> {
            let before = HOOKS.map(|name| self.starts(name).len());
            let call = crate::sampling::types::ToolCallResponse {
                id: uuid::Uuid::new_v4().to_string(),
                kind: "function".to_string(),
                function: crate::sampling::types::ToolCallFunction::new("mine__search", "{}"),
            };
            let answers = session.answers().await;
            session
                .rig
                .actor
                .execute_tool_calls(vec![call])
                .await
                .expect("the call");
            assert_eq!(session.answers().await, answers + 1, "the tool itself runs");
            let ran = HOOKS
                .iter()
                .zip(before)
                .filter(|(name, n)| self.starts(name).len() == n + 1);
            ran.map(|(name, _)| *name).collect()
        }

        /// The trust of the folder changed by another Fuigo process: this test binary, run again for
        /// [`r440_another_process_changes_the_trust`].
        fn in_another_process(&self, change: &str) {
            let out = std::process::Command::new(std::env::current_exe().expect("exe"))
                .args(["--exact", "--nocapture", OTHER_PROCESS])
                .env("R440_FOLDER", self.repo.path())
                .env("R440_CHANGE", change)
                .output()
                .expect("run");
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && text.contains("r440 changed"),
                "{text}"
            );
        }
    }

    #[cfg(unix)]
    struct HookSession {
        rig: LazyRig,
        cmd_tx: tokio::sync::mpsc::UnboundedSender<crate::session::SessionCommand>,
        told: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
        _chat_tx: tokio::sync::mpsc::UnboundedSender<fuigo_chat_state::ChatStateEvent>,
    }

    #[cfg(unix)]
    impl HookSession {
        async fn answers(&self) -> usize {
            let conversation = self
                .rig
                .actor
                .chat_state_handle
                .get_conversation_for_model()
                .await;
            conversation
                .iter()
                .filter(|item| format!("{item:?}").contains("called it"))
                .count()
        }
    }

    #[cfg(unix)]
    const OTHER_PROCESS: &str = concat!(
        "session::acp_session::mcp::cache_init_tests::",
        "r440_another_process_changes_the_trust"
    );

    /// Not a test of its own: the body [`TrustHome::in_another_process`] runs.
    #[cfg(unix)]
    #[test]
    fn r440_another_process_changes_the_trust() {
        let Some(folder) = std::env::var_os("R440_FOLDER").map(std::path::PathBuf::from) else {
            return;
        };
        if std::env::var("R440_CHANGE").as_deref() == Ok("grant") {
            assert!(fuigo_workspace::folder_trust::grant_folder_trust(&folder).dismisses_gate());
        } else {
            let _ = fuigo_workspace::folder_trust::revoke_folder_trust_store(&folder);
        }
        println!("r440 changed");
    }

    /// After `/untrust` in one session a tool call of another session of the folder, and of a running subagent,
    /// runs no hook the folder contributed (its file, its plugin, its agent); the user's hook runs until the session is told
    /// of the untrust. Trusted again, the hooks run in all of them without a restart.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn r440_an_untrust_stops_the_folders_hooks_in_every_session_and_a_trust_brings_them_back() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use crate::session::SessionCommand;
        use fuigo_hooks_plugins_types::HooksAction;
        let at = TrustHome::with_folder_hooks();
        local_rt(async {
            at.grant();
            let a = at.hook_session(None).await;
            let b = at.hook_session(None).await;
            let child = at.hook_session(Some(&b)).await;
            for session in [&a, &b, &child] {
                assert_eq!(at.hooks_of_a_call(session).await, HOOKS, "premise: trusted");
            }
            let untrusted = a.rig.actor.handle_hooks_action(HooksAction::Untrust).await;
            assert!(
                untrusted.message.contains("your own hooks stop too"),
                "{}",
                untrusted.message
            );
            assert_eq!(at.hooks_of_a_call(&b).await, ["user"], "another session");
            assert_eq!(
                at.hooks_of_a_call(&child).await,
                ["user"],
                "a running subagent"
            );
            // The fixture's child owns the called server outright, so only `b` goes through the re-merge.
            assert!(b.cmd_tx.send(SessionCommand::FolderTrustChanged).is_ok());
            assert!(
                eventually(async || b.rig.actor.mcp_merge.plugins_trusted.get() == Some(false))
                    .await,
                "the session follows"
            );
            // A session that is told, like the one that untrusted, reloads on the interactive rule: only managed hooks run,
            // so none of the fixture's.
            assert_eq!(
                at.hooks_of_a_call(&b).await,
                Vec::<&str>::new(),
                "another session, told of it"
            );
            assert_eq!(
                at.hooks_of_a_call(&a).await,
                Vec::<&str>::new(),
                "the session that untrusted"
            );
            a.rig.actor.handle_hooks_action(HooksAction::Trust).await;
            assert_eq!(at.hooks_of_a_call(&child).await, HOOKS, "trusted again");
            assert!(b.cmd_tx.send(SessionCommand::FolderTrustChanged).is_ok());
            assert!(
                eventually(async || b.rig.actor.mcp_merge.hooks_trusted.get() == Some(true)).await,
                "the session follows"
            );
            // The test agent of `a` and `b` is not the folder's, so their reload does not bring `agent` back.
            for session in [&a, &b] {
                assert_eq!(
                    at.hooks_of_a_call(session).await,
                    ["user", "folder", "plugin"],
                    "trusted again"
                );
            }
        });
    }

    /// The sentence about the session's own hooks is for an interactive session only.
    #[test]
    fn r440_the_untrust_answer_names_the_own_hooks_only_for_an_interactive_session() {
        use super::super::hooks_plugins::untrust_effect;
        for saved in [true, false] {
            assert!(untrust_effect(saved, false).contains("your own hooks stop too"));
            assert!(!untrust_effect(saved, true).contains("your own hooks"));
        }
    }

    /// The same when another Fuigo process wrote the trust store.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn r440_another_processs_untrust_stops_the_folders_hooks_here() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let at = TrustHome::with_folder_hooks();
        local_rt(async {
            at.in_another_process("grant");
            let session = at.hook_session(None).await;
            assert_eq!(
                at.hooks_of_a_call(&session).await,
                HOOKS,
                "premise: trusted"
            );
            at.in_another_process("untrust");
            assert_eq!(
                at.hooks_of_a_call(&session).await,
                ["user"],
                "untrusted elsewhere"
            );
            at.in_another_process("grant");
            assert_eq!(
                at.hooks_of_a_call(&session).await,
                HOOKS,
                "trusted again elsewhere"
            );
        });
    }

    /// A folder hook that refuses every call, `failClosed` included, refuses nothing once its folder is not
    /// trusted, and the client hears nothing of it.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    #[allow(
        clippy::disallowed_methods,
        reason = "the hook fixture lives in a temporary repo root outside sessions"
    )]
    fn r440_a_blocking_hook_of_an_untrusted_folder_neither_blocks_nor_shows() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let at = TrustHome::with_folder_hooks();
        std::fs::write(
            at.repo.path().join(".fuigo/hooks/folder.json"),
            r#"{"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":"exit 2","failClosed":true}]}]}}"#,
        )
        .expect("hooks");
        local_rt(async {
            at.grant();
            let session = at.hook_session(None).await;
            let call = || crate::sampling::types::ToolCallResponse {
                id: uuid::Uuid::new_v4().to_string(),
                kind: "function".to_string(),
                function: crate::sampling::types::ToolCallFunction::new("mine__search", "{}"),
            };
            session
                .rig
                .actor
                .execute_tool_calls(vec![call()])
                .await
                .expect("the call");
            assert_eq!(
                session.answers().await,
                0,
                "premise: the trusted folder's hook refuses the call"
            );
            let named = || {
                let told = std::mem::take(&mut *session.told.borrow_mut());
                told.iter().filter(|text| text.contains("project/")).count()
            };
            assert!(
                named() > 0,
                "premise: the client is told of the folder's hook"
            );
            at.revoke();
            session
                .rig
                .actor
                .execute_tool_calls(vec![call()])
                .await
                .expect("the call");
            assert_eq!(
                named(),
                0,
                "the client is told of a hook that does not count"
            );
            assert_eq!(
                session.answers().await,
                1,
                "the untrusted folder's hook refused the call"
            );
        });
    }

    /// N2: a shell `cd` while the folder is untrusted leaves its FileChanged hooks out of the watch; trusting again
    /// watches them again without a reload.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    #[allow(
        clippy::disallowed_methods,
        reason = "the hook fixture lives in a temporary repo root outside sessions"
    )]
    fn r440_a_trust_again_watches_the_folders_file_changed_hooks() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use crate::session::SessionCommand;
        let at = TrustHome::with_folder_hooks();
        std::fs::write(
            at.repo.path().join(".fuigo/hooks/watch.json"),
            r#"{"hooks":{"FileChanged":[{"matcher":".envrc","hooks":[{"type":"command","command":"true"}]}]}}"#,
        )
        .expect("hooks");
        local_rt(async {
            at.grant();
            let session = at.hook_session(None).await;
            let actor = &session.rig.actor;
            actor.init_hook_watch(&mut crate::session::fs_watch::FsWatchCapabilities::none());
            let watching = || actor.hook_watch.borrow().watching();
            assert_eq!(watching(), 1, "premise: the folder's hook is watched");
            // Another session untrusted: this one follows, then a shell `cd` of its own sets the watch again.
            at.revoke();
            assert!(
                session
                    .cmd_tx
                    .send(SessionCommand::FolderTrustChanged)
                    .is_ok()
            );
            assert!(
                eventually(async || actor.mcp_merge.plugins_trusted.get() == Some(false)).await,
                "the session follows the untrust"
            );
            actor.publish_hook_registry();
            assert_eq!(watching(), 0, "premise: an untrusted folder's hook is not");
            at.grant();
            assert!(
                session
                    .cmd_tx
                    .send(SessionCommand::FolderTrustChanged)
                    .is_ok()
            );
            assert!(
                eventually(async || watching() == 1).await,
                "the folder's hook is watched again"
            );
        });
    }

    /// N3: an unreadable trust store skips the folder's hooks and the session says so once, naming the file; a folder
    /// that is merely not trusted says nothing of the kind.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    #[allow(
        clippy::disallowed_methods,
        reason = "the trust store fixture lives in a temporary home outside sessions"
    )]
    fn r440_an_unreadable_trust_store_is_told_once() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let at = TrustHome::with_folder_hooks();
        local_rt(async {
            at.grant();
            let session = at.hook_session(None).await;
            let notices = || {
                let told = session.told.borrow();
                told.iter()
                    .filter(|text| text.contains("cannot read") && text.contains("trusted_folders"))
                    .count()
            };
            assert_eq!(at.hooks_of_a_call(&session).await, HOOKS, "premise");
            assert_eq!(notices(), 0, "premise: nothing yet");
            std::fs::write(
                at.home.path().join(fuigo_workspace::trust::TRUST_FILE_NAME),
                "[[ not toml",
            )
            .expect("store");
            assert_eq!(
                at.hooks_of_a_call(&session).await,
                ["user"],
                "hooks skipped"
            );
            assert_eq!(notices(), 1, "told once");
            assert_eq!(at.hooks_of_a_call(&session).await, ["user"]);
            assert_eq!(notices(), 1, "not told twice");
        });
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn r440_a_plain_untrusted_folder_gets_no_unreadable_store_notice() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let at = TrustHome::with_folder_hooks();
        local_rt(async {
            at.grant();
            let session = at.hook_session(None).await;
            at.revoke();
            assert_eq!(at.hooks_of_a_call(&session).await, ["user"]);
            let told = session.told.borrow();
            assert!(
                !told.iter().any(|text| text.contains("cannot read")),
                "{told:?}"
            );
        });
    }

    /// The folder a hook carries is the one its loader judged; the user's hooks carry none.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn r440_a_hook_carries_the_folder_that_contributed_it() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let at = TrustHome::with_folder_hooks();
        local_rt(async {
            at.grant();
            let session = at.hook_session(None).await;
            let registry = session
                .rig
                .actor
                .hook_registry
                .borrow()
                .clone()
                .expect("hooks");
            let mut origins: Vec<_> = registry
                .all_hooks()
                .iter()
                .map(|spec| {
                    let of = HOOKS.iter().find(|name| {
                        let raw = spec.command_raw.as_deref().unwrap_or_default();
                        raw.ends_with(&format!("{name}.starts"))
                    });
                    (*of.expect("a hook of the fixture"), spec.folder.clone())
                })
                .collect();
            origins.sort();
            let folder = Some(at.repo.path().to_path_buf());
            let of_folder = |name| (name, folder.clone());
            assert_eq!(
                origins,
                [
                    of_folder("agent"),
                    of_folder("folder"),
                    of_folder("plugin"),
                    ("user", None)
                ]
            );
        });
    }

    /// A qualified name of the folder plugin's agent resolves only while the folder is trusted.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn r440_a_qualified_plugin_agent_follows_the_live_verdict() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let at = TrustHome::with_folder_hooks();
        crate::agent::folder_trust::install_project_agent_trust();
        at.grant();
        let registry = at.registry().expect("the plugin");
        let found = || {
            fuigo_agent::discovery::by_name_in_cwd_with_plugins(
                "gadget:helper",
                at.repo.path(),
                Some(&registry),
            )
            .is_some()
        };
        assert!(found(), "trusted");
        at.revoke();
        assert!(!found(), "untrusted");
        at.grant();
        assert!(found(), "trusted again");
    }

    /// A session of another folder that holds the untrusted folder's plugin server loses it when it is told,
    /// and its own server runs on.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    #[allow(
        clippy::disallowed_methods,
        reason = "config fixtures live in temporary repo roots outside sessions"
    )]
    fn r440_a_session_of_another_folder_drops_the_untrusted_folders_server_and_keeps_its_own() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let at = TrustHome::with_folder_plugin("");
        let other = tempfile::tempdir().expect("other");
        git2::Repository::init(other.path()).expect("repo");
        at.define("own", true, "");
        std::fs::create_dir(other.path().join(".fuigo")).expect("dir");
        std::fs::rename(
            at.repo.path().join(".fuigo/config.toml"),
            other.path().join(".fuigo/config.toml"),
        )
        .expect("config");
        local_rt(async {
            at.grant();
            assert!(
                fuigo_workspace::folder_trust::grant_folder_trust(other.path()).dismisses_gate()
            );
            crate::agent::folder_trust::install_project_agent_trust();
            let (mut actor, rx, event_rx) = at.plugin_actor().await;
            actor.session_info.cwd = other.path().to_string_lossy().into_owned();
            let dir = tempfile::tempdir().expect("dir");
            let mut rig = wired_rig(actor, rx, at.marker("own"), String::new(), dir).await;
            rig.run_dispatcher().await;
            assert!(rig.actor.remerge_mcp_servers().await);
            until_initialized(&mut rig.rx).await;
            let names = async || {
                let mut names = config_names(&rig.actor).await;
                names.sort();
                names
            };
            assert_eq!(names().await, ["gad", "own"], "premise: it holds both");
            let started = at.starts("own").len();
            let (cmd_tx, _chat_tx) = run_loop(&rig.actor, event_rx);
            at.revoke();
            assert!(
                cmd_tx
                    .send(crate::session::SessionCommand::FolderTrustChanged)
                    .is_ok()
            );
            assert!(
                eventually(async || names().await == ["own"]).await,
                "{:?}",
                names().await
            );
            assert_eq!(
                at.starts("own").len(),
                started,
                "its own server was restarted"
            );
        });
    }

    /// R-435 (NOTE 2): a held server's notice is told once, however often the servers are merged again.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn r435_a_reload_does_not_repeat_a_notice() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let server = |command: &str| format!("[mcp_servers.changed]\ncommand = \"{command}\"\n");
        let at = TrustHome::with_folder_plugin(&server("/bin/true"));
        local_rt(async {
            let (actor, mut rx, _event_rx) = at.plugin_actor().await;
            let mut told = || {
                std::iter::from_fn(|| rx.try_recv().ok())
                    .filter(|msg| match msg {
                        fuigo_acp_lib::AcpClientMessage::ExtNotification(args) => {
                            let params = args.request.params.get();
                            params.contains("config_notice") && params.contains("changed")
                        }
                        _ => false,
                    })
                    .count()
            };
            // The first definition is recorded as approved; another one under its name is held, with a notice.
            actor.reload_mcp_servers().await;
            assert_eq!(told(), 0, "premise: nothing to tell yet");
            at.write_user_config(&server("/bin/false"));
            actor.reload_mcp_servers().await;
            assert_eq!(told(), 1, "the notice");
            actor.reload_mcp_servers().await;
            assert_eq!(told(), 0, "a reload repeated its notice");
        });
    }

    /// R-435 (NOTE 3): a start that gives up waiting for a slow inherited server leaves one warning line.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the captured log is a temporary file outside any session folder"
    )]
    async fn r435_a_slow_inherited_server_leaves_one_warning() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut parent = lazy_rig("search", None).await;
                parent.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut parent.rx).await;
                let pid = std::fs::read_to_string(&parent.marker)
                    .expect("pid")
                    .trim()
                    .to_string();
                let signal = |name: &str| {
                    assert!(
                        std::process::Command::new("kill")
                            .args([name, &pid])
                            .status()
                            .expect("kill")
                            .success()
                    );
                };
                let own = Fixture::new(serde_json::json!([ui_tool("ping")]), false);
                let (child, _rx) = actor_with(vec![uncovered("own", &own.serve().await)]).await;
                let child = cyclic_actor(child);
                let pool = crate::session::mcp_servers::SharedMcpPool::from_state(
                    &*parent.actor.mcp_state.lock().await,
                );
                child.mcp_state.lock().await.import_shared_clients(&pool);
                let log = tempfile::NamedTempFile::new().expect("log");
                signal("-STOP");
                {
                    let _guard = tracing::subscriber::set_default(
                        tracing_subscriber::fmt()
                            .with_writer(Arc::new(log.reopen().expect("log")))
                            .finish(),
                    );
                    tokio::time::timeout(
                        std::time::Duration::from_secs(25),
                        child.ensure_mcp_tools_initialized(),
                    )
                    .await
                    .expect("the wait is bounded");
                }
                signal("-CONT");
                let log = std::fs::read_to_string(log.path()).expect("log");
                let lines = log
                    .lines()
                    .filter(|l| l.contains("did not list its tools in time"));
                assert_eq!(lines.filter(|l| l.contains("WARN")).count(), 1, "{log}");
                fuigo_mcp::tool_cache::remove(&parent.key);
            })
            .await;
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn r336_untrust_while_spawn_is_queued_never_runs_the_server() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let at = TrustHome::new();
        at.define("theirs", true, "lazy = true");
        assert!(fuigo_workspace::folder_trust::grant_folder_trust(at.repo.path()).dismisses_gate());
        let rt = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&rt, async {
            let _warm = at.session().await;
            let rig = at.session().await;
            let client = rig
                .actor
                .mcp_state
                .lock()
                .await
                .owned_clients
                .get("theirs")
                .unwrap()
                .clone();
            assert!(client.is_deferred().await);
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || wait.recv());
            let mut call = std::pin::pin!(client.call_tool("search", serde_json::json!({})));
            assert!(futures::poll!(&mut call).is_pending());
            let _ = fuigo_workspace::folder_trust::revoke_folder_trust_store(at.repo.path());
            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            // Drain the spawn queue without polling the caller, which could otherwise kill the child before it writes.
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while at.starts("theirs").len() == 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            assert!(call.await.is_err());
            assert_eq!(
                at.starts("theirs").len(),
                1,
                "a queued launch ran after untrust"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn r336_disable_blocks_an_immediate_call_to_a_parked_server() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use crate::util::config::{CampaignApproval, save_mcp_server_enabled_cli};
        let at = TrustHome::new();
        at.define("theirs", true, "");
        let cwd = at.repo.path();
        assert!(fuigo_workspace::folder_trust::grant_folder_trust(cwd).dismisses_gate());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&rt, async {
            let rig = at.session().await;
            let actor = &rig.actor;
            actor.mcp_state.lock().await.owned_clients.remove("theirs");
            // The init cache write is queued behind `fuigo/mcp_initialized`, so the entry parking reads may not exist yet.
            assert!(eventually(async || actor.park_deferred("theirs", false).await).await);
            let client = actor
                .mcp_state
                .lock()
                .await
                .owned_clients
                .get("theirs")
                .unwrap()
                .clone();
            save_mcp_server_enabled_cli("theirs", false, cwd, CampaignApproval::Keep)
                .await
                .unwrap();
            assert!(!actor.is_stdio_server_configured("theirs").await);
            let call = client.call_tool("search", serde_json::json!({})).await;
            assert_eq!(at.starts("theirs").len(), 1, "disabled server restarted");
            assert!(call.is_err());
        });
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn r336_child_drops_tools_after_the_parent_stops_a_server() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut rig = lazy_rig("search", None).await;
                rig.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rig.rx).await;
                let (child, _rx) = actor_with(vec![]).await;
                let pool = crate::session::mcp_servers::SharedMcpPool::from_state(
                    &*rig.actor.mcp_state.lock().await,
                );
                child.mcp_state.lock().await.import_shared_clients(&pool);
                child.register_shared_client_tools().await;
                child.maybe_inject_mcp_reminder().await;
                assert!(tool_names(&child).await.contains(&"lz__search".to_string()));
                assert!(rig.actor.swap_mcp_servers(vec![], vec![], false).await);
                child.maybe_inject_mcp_reminder().await;
                assert!(!tool_names(&child).await.contains(&"lz__search".to_string()));
                assert!(child.mcp_state.lock().await.get_client("lz").is_none());
                fuigo_mcp::tool_cache::remove(&rig.key);
            })
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn r339_child_reimports_a_replacement_under_the_retired_name() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut parent = lazy_rig("old", None).await;
                parent.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut parent.rx).await;
                let (child, _rx) = actor_with(vec![]).await;
                let pool =
                    crate::session::mcp_servers::SharedMcpPool::snapshot(&parent.actor.mcp_state)
                        .await
                        .unwrap();
                child.mcp_state.lock().await.import_shared_clients(&pool);
                child.register_shared_client_tools().await;
                assert!(tool_names(&child).await.contains(&"lz__old".to_string()));

                let replacement = lazy_rig("fresh", None).await;
                let configs = replacement.actor.mcp_state.lock().await.configs.clone();
                parent
                    .actor
                    .mcp_state
                    .lock()
                    .await
                    .update_configs_diff(configs)
                    .unwrap();
                child.maybe_inject_mcp_reminder().await;
                assert!(!tool_names(&child).await.contains(&"lz__old".to_string()));

                parent.actor.mcp_state.lock().await.queue_list_reply();
                parent.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut parent.rx).await;
                child.maybe_inject_mcp_reminder().await;
                assert!(tool_names(&child).await.contains(&"lz__fresh".to_string()));
                let current = parent.client().await;
                assert!(Arc::ptr_eq(
                    child.mcp_state.lock().await.get_client("lz").unwrap(),
                    &current
                ));
                fuigo_mcp::tool_cache::remove(&parent.key);
                fuigo_mcp::tool_cache::remove(&replacement.key);
            })
            .await;
    }

    /// After an untrust (`/untrust`, the hooks view, or one made elsewhere) no idle server of that folder can
    /// start, also for a holder of its client; the user's own server is untouched. A trust given back works at once.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn after_an_untrust_no_idle_server_of_the_folder_starts() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let at = TrustHome::new();
        at.define("theirs", true, "lazy = true");
        at.define("mine", false, "lazy = true");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        tokio::task::LocalSet::new().block_on(&rt, async {
            use crate::session::slash_commands::BuiltinAction;
            use fuigo_hooks_plugins_types::HooksAction;
            use fuigo_workspace::folder_trust::{grant_folder_trust, revoke_folder_trust_store};
            let repo = at.repo.path();
            assert!(grant_folder_trust(repo).dismisses_gate());
            // The first session starts both and caches their tool lists. Untrusting it stops the folder's server that is
            // already running, too: the merge removes it like any server that left the config.
            let eager = at.session().await;
            // The tool-cache write runs in a background task after the session is up; an untrust that wins the race
            // drops it, and the next session would start "theirs" eagerly.
            let stamp = {
                let st = eager.actor.mcp_state.lock().await;
                st.configs
                    .iter()
                    .find(|c| crate::session::mcp_servers::mcp_server_name(c) == "theirs")
                    .and_then(crate::util::config::mcp_approvals::read_stamp)
                    .expect("stamped")
            };
            assert!(
                eventually(async || {
                    let store = crate::util::config::mcp_approvals::load_store();
                    fuigo_mcp::tool_cache::load(
                        &stamp.key,
                        &stamp.digest,
                        store.tool_cache_seal(&stamp.key),
                    )
                    .is_some()
                })
                .await,
                "premise: theirs is cached"
            );
            assert_eq!((at.starts("theirs").len(), at.starts("mine").len()), (1, 1));
            assert!(
                tool_names(&eager.actor)
                    .await
                    .contains(&"theirs__search".to_string())
            );
            let alive = |server: &str| {
                let pid: u32 = at.starts(server)[0].parse().expect("server pid");
                std::process::Command::new("kill")
                    .args(["-0", &pid.to_string()])
                    .stderr(std::process::Stdio::null())
                    .status()
                    .expect("kill -0")
                    .success()
            };
            assert!(alive("theirs") && alive("mine"), "premise: both run");
            // The child session can retain this Arc even after the parent forgets the server.
            let shared = eager
                .actor
                .mcp_state
                .lock()
                .await
                .get_client("theirs")
                .cloned()
                .expect("published");
            eager.actor.handle_hooks_action(HooksAction::Untrust).await;
            let names = tool_names(&eager.actor).await;
            assert!(
                !names.contains(&"theirs__search".to_string())
                    && names.contains(&"mine__search".to_string()),
                "{names:?}"
            );
            assert!(
                eventually(async || !alive("theirs")).await,
                "the folder's running server outlived the untrust"
            );
            assert!(alive("mine"), "the user's server was stopped");
            drop(shared);

            for by in ["slash", "view", "elsewhere"] {
                assert!(grant_folder_trust(repo).dismisses_gate());
                let before = at.starts("theirs").len();
                let rig = at.session().await;
                let client = |name: &'static str| {
                    let state = Arc::clone(&rig.actor.mcp_state);
                    async move { state.lock().await.owned_clients.get(name).cloned() }
                };
                let theirs = client("theirs").await.expect("theirs is published");
                assert!(theirs.is_deferred().await, "{by}: premise");
                match by {
                    "slash" => {
                        let _ = rig
                            .actor
                            .execute_builtin_slash_command(BuiltinAction::HooksUntrust, None)
                            .await;
                    }
                    "view" => {
                        rig.actor.handle_hooks_action(HooksAction::Untrust).await;
                    }
                    _ => {
                        let _ = revoke_folder_trust_store(repo);
                    }
                }
                let kept = client("theirs").await.is_some();
                assert_eq!(kept, by == "elsewhere", "{by}: the merge");
                assert_eq!(
                    tool_names(&rig.actor)
                        .await
                        .contains(&"theirs__search".to_string()),
                    kept,
                    "{by}"
                );
                assert!(
                    theirs.ensure_initialized().await.is_err(),
                    "{by}: it started"
                );
                assert_eq!(at.starts("theirs").len(), before, "{by}: it was spawned");
                let mine = client("mine").await.expect("mine stays");
                mine.ensure_initialized()
                    .await
                    .expect("the user's server starts");
                if kept {
                    assert!(grant_folder_trust(repo).dismisses_gate());
                    theirs.ensure_initialized().await.expect("trusted again");
                }
            }
        });
    }

    /// `lazy` counts from the file that defines the server: the folder's only while it is trusted. One init
    /// reads it once, however many servers it has.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_servers_lazy_comes_from_the_layer_that_defines_it() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let at = TrustHome::new();
        at.define("shared", false, "lazy = false\n\n[mcp]\nlazy_start = true");
        at.define("shared", true, "lazy = true");
        let repo = at.repo.path();
        let layers = super::McpLayers::load();
        let lazy = super::starts_lazily(&layers);
        let definition = |dir: &std::path::Path| {
            let servers = crate::util::config::load_mcp_servers_toml_only(dir);
            crate::util::config::mcp_approvals::read_stamp(&servers[0]).expect("stamp")
        };
        let user = definition(at.home.path());
        assert!(
            !lazy(user.lazy),
            "an untrusted folder changed the user's server"
        );
        assert!(lazy(None), "premise: the global key");
        assert!(fuigo_workspace::folder_trust::grant_folder_trust(repo).dismisses_gate());
        let project = definition(repo);
        assert!(project.is_project_scoped());
        assert_eq!(project.lazy, Some(true));
        assert!(
            lazy(project.lazy),
            "a trusted folder's definition wins, its lazy too"
        );
        assert!(
            !lazy(user.lazy),
            "the user's definition still has its own setting"
        );
    }

    /// The per-server settings are read once per init, not once per server.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_lazy_settings_are_read_once_per_init() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut reads = Vec::new();
                for more in [0, 3] {
                    LAZY_START.with(|c| c.set(Some(true)));
                    let mut rig = lazy_rig("search", Some("search")).await;
                    {
                        let mut st = rig.actor.mcp_state.lock().await;
                        for n in 0..more {
                            let mut twin = st.configs[0].clone();
                            fuigo_mcp::servers::set_mcp_server_name(&mut twin, format!("lz{n}"));
                            st.configs.push(twin);
                        }
                    }
                    let count = || LAZY_READS.with(std::cell::Cell::get);
                    let before = count();
                    rig.actor.ensure_mcp_tools_initialized().await;
                    until_initialized(&mut rig.rx).await;
                    assert_eq!(rig.actor.mcp_state.lock().await.cached.len(), more + 1);
                    reads.push(count() - before);
                    LAZY_START.with(|c| c.set(None));
                    fuigo_mcp::tool_cache::remove(&rig.key);
                }
                assert_eq!(reads, [1, 1]);
            })
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_exhausted_server_keeps_its_live_list_without_a_seal() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut rig = lazy_rig("search", None).await;
                rig.actor.ensure_mcp_tools_initialized().await;
                until_initialized(&mut rig.rx).await;
                assert_eq!(rig.starts(), 1, "premise: eager");
                let actor = Arc::clone(&rig.actor);
                assert!(
                    !actor.park_deferred("lz", false).await,
                    "a live client is never replaced"
                );
                // The dispatcher evicts a dead client before the ladder runs.
                actor.mcp_state.lock().await.owned_clients.remove("lz");

                assert!(
                    eventually(async || cached_tool_names(&rig.key).is_some()).await,
                    "premise: the live list was cached"
                );
                fuigo_mcp::tool_cache::remove(&rig.key);
                assert!(actor.park_deferred("lz", false).await);
                let client = rig.client().await;
                assert!(client.is_deferred().await);
                assert!(tool_names(&actor).await.contains(&"lz__search".to_string()));
                assert_eq!(rig.starts(), 1, "parking started it");
                client
                    .ensure_initialized()
                    .await
                    .expect("the next use starts it");
                assert_eq!(rig.starts(), 2);
                fuigo_mcp::tool_cache::remove(&rig.key);
            })
            .await;
    }

    /// A subagent working in a nested repository that has its own folder trust drops that repository's servers when the
    /// repository is untrusted, though the parent's folder stays trusted.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    #[allow(
        clippy::disallowed_methods,
        reason = "the nested repository and its config.toml live in a temporary repo root outside sessions"
    )]
    fn a_child_in_a_nested_repository_follows_its_own_untrust() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use crate::agent::folder_trust::project_scope_allowed;
        use fuigo_workspace::folder_trust::{grant_folder_trust, revoke_folder_trust_store};
        let at = TrustHome::new();
        let repo = dunce::canonicalize(at.repo.path()).unwrap();
        git2::Repository::init(&repo).expect("repo");
        let nested = repo.join("vendor/sub");
        std::fs::create_dir_all(nested.join(".fuigo")).expect("dir");
        git2::Repository::init(&nested).expect("nested repo");
        std::fs::write(
            nested.join(".fuigo/config.toml"),
            "[mcp_servers.nest]\ncommand = \"/bin/true\"\n",
        )
        .expect("config");
        assert!(grant_folder_trust(&repo).dismisses_gate());
        assert!(grant_folder_trust(&nested).dismisses_gate());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&rt, async {
            let (mut actor, _rx) = actor_with(vec![]).await;
            actor.session_info.cwd = nested.to_string_lossy().into_owned();
            actor.startup_hints.is_subagent = true;
            actor.startup_hints.parent_cwd = Some(repo.clone());
            let names = async |actor: &super::SessionActor| -> Vec<String> {
                let configs = actor.mcp_state.lock().await.configs.clone();
                configs
                    .iter()
                    .map(|s| crate::session::managed_mcp::mcp_server_name(s).to_owned())
                    .collect()
            };
            let servers = crate::session::managed_mcp::merge_managed_mcp_servers(
                crate::session::managed_mcp::ClientMcpSeed::default(),
                &nested,
                None,
                &fuigo_tools::types::compat::CompatConfig::default(),
            );
            assert!(
                actor.swap_mcp_servers(servers, vec![], false).await,
                "premise: merged"
            );
            assert_eq!(names(&actor).await, ["nest"], "premise");
            let _ = revoke_folder_trust_store(&nested);
            assert!(
                project_scope_allowed(&repo) && !project_scope_allowed(&nested),
                "premise"
            );
            let actor = Arc::new(actor);
            actor.follow_folder_trust().await;
            assert!(
                names(&*actor).await.is_empty(),
                "the untrusted repository's server is gone"
            );
        });
    }
}
