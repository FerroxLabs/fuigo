//! WebSocket server for remote agent connections.
//!
//! Remote TUI clients connect here to a fuigo agent running on a different machine.
//!
//! The agent persists across WebSocket reconnections: a single MvpAgent instance is created on first connection and reused for all later ones.
//! Session actors (and any in-flight prompts) therefore survive client disconnects.
//! When a client reconnects and loads an existing session, ongoing work continues to stream to the new connection.

use std::cell::RefCell;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use axum::{
    Router,
    extract::{
        ConnectInfo, Query, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, simplex};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::Duration;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tracing::{info, warn};

use fuigo_acp_lib::{AcpAgentGatewaySender as GatewaySender, AcpClientMessage};

use crate::agent::config::{Config as AgentConfig, ModelEntry};
use crate::agent::models::{ModelFetchAuth, prefetch_models_blocking};
use crate::agent::mvp_agent::{MvpAgent, MvpAgentHandle};

use indexmap::IndexMap;

/// Swappable destination for the relay task.
///
/// Points at the current ACP connection's gateway sender.
/// When no client is connected, the value is `None` and outbound messages are silently dropped.
type RelayDest = Rc<RefCell<Option<mpsc::UnboundedSender<AcpClientMessage>>>>;

const MAX_BUFFER_SIZE: usize = 8 * 1024 * 1024;
const KEEPALIVE_INTERVAL_SECS: u64 = 15;
/// Frames read from one WebSocket and not yet handed to the agent. When the agent falls behind, the socket read waits
/// here (back-pressure to the peer) instead of queueing without limit, like the stdin reader's depth 64.
const INBOUND_QUEUE_DEPTH: usize = 64;
/// How long a failed handshake is held before its 401 goes out, so guessing the secret costs the caller time (audit
/// S10-F2). A legitimate client authenticates once and never sees it.
const FAILED_AUTH_DELAY: Duration = Duration::from_millis(250);

/// Configuration for the agent WebSocket server.
#[derive(Clone)]
pub struct ServerConfig {
    /// Address to bind the server to
    pub bind_addr: SocketAddr,
    /// Secret token for client authentication (required)
    pub secret: String,
}

/// Hand-written `Debug` (P70): credential values print as `<redacted>` (headers and query parameters by name only), so a `{:?}` of this type in a log, panic or error cannot disclose them.
/// The destructure is exhaustive, so a new field fails to compile here until its Debug output is decided.
impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            bind_addr,
            secret: _,
        } = self;
        f.debug_struct("ServerConfig")
            .field("bind_addr", bind_addr)
            .field("secret", &"<redacted>")
            .finish()
    }
}

/// Shared state for the WebSocket server.
struct ServerState {
    agent_config: AgentConfig,
    secret: String,
    /// Persistent agent slot.
    /// Lazily initialised on first connection; protected by a tokio Mutex so the axum handler (which is `Send`) can acquire it.
    agent_slot: tokio::sync::Mutex<AgentSlot>,
    /// Monotonic id for each boot attempt.
    /// Reclaim/fail/drop must match it or a stale waiter can clobber a newer `Booting` and spawn a second agent.
    boot_gen: AtomicU64,
    /// Runs on the task of [`run_agent_server`], to start an agent from there.
    starts: mpsc::UnboundedSender<Box<dyn FnOnce() + Send>>,
}

/// Lifecycle of the persistent agent OS thread.
enum AgentSlot {
    Down,
    /// In-flight spawn. `watch` wakes waiters when the slot leaves this state.
    Booting {
        boot_id: u64,
        rx: tokio::sync::watch::Receiver<()>,
    },
    Up(mpsc::UnboundedSender<NewConnectionChannels>),
}

fn is_boot_gen(slot: &AgentSlot, boot_id: u64) -> bool {
    matches!(slot, AgentSlot::Booting { boot_id: id, .. } if *id == boot_id)
}

/// Channels bridging a single WebSocket connection to the agent thread.
struct NewConnectionChannels {
    transport: tokio_util::sync::CancellationToken,
    from_ws_rx: mpsc::Receiver<String>,
    to_ws_tx: mpsc::UnboundedSender<String>,
}

#[derive(serde::Deserialize, Default)]
pub(crate) struct WsQueryParams {
    #[serde(rename = "server-key")]
    pub server_key: Option<String>,
}

