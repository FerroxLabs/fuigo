//! Bridge a leader IPC connection into an `AcpClientChannel`.
//!
//! Adapts the leader's raw JSON string channels into the typed ACP channel interface.
//! Reuses `ClientSideConnection` from `agent_client_protocol` for JSON-RPC ser/deser.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::thread;

use anyhow::Result;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, simplex};
use tokio::sync::{Mutex as TokioMutex, mpsc, watch};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tokio_util::sync::CancellationToken;

use agent_client_protocol as acp;
use fuigo_acp_lib::{
    AcpClientChannel, AcpGatewayReceiver, AcpGatewaySender, AcpResult, LineBufferedRead,
    acp_channels,
};
pub use fuigo_shell::leader::ConnectionStatus;
use fuigo_shell::leader::protocol::{LeaderService, PAGER_REPLAY_META};
use fuigo_shell::leader::{
    ClientXpeer, LeaderConnection, LeaderMachinePeer, LeaderReconnector, ReconnectPolicy,
    ServerXpeer, serve_machine_request,
};

pub(super) type MachineOwners = std::collections::BTreeMap<String, bool>;

struct MachineBridge {
    peer: LeaderMachinePeer,
    packets: mpsc::Receiver<Option<ServerXpeer>>,
    generation: Option<u64>,
    service: Option<CancellationToken>,
    last_request: Option<u64>,
    reported: MachineOwners,
    /// While serving: the pager-side directory the link's routes land in.
    leader: Option<LeaderService>,
}

impl Drop for MachineBridge {
    fn drop(&mut self) {
        if let Some(service) = self.service.take() {
            service.cancel();
        }
    }
}

impl MachineBridge {
    async fn start(peer: LeaderMachinePeer) -> Option<Self> {
        Some(Self {
            packets: peer.probe().await.ok()?,
            peer,
            generation: None,
            service: None,
            last_request: None,
            reported: MachineOwners::new(),
            leader: None,
        })
    }

    async fn report(&mut self, current: MachineOwners) {
        let Some(generation) = self.generation else {
            return;
        };
        for (session, &auto_answer) in &current {
            if self.reported.get(session) != Some(&auto_answer) {
                let _ = self
                    .peer
                    .send(ClientXpeer::Owner {
                        generation,
                        session: session.clone(),
                        on: true,
                        auto_answer,
                    })
                    .await;
            }
        }
        for session in self.reported.keys() {
            if !current.contains_key(session) {
                let _ = self
                    .peer
                    .send(ClientXpeer::Owner {
                        generation,
                        session: session.clone(),
                        on: false,
                        auto_answer: false,
                    })
                    .await;
            }
        }
        self.reported = current;
    }
}

enum MachineIn {
    Leader(Option<ServerXpeer>),
    Forward(ClientXpeer),
}

async fn machine_packet(machine: &mut Option<MachineBridge>) -> MachineIn {
    match machine {
        Some(MachineBridge {
            packets,
            leader: Some(service),
            ..
        }) => tokio::select! {
            packet = packets.recv() => MachineIn::Leader(packet.flatten()),
            packet = service.next_packet() => MachineIn::Forward(packet),
        },
        Some(active) => MachineIn::Leader(active.packets.recv().await.flatten()),
        None => std::future::pending().await,
    }
}

async fn machine_owners_changed(owners: &mut Option<watch::Receiver<MachineOwners>>) -> bool {
    match owners {
        Some(active) => active.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

const MAX_BUF: usize = 8 * 1024 * 1024;

pub struct LeaderBridge {
    pub channel: AcpClientChannel,
    pub cancel: CancellationToken,
    pub thread_handle: thread::JoinHandle<Result<()>>,
}

/// How [`forward_outbound_line`] resolved one outbound line.
#[derive(Debug, PartialEq, Eq)]
enum ForwardOutcome {
    Sent,
    /// The connection the line was composed for died and a new one replaced it; the line was dropped.
    DroppedStale,
    Cancelled,
}

/// Send one outbound line to the (swappable) leader tx.
///
/// A failed send means the connection is dead.
/// The line is held (blocking the lines queued behind it) until the reader task installs a fresh tx, then dropped.
/// Replaying it would be worse: a stale `session/load` re-delivered on the new connection triggers a second full replay into the same reload window.
/// That duplicates the transcript; the reconnect re-init re-establishes state explicitly instead.
///
/// Scoping is by FIRST OBSERVED send failure, a best-effort heuristic.
/// A pre-disconnect line whose first send happens after the swap never fails and goes out on the new connection.
/// Lines queued behind a held one are forwarded post-swap regardless of when they were composed.
#[cfg(test)]
async fn forward_outbound_line(
    leader_tx: &TokioMutex<mpsc::UnboundedSender<String>>,
    cancel: &CancellationToken,
    pending: String,
) -> ForwardOutcome {
    forward_outbound_line_tracked(leader_tx, cancel, pending, None).await
}

/// [`forward_outbound_line`] that also records a sent REQUEST in `inflight`. The record is made
/// while the tx lock is held, so it is atomic with the send: the reader's drain at the connection swap (under the same
/// lock) sees exactly the requests that went to the old connection.
async fn forward_outbound_line_tracked(
    leader_tx: &TokioMutex<mpsc::UnboundedSender<String>>,
    cancel: &CancellationToken,
    mut pending: String,
    inflight: Option<&InflightRequests>,
) -> ForwardOutcome {
    let request_id = inflight.and_then(|_| request_id_of(&pending));
    let mut failed_on: Option<mpsc::UnboundedSender<String>> = None;
    loop {
        {
            let tx = leader_tx.lock().await;
            if let Some(ref dead) = failed_on
                && !tx.same_channel(dead)
            {
                return ForwardOutcome::DroppedStale;
            }
            pending = match tx.send(pending) {
                Ok(()) => {
                    if let (Some(inflight), Some(id)) = (inflight, request_id) {
                        inflight.record(id);
                    }
                    return ForwardOutcome::Sent;
                }
                Err(mpsc::error::SendError(returned)) => returned,
            };
            if failed_on.is_none() {
                failed_on = Some(tx.clone());
            }
        }
        tracing::debug!("Writer send failed; holding line until the reconnect swap");
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return ForwardOutcome::Cancelled,
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
        }
    }
}

/// What a request dropped as stale gets back instead of silence (P152).
pub(crate) const STALE_REQUEST_ERROR_MESSAGE: &str =
    "The Fuigo leader restarted before this request reached it, so nothing was sent. Try again.";

/// The JSON-RPC error response for a REQUEST line the writer dropped as stale, or `None` for a notification or a
/// response. The request never reached any leader; without an answer the caller's `acp_send` would
/// wait forever and a prompt would vanish with no response and no error. The reader injects this line so the pending
/// call fails with a message the user can act on.
fn stale_request_failure_line(line: &str) -> Option<String> {
    let json = serde_json::from_str::<serde_json::Value>(line).ok()?;
    let id = json.get("id").filter(|id| !id.is_null())?;
    json.get("method")?;
    Some(
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32603, "message": STALE_REQUEST_ERROR_MESSAGE },
        })
        .to_string(),
    )
}

/// What a request sent to a leader connection that then died gets back instead of silence.
pub(crate) const LOST_REQUEST_ERROR_MESSAGE: &str = "The connection to the Fuigo leader was lost before this request was answered, \
     so it may not have run. Try again.";

/// Whether a prompt error is one the bridge synthesized for a request the leader connection lost (P152). The pager
/// shows these even for a queued prompt that never became the running turn.
pub(crate) fn is_transport_loss_error(message: &str) -> bool {
    message.contains(STALE_REQUEST_ERROR_MESSAGE) || message.contains(LOST_REQUEST_ERROR_MESSAGE)
}

/// The canonical id (`serde_json` text) of a JSON-RPC REQUEST line, or `None` for a notification or a response.
fn request_id_of(line: &str) -> Option<String> {
    let json = serde_json::from_str::<serde_json::Value>(line).ok()?;
    json.get("method")?;
    json.get("id")
        .filter(|id| !id.is_null())
        .map(|id| id.to_string())
}