/// Hand-written `Debug` (P70): credential values print as `<redacted>` (headers and query parameters by name only), so a `{:?}` of this type in a log, panic or error cannot disclose them.
/// The destructure is exhaustive, so a new field fails to compile here until its Debug output is decided.
impl std::fmt::Debug for WsQueryParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { server_key } = self;
        f.debug_struct("WsQueryParams")
            .field("server_key", &server_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Validate the bearer token from request headers or query parameters.
fn validate_auth(headers: &HeaderMap, query: &WsQueryParams, expected_secret: &str) -> bool {
    if let Some(token) = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    {
        return secret_matches(token, expected_secret);
    }

    if let Some(ref key) = query.server_key {
        return secret_matches(key, expected_secret);
    }

    false
}

/// P82: whether `presented` is the server secret. Both are hashed to 32 bytes and all 32 are compared, so how long the
/// comparison takes no longer tells a peer how many leading characters it guessed right (the `==` it replaces stopped
/// at the first differing byte). Hashing takes time in proportion to each input's length; the presented one is the
/// peer's own. This is a source-level property: nothing here stops a compiler from shortening the fold. An empty
/// secret admits nobody: with it, an empty `?server-key=` or `Bearer ` header would have been a match.
fn secret_matches(presented: &str, expected_secret: &str) -> bool {
    use sha2::{Digest as _, Sha256};
    if expected_secret.is_empty() {
        return false;
    }
    let presented = Sha256::digest(presented.as_bytes());
    let expected = Sha256::digest(expected_secret.as_bytes());
    presented
        .iter()
        .zip(expected.iter())
        .fold(0u8, |differ, (a, b)| differ | (a ^ b))
        == 0
}

/// The 401 for a failed handshake, sent after [`FAILED_AUTH_DELAY`].
async fn reject_unauthorized(addr: SocketAddr) -> Response {
    warn!("Unauthorized connection attempt from {}", addr);
    tokio::time::sleep(FAILED_AUTH_DELAY).await;
    (
        StatusCode::UNAUTHORIZED,
        "Invalid or missing authorization token",
    )
        .into_response()
}

/// WebSocket upgrade handler with authentication.
async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<ServerState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<WsQueryParams>,
) -> Response {
    if !validate_auth(&headers, &query, &state.secret) {
        return reject_unauthorized(addr).await;
    }

    info!("Authenticated WebSocket connection from {}", addr);
    ws.on_upgrade(move |socket| handle_connection(socket, state, addr))
}

/// Start the persistent agent if needed and return its connection sender.
///
/// Ready covers runtime build only. Waiters do not hold the slot lock.
async fn ensure_persistent_agent(
    state: &ServerState,
) -> Option<mpsc::UnboundedSender<NewConnectionChannels>> {
    loop {
        let mut slot = state.agent_slot.lock().await;
        match &*slot {
            AgentSlot::Up(tx) if !tx.is_closed() => return Some(tx.clone()),
            AgentSlot::Up(_) => {
                warn!("Persistent agent thread died — will respawn");
                *slot = AgentSlot::Down;
            }
            AgentSlot::Booting { boot_id, rx } => {
                let boot_id = *boot_id;
                let rx = rx.clone();
                drop(slot);
                reclaim_abandoned_boot(&state.agent_slot, rx, boot_id).await;
            }
            AgentSlot::Down => {
                let (conn_tx, conn_rx) = mpsc::unbounded_channel();
                let (ready_tx, ready_rx) =
                    tokio::sync::oneshot::channel::<Result<(), std::io::ErrorKind>>();
                let (boot_tx, boot_rx) = tokio::sync::watch::channel(());
                let boot_id = state.boot_gen.fetch_add(1, Ordering::Relaxed) + 1;
                *slot = AgentSlot::Booting {
                    boot_id,
                    rx: boot_rx,
                };
                let agent_config = state.agent_config.clone();
                let server = tokio::runtime::Handle::current();
                drop(slot);
                // Drop of this future (client gone mid-ready) must leave the slot, or later callers spin forever on a dead watch
                let mut boot = BootSlotGuard::new(&state.agent_slot, boot_tx, boot_id);
                // A failure drops `ready_tx`, which ends the boot below
                let start = move || {
                    if let Err(e) = thread::Builder::new()
                        .name("agent-persistent".into())
                        .stack_size(8 * 1024 * 1024) // as the session threads
                        .spawn(move || {
                            persistent_agent_thread(agent_config, conn_rx, ready_tx, server)
                        })
                    {
                        warn!(error = %e, "Failed to spawn persistent agent thread");
                    }
                };
                if state.starts.send(Box::new(start)).is_err() {
                    return fail_boot(&state.agent_slot, boot_id).await;
                }
                match ready_rx.await {
                    Ok(Ok(())) => {
                        let mut slot = state.agent_slot.lock().await;
                        if is_boot_gen(&slot, boot_id) {
                            *slot = AgentSlot::Up(conn_tx.clone());
                            drop(slot);
                            boot.notify_waiters();
                            info!("Persistent agent thread spawned");
                            return Some(conn_tx);
                        }
                        // Another attempt owns the slot; drop conn_tx so this thread's receiver closes instead of going live
                        drop(slot);
                        boot.notify_waiters();
                    }
                    Ok(Err(kind)) => {
                        warn!(?kind, "Persistent agent runtime failed");
                        return fail_boot(&state.agent_slot, boot_id).await;
                    }
                    Err(_) => {
                        warn!("Persistent agent thread died during startup");
                        return fail_boot(&state.agent_slot, boot_id).await;
                    }
                }
            }
        }
    }
}

/// Resets a `Booting` slot whose watch sender vanished (cancel / panic).
///
/// `changed()` then returns immediately; without reclaim, waiters loop on `Booting` forever and the agent can never start again.
async fn reclaim_abandoned_boot(
    slot: &tokio::sync::Mutex<AgentSlot>,
    mut rx: tokio::sync::watch::Receiver<()>,
    boot_id: u64,
) {
    if rx.changed().await.is_err() {
        let mut slot = slot.lock().await;
        if is_boot_gen(&slot, boot_id) {
            *slot = AgentSlot::Down;
        }
    }
}

/// Best-effort revert of `Booting` if `ensure_persistent_agent` is dropped before it stores `Up` or `Down`.
/// `try_lock` is enough: a waiter that holds the mutex will see the dropped sender and reclaim.
#[must_use]
struct BootSlotGuard<'a> {
    slot: &'a tokio::sync::Mutex<AgentSlot>,
    boot_tx: Option<tokio::sync::watch::Sender<()>>,
    boot_id: u64,
}

impl<'a> BootSlotGuard<'a> {
    fn new(
        slot: &'a tokio::sync::Mutex<AgentSlot>,
        boot_tx: tokio::sync::watch::Sender<()>,
        boot_id: u64,
    ) -> Self {
        Self {
            slot,
            boot_tx: Some(boot_tx),
            boot_id,
        }
    }