/// The error answer for a request (by canonical id) that the dead connection will never answer.
fn lost_request_failure_line(id: &str) -> Option<String> {
    let id = serde_json::from_str::<serde_json::Value>(id).ok()?;
    Some(
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32603, "message": LOST_REQUEST_ERROR_MESSAGE },
        })
        .to_string(),
    )
}

/// Requests sent to the current leader connection that it has not answered yet. A request the
/// forwarding stage accepted can still die with the connection (the IPC adapter or the socket write fails after the
/// hand-off); when the connection ends, every such request is answered with an error so its caller fails visibly.
#[derive(Default)]
struct InflightRequests(std::sync::Mutex<std::collections::HashSet<String>>);

impl InflightRequests {
    fn record(&self, id: String) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id);
    }
    /// Forget the request a leader RESPONSE line answers. Requests and notifications from the leader are ignored.
    fn note_leader_line(&self, line: &str) -> Option<String> {
        let mut set = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if set.is_empty() {
            return None;
        }
        #[derive(serde::Deserialize)]
        struct Head {
            id: Option<serde_json::Value>,
            method: Option<serde::de::IgnoredAny>,
        }
        if let Ok(Head {
            id: Some(id),
            method: None,
        }) = serde_json::from_str::<Head>(line)
        {
            let id = id.to_string();
            set.remove(&id);
            return Some(id);
        }
        None
    }
    /// The error answers for every unanswered request, which are forgotten.
    fn fail_all(&self) -> Vec<String> {
        let mut set = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set.drain()
            .filter_map(|id| lost_request_failure_line(&id))
            .collect()
    }
}

type ReplayAck = tokio::sync::oneshot::Receiver<AcpResult<()>>;
pub(crate) const BUFFERED_LOAD_UPDATE: &str = "fuigo/pager/buffered_load_update";
const ABANDON_LOAD: &str = "fuigo/pager/abandon_load";

pub(crate) fn abandon_load(tx: &fuigo_acp_lib::AcpAgentTx, session_id: &acp::SessionId) {
    if let Ok(params) = serde_json::value::to_raw_value(session_id) {
        AcpGatewaySender::<acp::ClientSide>::new(tx.clone())
            .forward_fire_and_forget(acp::ExtNotification::new(ABANDON_LOAD, params.into()));
    }
}

struct PendingReplay {
    session_id: String,
    last_update: Option<ReplayAck>,
    replayed: HashSet<String>,
    finished_tools: HashSet<acp::ToolCallId>,
    live: Vec<(Option<String>, String)>,
}

impl PendingReplay {
    fn new(session_id: String) -> Self {
        Self {
            session_id,
            last_update: None,
            replayed: HashSet::new(),
            finished_tools: HashSet::new(),
            live: Vec::new(),
        }
    }

    fn forward_live(self, gateway: &AcpGatewaySender<acp::AgentSide>) {
        let mut seen = self.replayed;
        for (event_id, line) in self.live {
            if event_id.is_none_or(|id| seen.insert(id))
                && (self.finished_tools.is_empty()
                    || !serde_json::from_str::<LoadUpdate<'_>>(&line)
                        .ok()
                        .and_then(decode_load_update)
                        .and_then(|update| update.tool_call().map(|(id, _)| id.clone()))
                        .is_some_and(|id| self.finished_tools.contains(&id)))
                && let Ok(params) = serde_json::value::RawValue::from_string(line)
            {
                gateway.forward_fire_and_forget(acp::ExtNotification::new(
                    BUFFERED_LOAD_UPDATE,
                    params.into(),
                ));
            }
        }
    }
}

#[derive(serde::Deserialize)]
struct LoadUpdate<'a> {
    method: &'a str,
    id: Option<serde::de::IgnoredAny>,
    #[serde(borrow)]
    params: &'a serde_json::value::RawValue,
}

#[allow(clippy::large_enum_variant)]
enum TranscriptUpdate {
    Standard(acp::SessionNotification),
    Extension(acp::ExtNotification),
}

impl TranscriptUpdate {
    fn tool_call(&self) -> Option<(&acp::ToolCallId, bool)> {
        let Self::Standard(request) = self else {
            return None;
        };
        use acp::ToolCallStatus::{Completed, Failed};
        match &request.update {
            acp::SessionUpdate::ToolCall(call) => Some((
                &call.tool_call_id,
                matches!(call.status, Completed | Failed),
            )),
            acp::SessionUpdate::ToolCallUpdate(update) => Some((&update.tool_call_id, false)),
            _ => None,
        }
    }
}

fn decode_load_update(update: LoadUpdate<'_>) -> Option<TranscriptUpdate> {
    let method = update.method.strip_prefix('_').unwrap_or(update.method);
    if method == acp::CLIENT_METHOD_NAMES.session_update {
        serde_json::from_str(update.params.get())
            .ok()
            .map(TranscriptUpdate::Standard)
    } else if super::is_session_update_ext_method(method) {
        Some(TranscriptUpdate::Extension(acp::ExtNotification::new(
            method.to_owned(),
            Arc::from(update.params.to_owned()),
        )))
    } else {
        None
    }
}

pub(crate) fn decode_buffered_load_update(line: &str) -> Option<fuigo_acp_lib::AcpClientMessage> {
    let update = serde_json::from_str::<LoadUpdate<'_>>(line).ok()?;
    Some(match decode_load_update(update)? {
        TranscriptUpdate::Standard(request) => fuigo_acp_lib::AcpArgs {
            request,
            response_tx: tokio::sync::oneshot::channel().0,
        }
        .into(),
        TranscriptUpdate::Extension(request) => fuigo_acp_lib::AcpArgs {
            request,
            response_tx: tokio::sync::oneshot::channel().0,
        }
        .into(),
    })
}

/// The leader's reconnect tokens, kept in memory only (never written to disk or logged; stripped from every line before the
/// app sees it). The leader issues one to the client that drives a session, in the `_meta` of the `session/new` or
/// owning-`session/load` response. After a leader reconnect the pager's reload of that session presents it, so the
/// departed driver (and not whichever local program loads first) takes the driver role back within the leader's grace window.
/// A token is presented on every load of its session: outside a grace window the leader ignores it and strips it.
#[derive(Default)]
struct ReconnectTokens {
    by_session: std::collections::HashMap<String, String>,
    attached: std::collections::HashSet<String>,
    /// Canonical ids of in-flight `session/new` requests.
    new_reqs: std::collections::HashSet<String>,
    /// In-flight `session/load` / `session/resume` requests: canonical id to session id.
    load_reqs: std::collections::HashMap<String, String>,
    replays: HashMap<String, PendingReplay>,
}

impl ReconnectTokens {
    /// Pager to leader. Returns the line to send instead when it needed the token added.
    fn on_outbound(&mut self, line: &str) -> Option<String> {
        if !(line.contains("session/load")
            || line.contains("session/resume")
            || line.contains("session/new"))
        {
            return None;
        }
        let mut json = serde_json::from_str::<serde_json::Value>(line).ok()?;
        let id = json.get("id").filter(|id| !id.is_null())?.to_string();
        match json.get("method")?.as_str()? {
            "session/new" => {
                self.new_reqs.insert(id);
                None
            }
            "session/load" | "session/resume" => {
                let session_id = json.get("params")?.get("sessionId")?.as_str()?.to_owned();
                let pager_replay = json["method"] == "session/load"
                    && json["params"]["_meta"][PAGER_REPLAY_META] == true;
                let token = self.by_session.get(&session_id).cloned();
                self.load_reqs.insert(id.clone(), session_id.clone());
                if !pager_replay && token.is_none() {
                    return None;
                }
                let params = json.get_mut("params")?.as_object_mut()?;
                let meta = params
                    .entry("_meta")
                    .or_insert_with(|| serde_json::json!({}))
                    .as_object_mut()?;
                if pager_replay {
                    self.replays
                        .retain(|_, replay| replay.session_id != session_id);
                    self.replays
                        .insert(id.clone(), PendingReplay::new(session_id));
                    meta.insert(PAGER_REPLAY_META.into(), id.into());
                }
                if let Some(token) = token {
                    meta.insert(
                        fuigo_shell::leader::protocol::LEADER_RECONNECT_TOKEN_KEY.into(),
                        token.into(),
                    );
                }
                Some(json.to_string())
            }
            _ => None,
        }
    }