    fn notify_waiters(&mut self) {
        if let Some(tx) = self.boot_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for BootSlotGuard<'_> {
    fn drop(&mut self) {
        let Some(tx) = self.boot_tx.take() else {
            return;
        };
        if let Ok(mut slot) = self.slot.try_lock()
            && is_boot_gen(&slot, self.boot_id)
        {
            *slot = AgentSlot::Down;
        }
        drop(tx);
    }
}

async fn fail_boot(
    slot: &tokio::sync::Mutex<AgentSlot>,
    boot_id: u64,
) -> Option<mpsc::UnboundedSender<NewConnectionChannels>> {
    let mut slot = slot.lock().await;
    if is_boot_gen(&slot, boot_id) {
        *slot = AgentSlot::Down;
    }
    None
}

/// Build the agent's runtime on a blocking thread of the `server` runtime, for the calling agent thread.
///
/// A thread has the sandbox of the thread that started it, and `build_with_blocking_pool` starts the whole blocking pool
/// from the thread that builds. Built by the agent thread, the pool could not save Fuigo's own files under a strict
/// profile.
fn build_agent_runtime(server: tokio::runtime::Handle) -> std::io::Result<tokio::runtime::Runtime> {
    let (tx, rx) = std::sync::mpsc::channel();
    // Through a worker: `spawn_blocking` may start its thread from the caller
    server.spawn(async move {
        tokio::task::spawn_blocking(move || {
            let mut builder = tokio::runtime::Builder::new_current_thread();
            // Over the channel, not as the task's result: a runtime dropped by an async thread panics
            let _ = tx.send(fuigo_tty_utils::runtime::build_with_blocking_pool(
                builder.enable_all(),
            ));
        });
    });
    // No answer: the server is shutting down
    rx.recv()
        .unwrap_or_else(|_| Err(std::io::ErrorKind::Interrupted.into()))
}

fn persistent_agent_thread(
    agent_config: AgentConfig,
    conn_rx: mpsc::UnboundedReceiver<NewConnectionChannels>,
    ready_tx: tokio::sync::oneshot::Sender<Result<(), std::io::ErrorKind>>,
    server: tokio::runtime::Handle,
) -> std::io::Result<()> {
    let rt = match build_agent_runtime(server) {
        Ok(rt) => {
            if ready_tx.send(Ok(())).is_err() {
                // The boot was cancelled; drop `rt` so its keep-alive pool does not overlap a respawn's 16-wide pre-warm (EAGAIN)
                return Ok(());
            }
            rt
        }
        Err(e) => {
            warn!(error = %e, "Failed to create runtime for agent");
            let _ = ready_tx.send(Err(e.kind()));
            return Err(e);
        }
    };

    // The boot can still be abandoned after a successful ack: cancel drops `conn_tx`, which closes this receiver
    if conn_rx.is_closed() {
        return Ok(());
    }

    // Prefetch is HTTP; it must not delay the first WS.
    let auth = agent_config.create_auth_manager().current();
    let fetch_auth = ModelFetchAuth::resolve(&agent_config.endpoints, auth.is_some());
    let prefetched_models = if auth.is_some()
        || agent_config.endpoints.has_custom_endpoint()
        || fetch_auth != ModelFetchAuth::Session
    {
        // On the pool, which may save the list
        let endpoints = agent_config.endpoints.clone();
        rt.block_on(rt.spawn_blocking(move || {
            prefetch_models_blocking(&endpoints, auth.as_ref(), fetch_auth)
        }))
        .unwrap_or(None)
    } else {
        None
    };
    info!("Prefetched models: {:?}", prefetched_models);

    if conn_rx.is_closed() {
        return Ok(());
    }

    let local_set = tokio::task::LocalSet::new();
    local_set.block_on(&rt, async move {
        run_persistent_agent(agent_config, conn_rx, prefetched_models).await
    });

    warn!("Persistent agent thread exiting");
    Ok(())
}

/// Handle an authenticated WebSocket connection.
///
/// On first connection, spawns a persistent agent thread that owns the MvpAgent.
/// On subsequent connections (reconnects), sends new WS channels to the existing agent thread so session actors keep streaming to the new client.
async fn handle_connection(ws: WebSocket, state: Arc<ServerState>, peer_addr: SocketAddr) {
    info!("New WebSocket connection from {}", peer_addr);

    let (mut ws_write, mut ws_read) = ws.split();
    let transport = tokio_util::sync::CancellationToken::new();
    let _disconnect = transport.clone().drop_guard();

    let (to_agent_tx, to_agent_rx) = mpsc::channel::<String>(INBOUND_QUEUE_DEPTH);
    let (from_agent_tx, mut from_agent_rx) = mpsc::unbounded_channel::<String>();

    let attached = match ensure_persistent_agent(&state).await {
        Some(tx) => {
            let sent = tx
                .send(NewConnectionChannels {
                    transport,
                    from_ws_rx: to_agent_rx,
                    to_ws_tx: from_agent_tx,
                })
                .is_ok();
            if !sent {
                warn!("Failed to send connection channels to agent thread");
                let mut slot = state.agent_slot.lock().await;
                if let AgentSlot::Up(live) = &*slot
                    && live.is_closed()
                {
                    *slot = AgentSlot::Down;
                }
            }
            sent
        }
        None => {
            warn!("Persistent agent is not available");
            false
        }
    };
    if !attached {
        // Do not start the ping loop: the client would see a live socket that never reaches the agent
        let _ = ws_write
            .send(Message::Close(Some(CloseFrame {
                code: close_code::AGAIN,
                reason: "persistent agent unavailable".into(),
            })))
            .await;
        return;
    }

    let read_task = tokio::spawn(async move {
        while let Some(msg) = ws_read.next().await {
            match msg {
                Ok(Message::Text(text)) => {
                    let text_str: &str = text.as_ref();
                    let trimmed = text_str.trim_end_matches(['\r', '\n']);
                    // Skip browser keepalive pings (non-JSON text)
                    if trimmed == "ping" || trimmed.is_empty() {
                        continue;
                    }
                    if to_agent_tx.send(trimmed.to_string()).await.is_err() {
                        break;
                    }
                }
                Ok(Message::Binary(bin)) => {
                    if let Ok(s) = std::str::from_utf8(&bin) {
                        let trimmed = s.trim_end_matches(['\r', '\n']);
                        if trimmed == "ping" || trimmed.is_empty() {
                            continue;
                        }
                        if to_agent_tx.send(trimmed.to_string()).await.is_err() {
                            break;
                        }
                    }
                }
                Ok(Message::Close(frame)) => {
                    if let Some(f) = frame {
                        info!(
                            "WebSocket close from {}: {} {}",
                            peer_addr, f.code, f.reason
                        );
                    }
                    break;
                }
                Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => {}
                Err(e) => {
                    warn!("WebSocket read error from {}: {:?}", peer_addr, e);
                    break;
                }
            }
        }
    });

    let write_task = tokio::spawn(async move {
        let mut keepalive = tokio::time::interval(Duration::from_secs(KEEPALIVE_INTERVAL_SECS));

        loop {
            tokio::select! {
                Some(msg) = from_agent_rx.recv() => {
                    if ws_write.send(Message::Text(msg.into())).await.is_err() {
                        break;
                    }
                }
                _ = keepalive.tick() => {
                    if ws_write.send(Message::Ping(vec![].into())).await.is_err() {
                        break;
                    }
                }
                else => break,
            }
        }
    });

    tokio::select! {
        _ = read_task => {}
        _ = write_task => {}
    }

    info!("WebSocket connection ended for {}", peer_addr);
}

/// Run the persistent agent on a dedicated thread with LocalSet.
///
/// The MvpAgent is created **once** and reused across WebSocket reconnections.
/// Session actors hold cloned `GatewaySender` handles onto a persistent gateway channel, so they can always send notifications.
/// A relay task forwards those messages to the *current* ACP connection's channel, so they reach whichever client is connected.
async fn run_persistent_agent(
    agent_config: AgentConfig,
    mut connection_rx: mpsc::UnboundedReceiver<NewConnectionChannels>,
    prefetched_models: Option<IndexMap<String, ModelEntry>>,
) {
    let (gw_tx, mut gw_rx) = tokio::sync::mpsc::unbounded_channel::<AcpClientMessage>();
    let gateway = GatewaySender::new(gw_tx);

    let auth_manager = Arc::new(agent_config.create_auth_manager());
    let agent_cancel = tokio_util::sync::CancellationToken::new();
    // Covers unwind; the explicit cancel below keeps its teardown ordering.
    let _cancel_on_exit = agent_cancel.clone().drop_guard();
    auth_manager.start_proactive_refresh(agent_cancel.clone());
    crate::managed_config::ensure_managed_policy_present(&auth_manager).await;
    crate::agent::app::apply_otel_config(&auth_manager, &agent_config.fuigo_com_config);
    let agent = Rc::new(
        MvpAgent::new(gateway, &agent_config, auth_manager, prefetched_models)
            .unwrap_or_else(crate::agent::init::exit_on_config_error),
    );
    agent.models_manager.spawn_background_refresh();
    // F2-SHARE: this host closes the pool on every exit below; a drop on unwind kills shared children.
    let share = crate::agent::HostShare::new();
    agent.set_share_pool(share.pool());
    // Same-user dashboards list `fuigo agent serve` only when `dashboard_registry` was turned on by name; no driver, so its
    // sessions are never admitted for inbound messages.
    crate::peer_inbox::host::arm_peer_host();
    agent.serve_session_registry();

    let relay_dest: RelayDest = Rc::new(RefCell::new(None));

    let relay_dest_for_task = relay_dest.clone();
    tokio::task::spawn_local(async move {
        while let Some(msg) = gw_rx.recv().await {
            let maybe_tx = relay_dest_for_task.borrow().clone();
            if let Some(tx) = maybe_tx
                && tx.send(msg).is_err()
            {
                *relay_dest_for_task.borrow_mut() = None;
            }
        }
    });

    while let Some(channels) = connection_rx.recv().await {
        info!("Agent thread: setting up new ACP connection (reconnect)");
        setup_acp_connection(agent.clone(), channels, relay_dest.clone());
    }

    info!("Agent thread: connection channel closed, exiting");
    agent_cancel.cancel();
    share.close().await;
}

/// Set up a new ACP connection for a WebSocket connection, reusing the existing MvpAgent.
/// The relay destination is updated so that session actor notifications flow to the new client.
fn setup_acp_connection(
    agent: Rc<MvpAgentHandle>,
    channels: NewConnectionChannels,
    relay_dest: RelayDest,
) {
    let NewConnectionChannels {
        transport,
        mut from_ws_rx,
        to_ws_tx,
    } = channels;

    let (agent_read_rx, mut agent_read_tx) = simplex(MAX_BUFFER_SIZE);
    let (agent_write_rx, agent_write_tx) = simplex(MAX_BUFFER_SIZE);

    let incoming = agent_read_rx.compat();
    let outgoing = agent_write_tx.compat_write();

    let (conn_gw_tx, conn_gw_rx) = tokio::sync::mpsc::unbounded_channel::<AcpClientMessage>();

    *relay_dest.borrow_mut() = Some(conn_gw_tx);

    // `Agent` is implemented for `Rc<T: Agent>` so this works.
    let park_hold = agent.park_hold.clone();
    use crate::agent::credential_scrub::{ScrubSentCredentials, connect};
    let (conn, handle_io) = connect(
        ScrubSentCredentials::new(agent).with_transport(transport, None),
        outgoing,
        incoming,
    );
    tokio::task::spawn_local(
        fuigo_acp_lib::AcpGatewayReceiver::<agent_client_protocol::AgentSide, _>::new(
            conn_gw_rx,
            crate::agent::park_hold::ParkHoldClient::new(conn, park_hold),
        )
        .with_on_meta(fuigo_file_utils::trace_context::span_from_meta_traceparent)
        .run(),
    );

    tokio::task::spawn_local(async move {
        while let Some(msg) = from_ws_rx.recv().await {
            // Log messages that lack both `id` and `method`
            // The ACP layer only prints "received message with neither id nor method" without the payload, making debugging impossible
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&msg)
                && v.get("id").is_none()
                && v.get("method").is_none()
            {
                warn!(
                    len = msg.len(),
                    "incoming WS message has neither id nor method"
                );
            }
            if crate::agent::credential_scrub::write_client_line(&mut agent_read_tx, &msg)
                .await
                .is_err()
            {
                break;
            }
        }
        // WS disconnected: the simplex writer is dropped, causing `handle_io` to complete
        // The GatewayReceiver for this connection will also stop
        // But the MvpAgent and session actors stay alive, ready for the next connection
    });