    fn abandon_load(&mut self, line: &str) -> bool {
        if line.contains(ABANDON_LOAD)
            && let Ok(update) = serde_json::from_str::<LoadUpdate<'_>>(line)
            && update.method.strip_prefix('_') == Some(ABANDON_LOAD)
            && let Ok(session_id) = serde_json::from_str::<String>(update.params.get())
        {
            self.replays
                .retain(|_, replay| replay.session_id != session_id);
            return true;
        }
        false
    }

    fn route_load_update(
        &mut self,
        gateway: &AcpGatewaySender<acp::AgentSide>,
        line: &str,
    ) -> bool {
        if self.replays.is_empty() && !line.contains(PAGER_REPLAY_META) {
            return false;
        }
        let Ok(update) = serde_json::from_str::<LoadUpdate<'_>>(line) else {
            return false;
        };
        let method = update.method.strip_prefix('_').unwrap_or(update.method);
        if update.id.is_some()
            || !(method == acp::CLIENT_METHOD_NAMES.session_update
                || super::is_session_update_ext_method(method))
        {
            return false;
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Params {
            session_id: String,
            #[serde(rename = "_meta")]
            meta: Option<Meta>,
        }
        #[derive(Default, serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Meta {
            #[serde(default)]
            is_replay: bool,
            #[serde(rename = "fuigo/leaderClientId")]
            target: Option<u64>,
            #[serde(rename = "fuigo/pagerReplay")]
            replay_id: Option<String>,
            event_id: Option<String>,
        }
        let Ok(params) = serde_json::from_str::<Params>(update.params.get()) else {
            return false;
        };
        let meta = params.meta.unwrap_or_default();
        let replay = if let Some(id) = meta.replay_id.as_deref() {
            self.replays
                .get_mut(id)
                .filter(|r| r.session_id == params.session_id)
        } else {
            self.replays
                .values_mut()
                .find(|r| r.session_id == params.session_id)
        };
        let Some(replay) = replay else {
            return meta.replay_id.is_some();
        };
        if meta.replay_id.is_some() || meta.is_replay || meta.target.is_some() {
            let Some(update) = decode_load_update(update) else {
                return false;
            };
            if let Some((id, true)) = update.tool_call() {
                replay.finished_tools.insert(id.clone());
            }
            // The pager must see this update before the matching load reply can leave the bridge.
            replay.last_update = Some(match update {
                TranscriptUpdate::Standard(request) => gateway.forward_with_completion(request),
                TranscriptUpdate::Extension(request) => gateway.forward_with_completion(request),
            });
            replay.replayed.extend(meta.event_id);
        } else {
            replay.live.push((meta.event_id, line.to_owned()));
        }
        true
    }

    /// Leader to pager. Takes a token out of a response (remembering it for its session) and returns the line without it.
    fn on_inbound(&mut self, line: &str) -> Option<String> {
        let key = fuigo_shell::leader::protocol::LEADER_RECONNECT_TOKEN_KEY;
        let has_token = line.contains(key);
        if !has_token && self.new_reqs.is_empty() && self.load_reqs.is_empty() {
            return None;
        }
        let mut json = serde_json::from_str::<serde_json::Value>(line).ok()?;
        if json.get("method").is_some() {
            return None;
        }
        let id = json.get("id").filter(|id| !id.is_null())?.to_string();
        let session_id = if self.new_reqs.remove(&id) {
            json.get("result")?
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        } else {
            self.load_reqs.remove(&id)
        };
        if !has_token {
            return None;
        }
        let meta = json.get_mut("result")?.get_mut("_meta")?.as_object_mut()?;
        let token = meta.remove(key)?;
        let meta_empty = meta.is_empty();
        if meta_empty {
            json.get_mut("result")?.as_object_mut()?.remove("_meta");
        }
        if let (Some(session_id), Some(token)) = (session_id, token.as_str()) {
            self.attached.insert(session_id.clone());
            self.by_session.insert(session_id, token.to_owned());
        }
        Some(json.to_string())
    }

    /// Leader to pager. A token handed over outside any response (a queued window promoted to owner): remembers it for its
    /// session. True when the line was such a notice, which the app must not see.
    fn on_owner_token(&mut self, line: &str) -> bool {
        if !line.contains(fuigo_shell::leader::protocol::LEADER_OWNER_TOKEN_METHOD) {
            return false;
        }
        let Ok(json) = serde_json::from_str::<serde_json::Value>(line) else {
            return false;
        };
        if json.get("id").is_some()
            || json.get("method").and_then(|m| m.as_str())
                != Some(fuigo_shell::leader::protocol::LEADER_OWNER_TOKEN_METHOD)
        {
            return false;
        }
        let params = json.get("params");
        let session_id = params
            .and_then(|p| p.get("sessionId"))
            .and_then(|v| v.as_str());
        let token = params
            .and_then(|p| p.get("_meta"))
            .and_then(|m| m.get(fuigo_shell::leader::protocol::LEADER_RECONNECT_TOKEN_KEY))
            .and_then(|v| v.as_str());
        if let (Some(session_id), Some(token)) = (session_id, token) {
            self.attached.insert(session_id.to_owned());
            self.by_session
                .insert(session_id.to_owned(), token.to_owned());
        }
        true
    }

    /// The connection was replaced: its in-flight requests will never be answered.
    fn connection_replaced(&mut self) {
        self.new_reqs.clear();
        self.load_reqs.clear();
        self.replays.clear();
        self.attached.clear();
    }
}

/// Version-mismatch notice as leaders before the `_`-prefix fix sent it.
const LEGACY_VERSION_MISMATCH_METHOD: &str = "fuigo/leader/version_mismatch";
const VERSION_MISMATCH_METHOD: &str = "_fuigo/leader/version_mismatch";

/// Rewrite a legacy leader's bare `fuigo/leader/version_mismatch` notification to the `_`-prefixed ACP ext name.
///
/// `ClientSideConnection` only decodes a custom notification that carries the `_` prefix (it strips it, so handlers see `fuigo/...`)
/// and rejects a bare one as method-not-found.
/// Older leaders sent the bare name, so against them the version-mismatch notice (the one that matters most when the leader is old) never reached a handler.
/// Only a request-less line with exactly that method is touched; every other line passes through byte-for-byte.
fn normalize_legacy_leader_line(line: String) -> String {
    if !line.contains(LEGACY_VERSION_MISMATCH_METHOD) {
        return line;
    }
    let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&line) else {
        return line;
    };
    let is_legacy_notification = json.get("id").is_none()
        && json.get("method").and_then(|m| m.as_str()) == Some(LEGACY_VERSION_MISMATCH_METHOD);
    if !is_legacy_notification {
        return line;
    }
    json["method"] = serde_json::Value::String(VERSION_MISMATCH_METHOD.to_string());
    json.to_string()
}

/// Bridge a `LeaderConnection` into an `AcpClientChannel`.
///
/// When `reconnector` is `Some`, the bridge automatically attempts to reconnect on leader disconnect using the given `policy`.
/// On reconnection failure (or if `reconnector` is `None`), the cancel token fires so the caller can exit.
pub fn bridge_leader_connection(
    conn: LeaderConnection,
    cancel: CancellationToken,
    reconnector: Option<LeaderReconnector>,
    policy: ReconnectPolicy,
) -> Result<LeaderBridge> {
    bridge_with_owners(conn, cancel, reconnector, policy, None)
}

pub(super) fn bridge_with_owners(
    conn: LeaderConnection,
    cancel: CancellationToken,
    reconnector: Option<LeaderReconnector>,
    policy: ReconnectPolicy,
    owners: Option<watch::Receiver<MachineOwners>>,
) -> Result<LeaderBridge> {
    let peer = owners.as_ref().map(|_| conn.machine_peer());
    let (leader_tx, leader_rx) = conn.into_channels();
    bridge_channels_with_owners(
        leader_tx,
        leader_rx,
        cancel,
        reconnector,
        policy,
        owners,
        peer,
    )
}

/// Bridge raw IPC channels into an `AcpClientChannel`.
///
/// Spawns a dedicated thread with a `LocalSet` because `ClientSideConnection` uses `spawn_local` internally.
/// On leader disconnect, reconnects via `reconnector` (if provided) or fires the cancel token.
#[cfg(test)]
pub(crate) fn bridge_channels(
    leader_tx: mpsc::UnboundedSender<String>,
    leader_rx: mpsc::UnboundedReceiver<String>,
    cancel: CancellationToken,
    reconnector: Option<LeaderReconnector>,
    policy: ReconnectPolicy,
) -> Result<LeaderBridge> {
    bridge_channels_with_owners(
        leader_tx,
        leader_rx,
        cancel,
        reconnector,
        policy,
        None,
        None,
    )
}