    tokio::task::spawn_local(async move {
        let mut reader = BufReader::new(agent_write_rx);
        let mut line = String::new();

        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    let msg = line.trim_end_matches(['\r', '\n']);
                    if !msg.is_empty() && to_ws_tx.send(msg.to_string()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Run the ACP IO handler fire-and-forget so the connection loop is not blocked
    // It completes when the WS disconnects
    tokio::task::spawn_local(async move {
        let _ = handle_io.await;
        info!("ACP connection IO handler completed");
    });
}

/// Run the agent WebSocket server.
///
/// This starts a WebSocket server that accepts authenticated connections from remote TUI clients.
/// A single agent instance is shared across all connections (persisted across reconnections) so in-flight session work survives client disconnects.
///
/// # Arguments
/// * `config`: Server configuration (bind address and secret)
/// * `agent_config`: Agent configuration to use for each connection
///
/// # Example
/// ```ignore
/// let server_config = ServerConfig {
///     bind_addr: "0.0.0.0:9000".parse().unwrap(),
///     secret: "my-secret-token".to_string(),
/// };
/// run_agent_server(server_config, agent_config).await?;
/// ```
pub async fn run_agent_server(
    config: ServerConfig,
    agent_config: AgentConfig,
) -> anyhow::Result<()> {
    let (starts, mut to_start) = mpsc::unbounded_channel::<Box<dyn FnOnce() + Send>>();
    let state = Arc::new(ServerState {
        starts,
        agent_config,
        secret: config.secret,
        agent_slot: tokio::sync::Mutex::new(AgentSlot::Down),
        boot_gen: AtomicU64::new(0),
    });

    let app = Router::new()
        .route("/ws", get(ws_handler))
        .with_state(state);

    let listener = TcpListener::bind(config.bind_addr).await?;
    info!("Agent server listening on ws://{}/ws", config.bind_addr);
    info!(
        "Clients should connect with: --remote ws://{}:{}/ws --secret <token>",
        config.bind_addr.ip(),
        config.bind_addr.port()
    );

    let serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    );
    // A thread has the sandbox of the thread that started it. This task runs on the one that applied it, while the
    // runtime's workers, which serve the connections, are older than the sandbox.
    let start_agents = async {
        while let Some(start) = to_start.recv().await {
            start();
        }
    };
    tokio::select! {
        served = serve.into_future() => served?,
        () = start_agents => {}
    }

    Ok(())
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod server_tests;