fn bridge_channels_with_owners(
    leader_tx: mpsc::UnboundedSender<String>,
    leader_rx: mpsc::UnboundedReceiver<String>,
    cancel: CancellationToken,
    reconnector: Option<LeaderReconnector>,
    policy: ReconnectPolicy,
    mut owners: Option<watch::Receiver<MachineOwners>>,
    initial_peer: Option<LeaderMachinePeer>,
) -> Result<LeaderBridge> {
    let (client_channel, agent_channel) = acp_channels();

    let (incoming_read, incoming_write) = simplex(MAX_BUF);
    let (outgoing_read, outgoing_write) = simplex(MAX_BUF);

    let bridge_cancel = cancel.clone();
    let thread_handle = thread::Builder::new()
        .name("pager-leader-bridge".into())
        .spawn(move || -> Result<()> {
            let mut builder = tokio::runtime::Builder::new_current_thread();
            let rt = fuigo_tty_utils::runtime::apply_blocking_pool(builder.enable_all()).build()?;
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                let leader_tx_shared = Arc::new(TokioMutex::new(leader_tx));
                // P152: answers the writer synthesizes for requests it dropped as stale, delivered by the reader.
                let (inject_tx, mut inject_rx) = mpsc::unbounded_channel::<String>();
                let inflight = std::rc::Rc::new(InflightRequests::default());
                let inflight_r = inflight.clone();
                let tokens = std::rc::Rc::new(std::cell::RefCell::new(ReconnectTokens::default()));
                let tokens_r = tokens.clone();
                // The writer notes what a reconnect must register with (previews turned on after connect)
                let reconnector = reconnector.map(std::rc::Rc::new);
                let reconnector_w = reconnector.clone();

                // Reader: forwards leader IPC lines into the incoming simplex pipe read by ClientSideConnection
                let cancel_r = bridge_cancel.clone();
                let leader_tx_for_reader = leader_tx_shared.clone();
                let inject_tx_r = inject_tx.clone();
                let replay_gateway = AcpGatewaySender::new(agent_channel.tx.clone());
                let reader_task = tokio::task::spawn_local(async move {
                    let mut incoming_write = incoming_write;
                    let mut leader_rx = leader_rx;
                    let mut machine = if let Some(peer) = initial_peer { MachineBridge::start(peer).await } else { None };
                    let mut service_tasks = tokio::task::JoinSet::new();
                    loop {
                        tokio::select! {
                            biased;
                            _ = cancel_r.cancelled() => break,
                            Some(answer) = inject_rx.recv() => {
                                if incoming_write.write_all(answer.as_bytes()).await.is_err()
                                    || incoming_write.write_all(b"\n").await.is_err()
                                {
                                    break;
                                }
                            }
                            _ = service_tasks.join_next(), if !service_tasks.is_empty() => {}
                            changed = machine_owners_changed(&mut owners) => {
                                if !changed {
                                    owners = None;
                                }
                            }
                            msg = machine_packet(&mut machine) => {
                                let msg = match msg {
                                    MachineIn::Forward(packet) => {
                                        if let Some(active) = &machine { let _ = active.peer.send(packet).await; }
                                        continue;
                                    }
                                    MachineIn::Leader(msg) => msg,
                                };
                                if let Some(active) = &mut machine {
                                    match msg {
                                        Some(ServerXpeer::Ready { generation, .. }) => {
                                            active.generation = Some(generation);
                                            let _ = active.peer.send(ClientXpeer::OfferService { generation }).await;
                                        }
                                        Some(ServerXpeer::Serve { generation, host }) => {
                                            if active.service.is_none() {
                                                active.service = Some(CancellationToken::new());
                                                active.last_request = None;
                                                active.leader = Some(LeaderService::start(generation, host));
                                            }
                                        }
                                        Some(ServerXpeer::StopServing { .. }) => {
                                            if let Some(service) = active.service.take() { service.cancel(); }
                                            active.leader = None;
                                        }
                                        Some(ServerXpeer::Result { generation, id, reply }) => {
                                            if let Some(leader) = &mut active.leader { leader.result(generation, id, reply); }
                                        }
                                        Some(packet @ (ServerXpeer::Check { id, .. } | ServerXpeer::Outbound { id, .. })) if service_tasks.len() < 64 && active.last_request.is_none_or(|last| id > last) => {
                                            if let Some(service) = active.service.clone() {
                                                active.last_request = Some(id);
                                                let peer = active.peer.clone();
                                                let serving = active.leader.as_ref().map(LeaderService::directory);
                                                service_tasks.spawn_local(async move {
                                                    let answer = async move {
                                                        match serving {
                                                            Some(serving) => serving.serve(packet).await,
                                                            None => serve_machine_request(packet).await,
                                                        }
                                                    };
                                                    tokio::select! {
                                                        _ = service.cancelled() => {}
                                                        response = tokio::time::timeout(std::time::Duration::from_secs(3), answer) => {
                                                            if let Ok(Some(packet)) = response { let _ = peer.send(packet).await; }
                                                        }
                                                    }
                                                });
                                            }
                                        }
                                        Some(_) => {}
                                        None => machine = None,
                                    }
                                }
                            }
                            msg = leader_rx.recv() => {
                                match msg {
                                    Some(json_line) => {
                                        let response_id = inflight_r.note_leader_line(&json_line);
                                        if tokens_r.borrow_mut().route_load_update(&replay_gateway, &json_line) {
                                            continue;
                                        }
                                        let is_owner_token = tokens_r.borrow_mut().on_owner_token(&json_line);
                                        if !is_owner_token {
                                            let json_line = tokens_r.borrow_mut().on_inbound(&json_line).unwrap_or(json_line);
                                            let json_line = normalize_legacy_leader_line(json_line);
                                            let replay = response_id
                                                .and_then(|id| tokens_r.borrow_mut().replays.remove(&id));
                                            if let Some(mut replay) = replay {
                                                let last_update = replay.last_update.take();
                                                replay.forward_live(&replay_gateway);
                                                if let Some(mut ack) = last_update
                                                    && matches!(ack.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty))
                                                {
                                                    let inject = inject_tx_r.clone();
                                                    tokio::task::spawn_local(async move {
                                                        let _ = ack.await;
                                                        let _ = inject.send(json_line);
                                                    });
                                                    continue;
                                                }
                                            }
                                            if incoming_write.write_all(json_line.as_bytes()).await.is_err()
                                                || incoming_write.write_all(b"\n").await.is_err()
                                            {
                                                break;
                                            }
                                        }
                                    }
                                    None => {
                                        tracing::warn!("Leader connection closed");
                                        // P152: the dead connection answers nothing more; fail what it
                                        // still owed now, so no caller waits forever on a lost prompt.
                                        let mut write_failed = false;
                                        for answer in inflight_r.fail_all() {
                                            if incoming_write.write_all(answer.as_bytes()).await.is_err()
                                                || incoming_write.write_all(b"\n").await.is_err()
                                            {
                                                write_failed = true;
                                                break;
                                            }
                                        }
                                        if write_failed {
                                            break;
                                        }

                                        if let Some(ref reconnector) = reconnector {
                                            tracing::info!("Attempting to reconnect to leader...");
                                            machine = None;
                                            match reconnector.reconnect_connection(policy, &cancel_r).await {
                                                Ok(conn) => {
                                                    tracing::info!("Reconnected to leader IPC");
                                                    if owners.is_some() {
                                                        machine = MachineBridge::start(conn.machine_peer()).await;
                                                    }
                                                    let (new_tx, new_rx) = conn.into_channels();
                                                    leader_rx = new_rx;
                                                    tokens_r.borrow_mut().connection_replaced();
                                                    // Swap and drain under one lock: a request recorded before this
                                                    // point went to the old connection (P152).
                                                    let owed = {
                                                        let mut tx = leader_tx_for_reader.lock().await;
                                                        *tx = new_tx;
                                                        inflight_r.fail_all()
                                                    };
                                                    for answer in owed {
                                                        let _ = inject_tx_r.send(answer);
                                                    }
                                                    // Swap first, notify second; see `LeaderReconnector::notify_connected`
                                                    reconnector.notify_connected();
                                                    continue;
                                                }
                                                Err(e) => {
                                                    tracing::error!(error = %e, "Failed to reconnect to leader");
                                                    cancel_r.cancel();
                                                    break;
                                                }
                                            }
                                        } else {
                                            cancel_r.cancel();
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        if let (Some(active), Some(owners)) = (&mut machine, &owners) {
                            let current = {
                                let tokens = tokens_r.borrow();
                                owners.borrow().iter().filter(|(session, _)| tokens.attached.contains(*session))
                                    .map(|(session, &auto)| (session.clone(), auto)).collect()
                            };
                            active.report(current).await;
                        }
                    }
                });

                // Writer: forwards ClientSideConnection output from the outgoing simplex pipe to leader IPC
                let cancel_w = bridge_cancel.clone();
                let leader_tx_for_writer = leader_tx_shared;
                let writer_task = tokio::task::spawn_local(async move {
                    let mut reader = BufReader::new(outgoing_read);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        tokio::select! {
                            biased;
                            _ = cancel_w.cancelled() => break,
                            result = reader.read_line(&mut line) => {
                                match result {
                                    Ok(0) => break,
                                    Ok(_) => {
                                        let pending = line.trim_end();
                                        if pending.is_empty() {
                                            continue;
                                        }
                                        if tokens.borrow_mut().abandon_load(pending) {
                                            continue;
                                        }
                                        if let Some(reconnector) = &reconnector_w {
                                            reconnector.note_outbound(pending);
                                        }
                                        let outbound = tokens.borrow_mut().on_outbound(pending).unwrap_or_else(|| pending.to_string());
                                        match forward_outbound_line_tracked(
                                            &leader_tx_for_writer,
                                            &cancel_w,
                                            outbound,
                                            Some(&*inflight),
                                        )
                                        .await
                                        {
                                            ForwardOutcome::Sent => {}
                                            ForwardOutcome::DroppedStale => {
                                                // Unified-log marker: this drop is deliberate
                                                // Replaying a stale `session/load` would double-replay the transcript
                                                // But the drop can eat one-shot notifications like `session/cancel`, a known stuck-cancel failure
                                                // Record WHAT was dropped so the next investigation sees it in the unified log
                                                let method = serde_json::from_str::<serde_json::Value>(pending)
                                                    .ok()
                                                    .and_then(|j| {
                                                        j.get("method").and_then(|m| m.as_str()).map(str::to_owned)
                                                    });
                                                crate::unified_log::warn(
                                                    "leader.ipc.outbound_dropped_stale",
                                                    None,
                                                    Some(serde_json::json!({
                                                        "method": method,
                                                        "len": pending.len(),
                                                    })),
                                                );
                                                tracing::debug!(
                                                    "Dropped outbound line composed for a replaced leader connection"
                                                );
                                                // P152: a dropped REQUEST is answered with an error, never left pending.
                                                if let Some(answer) = stale_request_failure_line(pending) {
                                                    let _ = inject_tx.send(answer);
                                                }
                                            }
                                            ForwardOutcome::Cancelled => break,
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                        }
                    }
                });

                // Wire ClientSideConnection for JSON-RPC ser/deser.
                let gw_tx = AcpGatewaySender::new(agent_channel.tx).with_tracing(true);
                let incoming = LineBufferedRead::spawn_local(incoming_read.compat());
                let (conn, handle_io) = acp::ClientSideConnection::new(
                    gw_tx,
                    outgoing_write.compat_write(),
                    incoming,
                    |fut| { tokio::task::spawn_local(fut); },
                );
                let gw_rx = AcpGatewayReceiver::new(agent_channel.rx, conn).with_tracing(true);
                tokio::task::spawn_local(handle_io);
                tokio::task::spawn_local(gw_rx.run());
                tokio::task::yield_now().await;

                bridge_cancel.cancelled().await;
                reader_task.abort();
                writer_task.abort();
                Ok(())
            })
        })?;

    Ok(LeaderBridge {
        channel: client_channel,
        cancel,
        thread_handle,
    })
}

/// Test harness: a REAL leader IPC server plus a REAL client connection bridged through the production [`bridge_channels`] (the real ACP decoder).
/// `leader_version` differs from `client_version`, so the leader itself emits its version-mismatch notice on registration.
#[cfg(all(test, unix))]
pub(crate) mod real_leader_harness {
    use super::*;
    use fuigo_shell::leader::{
        ClientCapabilities, ClientMode, LeaderClient, LeaderServerControlState,
        LeaderServerMetadata, ReconnectPolicy, run_leader_server,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    pub(crate) struct RealLeader {
        pub bridge: LeaderBridge,
        pub server_cancel: CancellationToken,
        _dir: tempfile::TempDir,
    }

    impl Drop for RealLeader {
        fn drop(&mut self) {
            self.bridge.cancel.cancel();
            self.server_cancel.cancel();
        }
    }

    pub(crate) async fn bridge_to_real_leader(
        client_version: &str,
        leader_version: &'static str,
    ) -> RealLeader {
        bridge_to_real_leader_as(
            leader_version,
            ClientCapabilities {
                client_version: Some(client_version.to_string()),
                ..Default::default()
            },
        )
        .await
    }

    /// [`bridge_to_real_leader`] for a client that registers with `capabilities` (P142: the TUI's own).
    pub(crate) async fn bridge_to_real_leader_as(
        leader_version: &'static str,
        capabilities: ClientCapabilities,
    ) -> RealLeader {
        let dir = tempfile::TempDir::new().unwrap();
        let sock = dir.path().join("leader.sock");
        let (acp_tx, _acp_rx) = mpsc::unbounded_channel::<String>();
        let (_response_tx, response_rx) = mpsc::unbounded_channel::<String>();
        let server_cancel = CancellationToken::new();
        let control_state = LeaderServerControlState::new(LeaderServerMetadata {
            pid: std::process::id(),
            socket_path: sock.clone(),
            lock_path: sock.with_extension("lock"),
            ws_url_suffix: String::new(),
            leader_binary_version: leader_version.to_string(),
        });
        let server_sock = sock.clone();
        let server_cancel_task = server_cancel.clone();
        tokio::spawn(async move {
            let _ = run_leader_server(
                server_sock,
                acp_tx,
                response_rx,
                server_cancel_task,
                true,
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicBool::new(false)),
                fuigo_shell::agent::activity::AgentActivity::default(),
                tokio::sync::watch::channel(true).1,
                tokio::sync::watch::channel(false).0,
                tokio::sync::watch::channel(fuigo_shell::leader::ShutdownReason::Manual).0,
                Some(leader_version),
                control_state,
            )
            .await;
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while !sock.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(sock.exists(), "leader socket never bound");
        let conn = LeaderClient::connect(sock, "p128-client", ClientMode::Stdio, capabilities)
            .await
            .expect("connect to real leader");
        let (leader_tx, leader_rx) = conn.into_channels();
        let bridge = bridge_channels(
            leader_tx,
            leader_rx,
            CancellationToken::new(),
            None,
            ReconnectPolicy::bounded(),
        )
        .expect("bridge spawn");
        RealLeader {
            bridge,
            server_cancel,
            _dir: dir,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuigo_acp_lib::acp_send;

    /// The production bridge loop (`bridge_channels_with_owners`), not a copy, against a real leader with the machine
    /// handoff on. Gate off (this build's machine switch is off): no machine bridge, nothing served. Gate on: the loop
    /// probes and offers service, starts the serving directory on Serve, forwards the link's route to the leader and
    /// answers its Check (the leader holds the route), carries the leader's Outbound to the tunnel, and carries the other
    /// machine's Inbound to the leader and the leader's Result back.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_real_bridge_serves_its_leaders_inbox_only_behind_the_machine_gate() {
        use fuigo_peer::{Op, Reply};
        use fuigo_shell::leader::protocol::test_support as machine;
        use fuigo_shell::leader::{ClientMode, LeaderClient};
        async fn eventually(check: impl Fn() -> bool) -> bool {
            for _ in 0..200 {
                if check() {
                    return true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            check()
        }
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("leader.sock");
        let leader = machine::machine_leader(socket.clone(), temp.path().join("home"))
            .await
            .expect("leader");
        let _stop = leader.cancel.clone().drop_guard();
        // `bridge_with_owners` without its `LeaderConnection` wrapper (tests connect a `LeaderClient`).
        let bridge = |client: LeaderClient, owners: Option<watch::Receiver<MachineOwners>>| {
            let peer = owners.as_ref().map(|_| client.machine_peer());
            let (leader_tx, leader_rx) = client.into_channels();
            bridge_channels_with_owners(
                leader_tx,
                leader_rx,
                CancellationToken::new(),
                None,
                ReconnectPolicy::bounded(),
                owners,
                peer,
            )
            .unwrap()
        };
        let connect = || {
            LeaderClient::connect(
                socket.clone(),
                crate::client_identity::PAGER_CLIENT_TYPE,
                ClientMode::Stdio,
                Default::default(),
            )
        };
        // The gate line: feature on, machine switch off -> no owners, so the bridge never probes.
        let wanted =
            super::super::machine_bridge_wanted(crate::client_identity::PAGER_CLIENT_TYPE, true);
        assert!(!wanted, "the machine switch is off in this build");
        let off = bridge(
            connect().await.unwrap(),
            wanted.then(|| watch::channel(MachineOwners::new()).1),
        );
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert!(!machine::serving(), "gate off: the bridge serves nothing");
        off.cancel.cancel();
        // Gate on.
        let (_owners, owners) = watch::channel(MachineOwners::new());
        let on = bridge(connect().await.unwrap(), Some(owners));
        let _on = on.cancel.clone().drop_guard();
        assert!(
            eventually(machine::serving).await,
            "Serve starts the serving directory"
        );
        let route = machine::serving_route().expect("a route in the serving directory");
        assert!(
            eventually(|| leader.routes() == 1).await,
            "Route forwarded and Check answered: the leader holds the route"
        );
        let empty = Some(Reply::List {
            rows: Vec::new(),
            more: false,
        });
        assert_eq!(
            leader.list().await,
            empty,
            "the leader's Outbound reaches the tunnel"
        );
        assert_eq!(route.tunnel_ops(), 1);
        assert_eq!(
            route.inbound(Op::List { page: 0 }).await,
            empty,
            "the other machine's Inbound reaches the leader (no sessions) and its Result comes back"
        );
    }

    #[test]
    fn a_token_handed_over_outside_a_response_is_kept_for_its_session_and_hidden_from_the_app() {
        let key = fuigo_shell::leader::protocol::LEADER_RECONNECT_TOKEN_KEY;
        let method = fuigo_shell::leader::protocol::LEADER_OWNER_TOKEN_METHOD;
        let mut t = ReconnectTokens::default();
        let notice = serde_json::json!({ "jsonrpc": "2.0", "method": method, "params": { "sessionId": "s1", "_meta": { key: "tok-promoted" } } }).to_string();
        assert!(t.on_owner_token(&notice), "consumed, not shown to the app");
        let load = r#"{"jsonrpc":"2.0","id":9,"method":"session/load","params":{"sessionId":"s1","cwd":"/","mcpServers":[]}}"#;
        let sent: serde_json::Value =
            serde_json::from_str(&t.on_outbound(load).expect("token added")).unwrap();
        assert_eq!(sent["params"]["_meta"][key], "tok-promoted");
        assert!(!t.on_owner_token(r#"{"jsonrpc":"2.0","method":"session/update","params":{}}"#));
    }

    #[test]
    fn reconnect_tokens_are_kept_in_memory_presented_on_reload_and_hidden_from_the_app() {
        let key = fuigo_shell::leader::protocol::LEADER_RECONNECT_TOKEN_KEY;
        let mut t = ReconnectTokens::default();
        // session/new: the response's token is stored for the new session and stripped from the line the app sees.
        assert!(
            t.on_outbound(
                r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/tmp"}}"#
            )
            .is_none()
        );
        let resp = format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"sessionId":"s1","_meta":{{"{key}":"tok-a","keep":1}}}}}}"#
        );
        let shown: serde_json::Value =
            serde_json::from_str(&t.on_inbound(&resp).expect("token stripped")).unwrap();
        assert_eq!(shown["result"]["sessionId"], "s1");
        assert_eq!(shown["result"]["_meta"]["keep"], 1);
        assert!(
            shown["result"]["_meta"].get(key).is_none(),
            "the app never sees the token"
        );
        // A reload of that session (after a leader reconnect) presents it; another session's does not.
        let load = r#"{"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"s1","cwd":"/tmp","mcpServers":[]}}"#;
        let sent: serde_json::Value =
            serde_json::from_str(&t.on_outbound(load).expect("token added")).unwrap();
        assert_eq!(sent["params"]["_meta"][key], "tok-a");
        let other = r#"{"jsonrpc":"2.0","id":3,"method":"session/load","params":{"sessionId":"s2","cwd":"/tmp","mcpServers":[]}}"#;
        assert!(
            t.on_outbound(other).is_none(),
            "no token for a session this pager never drove"
        );
        // The reload's response carries a rotated token; it replaces the old one and is stripped.
        let resp =
            format!(r#"{{"jsonrpc":"2.0","id":2,"result":{{"_meta":{{"{key}":"tok-b"}}}}}}"#);
        let shown: serde_json::Value = serde_json::from_str(&t.on_inbound(&resp).unwrap()).unwrap();
        assert!(
            shown["result"].get("_meta").is_none(),
            "an emptied _meta is dropped"
        );
        let sent: serde_json::Value = serde_json::from_str(
            &t.on_outbound(
                r#"{"jsonrpc":"2.0","id":4,"method":"session/load","params":{"sessionId":"s1"}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(sent["params"]["_meta"][key], "tok-b");
        // A foreign load (no token in the response) leaves it alone; unrelated lines pass untouched.
        assert!(
            t.on_inbound(r#"{"jsonrpc":"2.0","id":3,"result":{}}"#)
                .is_none()
        );
        assert!(
            t.on_inbound(r#"{"jsonrpc":"2.0","method":"session/update","params":{}}"#)
                .is_none()
        );
        assert!(
            t.on_outbound(
                r#"{"jsonrpc":"2.0","id":9,"method":"session/prompt","params":{"sessionId":"s1"}}"#
            )
            .is_none()
        );
        t.connection_replaced();
        assert!(t.new_reqs.is_empty() && t.load_reqs.is_empty());
    }

    const OLD_LEADER_LINE: &str = r#"{"jsonrpc":"2.0","method":"fuigo/leader/version_mismatch","params":{"clientVersion":"0.1.157","leaderVersion":"0.1.150"}}"#;

    /// P152: a request the writer drops as stale is answered with an error for the same id, so the
    /// caller's `acp_send` fails visibly; notifications and responses get nothing.
    #[test]
    fn stale_request_failure_line_answers_requests_only() {
        let req = r#"{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{}}"#;
        let answer: serde_json::Value =
            serde_json::from_str(&stale_request_failure_line(req).expect("a request is answered"))
                .unwrap();
        assert_eq!(answer["id"], 7);
        assert_eq!(answer["error"]["code"], -32603);
        assert_eq!(answer["error"]["message"], STALE_REQUEST_ERROR_MESSAGE);
        let str_id = r#"{"jsonrpc":"2.0","id":"a-1","method":"session/load","params":{}}"#;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&stale_request_failure_line(str_id).unwrap())
                .unwrap()["id"],
            "a-1"
        );
        assert!(
            stale_request_failure_line(
                r#"{"jsonrpc":"2.0","method":"session/cancel","params":{}}"#
            )
            .is_none()
        );
        assert!(stale_request_failure_line(r#"{"jsonrpc":"2.0","id":3,"result":{}}"#).is_none());
        assert!(
            stale_request_failure_line(r#"{"jsonrpc":"2.0","id":null,"method":"x"}"#).is_none()
        );
        assert!(stale_request_failure_line("not json").is_none());
    }

    #[test]
    fn normalize_rewrites_legacy_version_mismatch_to_prefixed_method() {
        let out = normalize_legacy_leader_line(OLD_LEADER_LINE.to_string());
        let json: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(json["method"], "_fuigo/leader/version_mismatch");
        assert_eq!(json["params"]["clientVersion"], "0.1.157");
        assert_eq!(json["params"]["leaderVersion"], "0.1.150");
    }

    #[test]
    fn normalize_leaves_every_other_line_byte_identical() {
        for line in [
            r#"{"jsonrpc":"2.0","method":"_fuigo/leader/version_mismatch","params":{}}"#,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s"}}"#,
            // a request (has an id) is not a notification: never rewritten
            r#"{"jsonrpc":"2.0","id":3,"method":"fuigo/leader/version_mismatch","params":{}}"#,
            // the legacy name only inside a payload string
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"text":"fuigo/leader/version_mismatch"}}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
            "not json fuigo/leader/version_mismatch",
        ] {
            assert_eq!(normalize_legacy_leader_line(line.to_string()), line);
        }
    }

    /// P152: a request the forwarding stage accepted is recorded until the leader answers it; when the
    /// connection dies, every unanswered request gets an error for its own id, once.
    #[tokio::test]
    async fn unanswered_requests_are_failed_when_the_connection_dies() {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let shared = TokioMutex::new(tx);
        let cancel = CancellationToken::new();
        let inflight = InflightRequests::default();
        for line in [
            r#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":"b","method":"session/load","params":{}}"#,
            r#"{"jsonrpc":"2.0","method":"session/cancel","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":9,"result":{}}"#,
        ] {
            assert_eq!(
                forward_outbound_line_tracked(&shared, &cancel, line.into(), Some(&inflight)).await,
                ForwardOutcome::Sent
            );
            assert_eq!(rx.recv().await.as_deref(), Some(line));
        }
        // The leader answers request "b"; a leader notification and a leader request change nothing.
        let _ = inflight
            .note_leader_line(r#"{"jsonrpc":"2.0","method":"session/update","params":{"id":1}}"#);
        let _ =
            inflight.note_leader_line(r#"{"jsonrpc":"2.0","id":1,"method":"fs/read","params":{}}"#);
        let _ = inflight.note_leader_line(r#"{"jsonrpc":"2.0","id":"b","result":{}}"#);
        let owed = inflight.fail_all();
        assert_eq!(
            owed.len(),
            1,
            "only the unanswered prompt is owed: {owed:?}"
        );
        let answer: serde_json::Value = serde_json::from_str(&owed[0]).unwrap();
        assert_eq!(answer["id"], 1);
        assert_eq!(answer["error"]["message"], LOST_REQUEST_ERROR_MESSAGE);
        assert!(is_transport_loss_error(
            answer["error"]["message"].as_str().unwrap()
        ));
        assert!(
            inflight.fail_all().is_empty(),
            "each request is failed once"
        );
        // A request whose send never succeeded is not recorded (the stale-drop path answers it instead).
        let (dead_tx, dead_rx) = mpsc::unbounded_channel::<String>();
        drop(dead_rx);
        let dead = TokioMutex::new(dead_tx);
        cancel.cancel();
        let _ = forward_outbound_line_tracked(
            &dead,
            &cancel,
            r#"{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{}}"#.into(),
            Some(&inflight),
        )
        .await;
        assert!(inflight.fail_all().is_empty());
        assert!(is_transport_loss_error(STALE_REQUEST_ERROR_MESSAGE));
        assert!(!is_transport_loss_error(
            "Server error (500): Something went wrong on our side."
        ));
    }

    #[tokio::test]
    async fn forward_outbound_line_delivers_on_live_channel() {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let shared = TokioMutex::new(tx);
        let cancel = CancellationToken::new();

        assert_eq!(
            forward_outbound_line(&shared, &cancel, "hello".into()).await,
            ForwardOutcome::Sent
        );
        assert_eq!(rx.recv().await.as_deref(), Some("hello"));
    }

    /// A line whose send failed is HELD (blocking later lines) until the reader swaps in a fresh tx, then DROPPED.
    /// It is neither discarded at first failure (silent outbound loss) nor replayed onto the new connection.
    /// Replaying a stale `session/load` would double-replay the transcript.
    /// Lines queued behind it flow onto the new connection.
    #[tokio::test]
    async fn forward_outbound_line_drops_stale_line_after_swap_and_sends_next() {
        let (dead_tx, dead_rx) = mpsc::unbounded_channel::<String>();
        drop(dead_rx);
        let shared = Arc::new(TokioMutex::new(dead_tx));
        let cancel = CancellationToken::new();

        let (new_tx, mut new_rx) = mpsc::unbounded_channel::<String>();
        let swapped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let swapper_shared = shared.clone();
        let swapper_swapped = swapped.clone();
        let swapper = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            // Flag BEFORE the swap: a `DroppedStale` return implies the new tx was observed, which happens-after this store
            swapper_swapped.store(true, std::sync::atomic::Ordering::SeqCst);
            *swapper_shared.lock().await = new_tx;
        });

        assert_eq!(
            forward_outbound_line(&shared, &cancel, "stale request".into()).await,
            ForwardOutcome::DroppedStale
        );
        assert!(
            swapped.load(std::sync::atomic::Ordering::SeqCst),
            "the line must be HELD until the swap, not dropped on first failure"
        );
        swapper.await.unwrap();

        assert_eq!(
            forward_outbound_line(&shared, &cancel, "fresh request".into()).await,
            ForwardOutcome::Sent
        );
        assert_eq!(
            new_rx.recv().await.as_deref(),
            Some("fresh request"),
            "the first line on the new connection is the post-swap one"
        );
        assert!(
            new_rx.try_recv().is_err(),
            "the stale line must not be re-delivered onto the new connection"
        );
    }

    #[tokio::test]
    async fn forward_outbound_line_cancellation_exits_retry() {
        let (dead_tx, dead_rx) = mpsc::unbounded_channel::<String>();
        drop(dead_rx);
        let shared = TokioMutex::new(dead_tx);
        let cancel = CancellationToken::new();
        cancel.cancel();

        assert_eq!(
            forward_outbound_line(&shared, &cancel, "x".into()).await,
            ForwardOutcome::Cancelled
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bridge_passes_initialize_round_trip() {
        let cancel = CancellationToken::new();

        let (fake_leader_tx, bridge_leader_rx) = mpsc::unbounded_channel::<String>();
        let (bridge_leader_tx, mut fake_leader_rx) = mpsc::unbounded_channel::<String>();

        let bridge = bridge_channels(
            bridge_leader_tx,
            bridge_leader_rx,
            cancel.clone(),
            None,
            ReconnectPolicy::bounded(),
        )
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let fake_leader = tokio::spawn(async move {
            let msg = fake_leader_rx.recv().await.expect("expected a message");
            let req: serde_json::Value =
                serde_json::from_str(&msg).expect("invalid JSON from bridge");
            let id = req.get("id").expect("missing id").clone();

            let response = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "1",
                    "serverCapabilities": {},
                    "authMethods": []
                }
            });
            fake_leader_tx
                .send(serde_json::to_string(&response).unwrap())
                .unwrap();
        });

        let _resp: acp::InitializeResponse = acp_send(
            acp::InitializeRequest::new(acp::ProtocolVersion::V1).client_capabilities(
                acp::ClientCapabilities::new()
                    .fs(acp::FileSystemCapabilities::new())
                    .terminal(false),
            ),
            &bridge.channel.tx,
        )
        .await
        .expect("initialize should succeed through bridge");

        fake_leader.await.unwrap();
        cancel.cancel();
    }

    #[tokio::test]
    async fn a_load_replays_a_finished_tool_without_reapplying_its_buffered_start() {
        let cancel = CancellationToken::new();
        let (from_leader, leader_rx) = mpsc::unbounded_channel();
        let (leader_tx, mut to_leader) = mpsc::unbounded_channel();
        let bridge = bridge_channels(
            leader_tx,
            leader_rx,
            cancel.clone(),
            None,
            ReconnectPolicy::bounded(),
        )
        .unwrap();
        let mut updates = bridge.channel.rx;
        let load = |session: &str| {
            let tx = bridge.channel.tx.clone();
            let request = acp::LoadSessionRequest::new(
                acp::SessionId::new(session),
                std::env::current_dir().unwrap(),
            )
            .meta(
                serde_json::json!({ (PAGER_REPLAY_META): true })
                    .as_object()
                    .cloned(),
            );
            tokio::spawn(async move { acp_send(request, &tx).await })
        };
        let request_id =
            |line: String| serde_json::from_str::<serde_json::Value>(&line).unwrap()["id"].clone();
        let send = |frame: serde_json::Value| from_leader.send(frame.to_string()).unwrap();
        let row = |event_id: &str, load_id: Option<&serde_json::Value>| {
            let mut frame = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "history",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": event_id },
                    },
                    "_meta": { "eventId": event_id, "isReplay": load_id.is_some() },
                },
            });
            if let Some(id) = load_id {
                frame["params"]["_meta"][PAGER_REPLAY_META] = id.to_string().into();
            }
            frame
        };
        let event_id = |args: &fuigo_acp_lib::AcpArgs<acp::SessionNotification>| {
            args.request.meta.as_ref().unwrap()["eventId"].clone()
        };

        let tool = |event_id, load_id, status, kind, id| {
            let mut frame = row(event_id, load_id);
            frame["params"]["update"] = serde_json::json!({
                "sessionUpdate": kind,
                "toolCallId": id,
                "status": status,
                "title": "Search",
            });
            frame
        };

        let history = load("history");
        let history_id = request_id(to_leader.recv().await.unwrap());
        let other = load("other");
        let other_id = request_id(to_leader.recv().await.unwrap());
        send(row("history-1", Some(&history_id)));
        send(tool("tool-start", None, "pending", "tool_call", "search"));
        send(tool(
            "tool-progress",
            None,
            "in_progress",
            "tool_call_update",
            "search",
        ));
        send(tool(
            "tool-finish",
            None,
            "completed",
            "tool_call_update",
            "search",
        ));
        send(tool(
            "tool-finish",
            Some(&history_id),
            "completed",
            "tool_call",
            "search",
        ));
        send(row("history-3", None));
        send(row("history-2", None));
        send(row("history-2", Some(&history_id)));
        send(serde_json::json!({ "jsonrpc": "2.0", "id": history_id, "result": {} }));
        send(serde_json::json!({ "jsonrpc": "2.0", "id": other_id, "result": {} }));

        tokio::time::timeout(std::time::Duration::from_secs(5), other)
            .await
            .expect("unrelated load must answer while replay is held")
            .unwrap()
            .unwrap();
        assert!(!history.is_finished());
        for expected in ["history-1", "tool-finish", "history-2"] {
            let fuigo_acp_lib::AcpClientMessage::SessionNotification(args) =
                updates.try_recv().expect("queued update")
            else {
                panic!("replay must precede live output");
            };
            assert_eq!(event_id(&args), expected);
            assert!(!history.is_finished());
            let _ = args.response_tx.send(Ok(()));
        }
        let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) =
            updates.try_recv().expect("queued update")
        else {
            panic!("expected buffered live output");
        };
        let Some(fuigo_acp_lib::AcpClientMessage::SessionNotification(args)) =
            decode_buffered_load_update(args.request.params.get())
        else {
            panic!("expected the unique live row");
        };
        assert_eq!(event_id(&args), "history-3");
        tokio::time::timeout(std::time::Duration::from_secs(5), history)
            .await
            .expect("load must answer after the replay is applied")
            .unwrap()
            .unwrap();
        assert!(updates.try_recv().is_err());
        cancel.cancel();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bridge_cancels_on_leader_disconnect_without_reconnector() {
        let cancel = CancellationToken::new();

        let (leader_inbound_tx, bridge_leader_rx) = mpsc::unbounded_channel::<String>();
        let (bridge_leader_tx, _leader_outbound_rx) = mpsc::unbounded_channel::<String>();

        let bridge = bridge_channels(
            bridge_leader_tx,
            bridge_leader_rx,
            cancel.clone(),
            None,
            ReconnectPolicy::bounded(),
        )
        .unwrap();

        drop(leader_inbound_tx);

        tokio::time::timeout(std::time::Duration::from_secs(5), bridge.cancel.cancelled())
            .await
            .expect("bridge should cancel after leader disconnect");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn writer_does_not_break_pipe_on_send_failure() {
        let cancel = CancellationToken::new();

        let (leader_inbound_tx, bridge_leader_rx) = mpsc::unbounded_channel::<String>();
        let (bridge_leader_tx, leader_outbound_rx) = mpsc::unbounded_channel::<String>();

        let bridge = bridge_channels(
            bridge_leader_tx,
            bridge_leader_rx,
            cancel.clone(),
            None,
            ReconnectPolicy::bounded(),
        )
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // Drop the outbound receiver so leader_tx.send() will fail in the writer.
        drop(leader_outbound_rx);

        // Spawn a background task that pushes an outbound ACP request.
        // acp_send blocks for a response that will never arrive (the outbound receiver is dropped)
        // The writer task should survive the failed send rather than breaking the simplex pipe
        let tx = bridge.channel.tx.clone();
        tokio::spawn(async move {
            let _ = acp_send(
                acp::InitializeRequest::new(acp::ProtocolVersion::V1).client_capabilities(
                    acp::ClientCapabilities::new()
                        .fs(acp::FileSystemCapabilities::new())
                        .terminal(false),
                ),
                &tx,
            )
            .await;
        });

        // Give the writer time to hit the send failure and sleep/retry.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        // The bridge should still be alive; the writer must not have broken the pipe by exiting
        assert!(
            !cancel.is_cancelled(),
            "writer should survive send failures (reader not disconnected yet)"
        );

        // Now disconnect the leader fully so the reader triggers cancel.
        drop(leader_inbound_tx);
        tokio::time::timeout(std::time::Duration::from_secs(5), bridge.cancel.cancelled())
            .await
            .expect("bridge should eventually cancel after full disconnect");
    }
}
