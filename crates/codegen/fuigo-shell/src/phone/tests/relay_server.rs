//! The in-process reference relay: test code only (`cfg(test)`, and the pager's tests through `test-support`) (design 3.3, "Reference relay"). It speaks the numbered frames of
//! `W-REMOTE-WIRE.md` over WSS on the compiled fixture origin and admits only synthetic unpadded base64url secrets in
//! the access-token slot; a members token (a JWT) is refused. It records every request it receives for the sentinel
//! checks and has knobs for refusals, closes, counter changes and leases.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    Router,
    body::Bytes,
    extract::{
        Request, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use tokio::sync::mpsc;

use crate::phone::wire::{Endpoint, Frame, Role, Route};

pub const HOST: &str = "relay.fixture.test";
pub const WSS: &str = "wss://relay.fixture.test/v1/remote/ws";
pub const PAGE: &str = "https://page.fixture.test";
const RELAY: Endpoint = [0; 8];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Identity {
    pub sub: uuid::Uuid,
    pub session: [u8; 32],
}

/// One request as received, for the "no credential elsewhere" checks.
#[derive(Clone, Debug)]
pub struct Seen {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

struct Peer {
    identity: Identity,
    role: Role,
    tx: mpsc::UnboundedSender<Message>,
    ready: bool,
    registered: Option<([u8; 16], String)>,
    /// The peer role of a host (W-XPEER §3.1): `None` until 17 [1,1]; ready after 19 with the current K.
    machine: Option<Machine>,
    /// This socket's upgrade carried `Fuigo-XPeer: 1`; without it 17-28 close 1002 (the base relay, a machine role off).
    xpeer: bool,
}

#[derive(Clone, Copy, Default)]
struct Machine {
    ready: bool,
}

#[derive(Default)]
pub struct Shared {
    secrets: Mutex<HashMap<String, Identity>>,
    counters: Mutex<HashMap<uuid::Uuid, u64>>,
    blocked: Mutex<HashMap<uuid::Uuid, Vec<[u8; 32]>>>,
    peers: Mutex<HashMap<Endpoint, Peer>>,
    /// The next upgrades answer this status and error name instead of admitting.
    pub refuse: Mutex<Option<(u16, &'static str)>>,
    /// Lease timing in ms after admission: (deadline, renew), renew 0 for no assignment.
    pub lease: Mutex<(u64, u64)>,
    pub mute_pong: AtomicBool,
    /// Withhold HOST_READY after an acknowledgement (an active relay that never lets the host become ready).
    pub hold_ready: AtomicBool,
    /// Close every new host socket with this code right after HOST_STATE (a relay looping on 4002).
    pub close_hosts: Mutex<Option<u16>>,
    pub seen: Mutex<Vec<Seen>>,
    /// Every binary frame a host sent to the relay, for the registration checks.
    pub from_hosts: Mutex<Vec<Vec<u8>>>,
    /// Host upgrades answer without `Fuigo-XPeer: 1` (a relay without the machine extension).
    pub no_xpeer: AtomicBool,
    /// The machine counter K per account (W-XPEER §2.4); the relay alone sets it (R-405).
    peer_counters: Mutex<HashMap<uuid::Uuid, u64>>,
    /// Ignore every 19: joined hosts stay unacknowledged (a hub that lost the ack across a wake).
    pub hold_peer_ready: AtomicBool,
}

/// The default K: epoch-tagged as the hub issues it (`RELAY_EPOCH << 44 | ms`), above 2^53, so every machine test runs
/// u64 end to end.
pub const PEER_COUNTER: u64 = (1023 << 44) | 1_765_000_000_000;

pub struct Relay {
    pub address: std::net::SocketAddr,
    pub ca_pem: String,
    pub shared: Arc<Shared>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn error(status: u16, name: &str) -> Response {
    (
        StatusCode::from_u16(status).unwrap(),
        axum::Json(serde_json::json!({ "error": name })),
    )
        .into_response()
}

fn frame(kind: u8, to: Endpoint, payload: &[u8], recipient: Role) -> Message {
    let bytes = Frame {
        kind,
        from: RELAY,
        to,
        payload,
    }
    .encode(Route::Control(recipient))
    .expect("fixture control frame");
    Message::Binary(bytes.into())
}

impl Shared {
    pub fn admit(&self, secret: &str, identity: Identity) {
        self.secrets
            .lock()
            .unwrap()
            .insert(secret.to_owned(), identity);
        self.counters
            .lock()
            .unwrap()
            .entry(identity.sub)
            .or_insert(1);
    }

    pub fn counter(&self, sub: uuid::Uuid) -> u64 {
        self.counters
            .lock()
            .unwrap()
            .get(&sub)
            .copied()
            .unwrap_or(0)
    }

    pub fn set_counter(&self, sub: uuid::Uuid, value: u64) {
        self.counters.lock().unwrap().insert(sub, value);
    }

    /// K of `sub`: [`PEER_COUNTER`] until a test sets another.
    pub fn peer_counter(&self, sub: uuid::Uuid) -> u64 {
        self.peer_counters
            .lock()
            .unwrap()
            .get(&sub)
            .copied()
            .unwrap_or(PEER_COUNTER)
    }

    /// A new K (Unpair all machines): every joined host of `sub` is suspended and hears 18 again.
    pub fn set_peer_counter(&self, sub: uuid::Uuid, value: u64) {
        self.peer_counters.lock().unwrap().insert(sub, value);
        let mut peers = self.peers.lock().unwrap();
        for (endpoint, peer) in peers.iter_mut() {
            if peer.identity.sub == sub
                && let Some(machine) = peer.machine.as_mut()
            {
                machine.ready = false;
                let _ = peer
                    .tx
                    .send(frame(18, *endpoint, &value.to_be_bytes(), Role::Host));
            }
        }
    }

    /// The hub's wake: every joined, unacknowledged host of `sub` hears the current K again (it may have it already).
    pub fn replay_peer_counter(&self, sub: uuid::Uuid) {
        let counter = self.peer_counter(sub);
        for (endpoint, peer) in self.peers.lock().unwrap().iter() {
            if peer.identity.sub == sub && peer.machine.is_some_and(|machine| !machine.ready) {
                let _ = peer
                    .tx
                    .send(frame(18, *endpoint, &counter.to_be_bytes(), Role::Host));
            }
        }
    }

    /// The endpoints of `sub`'s hosts past the second barrier.
    pub fn machine_ready(&self, sub: uuid::Uuid) -> Vec<Endpoint> {
        let mut ready: Vec<_> = self
            .peers
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, peer)| {
                peer.identity.sub == sub && peer.machine.is_some_and(|machine| machine.ready)
            })
            .map(|(endpoint, _)| *endpoint)
            .collect();
        ready.sort();
        ready
    }

    pub fn block(&self, sub: uuid::Uuid, session: [u8; 32]) {
        self.blocked
            .lock()
            .unwrap()
            .entry(sub)
            .or_default()
            .push(session);
    }

    /// Whether a host of `sub` has registered with this machine id and label and acknowledged.
    pub fn host_ready(&self, sub: uuid::Uuid) -> Option<([u8; 16], String)> {
        self.peers.lock().unwrap().values().find_map(|peer| {
            (peer.identity.sub == sub && peer.role == Role::Host && peer.ready)
                .then(|| peer.registered.clone())
                .flatten()
        })
    }

    pub fn endpoints(&self, role: Role) -> Vec<Endpoint> {
        let peers = self.peers.lock().unwrap();
        peers
            .iter()
            .filter(|(_, peer)| peer.role == role)
            .map(|(endpoint, _)| *endpoint)
            .collect()
    }

    /// Close every socket of `sub` with `code`, as Remove (4001), Unpair all (4002) or a deploy (4000) do.
    pub fn close_all(&self, sub: uuid::Uuid, code: u16) {
        for peer in self.peers.lock().unwrap().values() {
            if peer.identity.sub == sub {
                let _ = peer.tx.send(Message::Close(Some(CloseFrame {
                    code,
                    reason: "".into(),
                })));
            }
        }
    }

    /// Send raw bytes to every host of `sub` (an active relay lying or injecting).
    pub fn inject(&self, sub: uuid::Uuid, bytes: Vec<u8>) {
        for peer in self.peers.lock().unwrap().values() {
            if peer.identity.sub == sub && peer.role == Role::Host {
                let _ = peer.tx.send(Message::Binary(bytes.clone().into()));
            }
        }
    }

    /// Send raw bytes to one endpoint only.
    pub fn inject_to(&self, to: Endpoint, bytes: Vec<u8>) {
        if let Some(peer) = self.peers.lock().unwrap().get(&to) {
            let _ = peer.tx.send(Message::Binary(bytes.into()));
        }
    }

    pub fn upgrades(&self) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.target.starts_with("/v1/remote/ws"))
            .count()
    }

    pub fn renewals(&self) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.target == "/v1/remote/renew")
            .cloned()
            .collect()
    }

    fn identify(&self, headers: &HeaderMap) -> Result<(Identity, Role), Response> {
        let authorization = headers.get("authorization").and_then(|v| v.to_str().ok());
        let protocols = headers
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok());
        let origin = headers.get("origin").and_then(|v| v.to_str().ok());
        let (secret, role) = match (authorization, protocols) {
            (Some(bearer), None) if origin.is_none() => {
                (bearer.strip_prefix("Bearer ").unwrap_or(""), Role::Host)
            }
            (None, Some(offered)) if origin == Some(PAGE) => {
                match offered.split(", ").collect::<Vec<_>>()[..] {
                    ["fuigo-remote.v1", bearer] if bearer.starts_with("bearer.") => {
                        (&bearer["bearer.".len()..], Role::Phone)
                    }
                    _ => return Err(error(403, "forbidden")),
                }
            }
            _ => return Err(error(403, "forbidden")),
        };
        // Synthetic bytes only: a members token (dotted JWT) or any non-canonical spelling is refused.
        let canonical = URL_SAFE_NO_PAD
            .decode(secret)
            .is_ok_and(|bytes| URL_SAFE_NO_PAD.encode(bytes) == secret);
        let identity = canonical
            .then(|| self.secrets.lock().unwrap().get(secret).copied())
            .flatten()
            .ok_or_else(|| error(401, "unauthorized"))?;
        if self
            .blocked
            .lock()
            .unwrap()
            .get(&identity.sub)
            .is_some_and(|blocked| blocked.contains(&identity.session))
        {
            return Err(error(403, "forbidden"));
        }
        Ok((identity, role))
    }

    fn lease_frame(&self, identity: Identity, to: Endpoint, recipient: Role) -> Message {
        let (deadline, renew) = *self.lease.lock().unwrap();
        let checked = now_ms();
        let mut payload = checked.to_be_bytes().to_vec();
        payload.extend((checked + deadline).to_be_bytes());
        payload.extend(if renew == 0 { 0 } else { checked + renew }.to_be_bytes());
        let _ = identity;
        frame(7, to, &payload, recipient)
    }

    fn host_state(&self, sub: uuid::Uuid, to: Endpoint) -> Message {
        let mut blocked = self
            .blocked
            .lock()
            .unwrap()
            .get(&sub)
            .cloned()
            .unwrap_or_default();
        blocked.sort();
        let mut payload = self.counter(sub).to_be_bytes().to_vec();
        payload.extend((blocked.len() as u16).to_be_bytes());
        for session in blocked {
            payload.extend(session);
        }
        frame(1, to, &payload, Role::Host)
    }

    fn presence(&self, sub: uuid::Uuid) {
        let peers = self.peers.lock().unwrap();
        let mut hosts: Vec<_> = peers
            .iter()
            .filter(|(_, peer)| peer.identity.sub == sub && peer.role == Role::Host && peer.ready)
            .filter_map(|(endpoint, peer)| Some((*endpoint, peer.registered.clone()?)))
            .collect();
        hosts.sort_by_key(|(endpoint, _)| *endpoint);
        let mut payload = vec![hosts.len() as u8];
        for (endpoint, (machine, label)) in hosts {
            payload.extend(endpoint);
            payload.extend(machine);
            payload.push(label.len() as u8);
            payload.extend(label.as_bytes());
        }
        for (endpoint, peer) in peers.iter() {
            if peer.identity.sub == sub && peer.role == Role::Phone && peer.ready {
                let _ = peer.tx.send(frame(6, *endpoint, &payload, Role::Phone));
            }
        }
    }

    /// 21 to every machine-ready host of `sub`, each listed itself too (W-XPEER §3.1).
    pub fn machine_presence(&self, sub: uuid::Uuid) {
        let peers = self.peers.lock().unwrap();
        let ready = |peer: &Peer| {
            peer.identity.sub == sub && peer.machine.is_some_and(|machine| machine.ready)
        };
        let mut hosts: Vec<_> = peers
            .iter()
            .filter(|(_, peer)| ready(peer))
            .filter_map(|(endpoint, peer)| Some((*endpoint, peer.registered.clone()?)))
            .collect();
        hosts.sort_by_key(|(endpoint, _)| *endpoint);
        let mut payload = vec![hosts.len() as u8];
        for (endpoint, (machine, label)) in hosts {
            payload.extend(endpoint);
            payload.extend(machine);
            payload.push(label.len() as u8);
            payload.extend(label.as_bytes());
        }
        for (endpoint, peer) in peers.iter() {
            if ready(peer) {
                let _ = peer.tx.send(frame(21, *endpoint, &payload, Role::Host));
            }
        }
    }

    /// A machine-ready host left the peer role: 22 once to the survivors, then a refreshed 21.
    fn machine_gone(&self, sub: uuid::Uuid, departed: Endpoint) {
        for (endpoint, peer) in self.peers.lock().unwrap().iter() {
            if peer.identity.sub == sub && peer.machine.is_some_and(|machine| machine.ready) {
                let _ = peer.tx.send(frame(22, *endpoint, &departed, Role::Host));
            }
        }
        self.machine_presence(sub);
    }

    /// Remove and close only `endpoint`; tell surviving opposite peers of the same account with ENDPOINT_LOST.
    fn drop_endpoint(&self, endpoint: Endpoint, code: Option<u16>) {
        let Some(gone) = self.peers.lock().unwrap().remove(&endpoint) else {
            return;
        };
        if let Some(code) = code {
            let _ = gone.tx.send(Message::Close(Some(CloseFrame {
                code,
                reason: "".into(),
            })));
        }
        for (other, peer) in self.peers.lock().unwrap().iter() {
            if peer.identity.sub == gone.identity.sub && peer.role != gone.role {
                let recipient = peer.role;
                let _ = peer.tx.send(frame(9, *other, &endpoint, recipient));
            }
        }
        if gone.role == Role::Host {
            self.presence(gone.identity.sub);
        }
        if gone.machine.is_some_and(|machine| machine.ready) {
            self.machine_gone(gone.identity.sub, endpoint);
        }
    }

    /// One inbound binary message from `endpoint`. `Err` refuses: only the sender is closed.
    fn inbound(&self, endpoint: Endpoint, bytes: &[u8]) -> Result<(), u16> {
        let (identity, role) = {
            let peers = self.peers.lock().unwrap();
            let peer = peers.get(&endpoint).ok_or(4000u16)?;
            (peer.identity, peer.role)
        };
        if role == Role::Host {
            self.from_hosts.lock().unwrap().push(bytes.to_vec());
        }
        let frame = Frame::decode(bytes, Route::Client(role)).map_err(|_| 1002u16)?;
        if frame.to == RELAY {
            match (role, frame.kind) {
                (Role::Host, 2) => {
                    let machine = frame.payload[..16].try_into().unwrap();
                    let label = String::from_utf8(frame.payload[17..].to_vec()).unwrap();
                    let mut peers = self.peers.lock().unwrap();
                    let peer = peers.get_mut(&endpoint).unwrap();
                    if peer.registered.is_some() {
                        return Err(1002);
                    }
                    peer.registered = Some((machine, label));
                }
                (Role::Host, 3) => {
                    let acked = u64::from_be_bytes(frame.payload.try_into().unwrap());
                    if acked == self.counter(identity.sub) {
                        let mut peers = self.peers.lock().unwrap();
                        let peer = peers.get_mut(&endpoint).unwrap();
                        if peer.registered.is_none() {
                            return Err(1002);
                        }
                        peer.ready = true;
                        if !self.hold_ready.load(Ordering::SeqCst) {
                            let _ = peer.tx.send(frame_4(endpoint, acked));
                        }
                    }
                    self.presence(identity.sub);
                }
                // The peer role: only after HOST_READY; join answers 18, a matching 19 makes it ready.
                (Role::Host, 17) => {
                    let join = frame.payload[1] == 1;
                    let mut peers = self.peers.lock().unwrap();
                    let peer = peers.get_mut(&endpoint).unwrap();
                    // No header, before HOST_READY, or a second join while joined or ready (hub, For X1 1).
                    if !peer.xpeer || !peer.ready || (join && peer.machine.is_some()) {
                        return Err(1002);
                    }
                    let was_ready = peer.machine.is_some_and(|machine| machine.ready);
                    if join {
                        peer.machine = Some(Machine::default());
                        let counter = self.peer_counter(identity.sub);
                        let _ = peer.tx.send(self::frame(
                            18,
                            endpoint,
                            &counter.to_be_bytes(),
                            Role::Host,
                        ));
                    } else {
                        peer.machine = None;
                    }
                    drop(peers);
                    if was_ready {
                        self.machine_gone(identity.sub, endpoint);
                    }
                }
                (Role::Host, 19) => {
                    let acked = u64::from_be_bytes(frame.payload.try_into().unwrap());
                    let counter = self.peer_counter(identity.sub);
                    let mut peers = self.peers.lock().unwrap();
                    let peer = peers.get_mut(&endpoint).unwrap();
                    let Some(machine) = peer.machine.as_mut().filter(|_| peer.xpeer) else {
                        return Err(1002);
                    };
                    // Above K: 1002 (hub, For X1 2); lower, or equal when ready: ignored.
                    if acked > counter {
                        return Err(1002);
                    }
                    if acked == counter
                        && !machine.ready
                        && !self.hold_peer_ready.load(Ordering::SeqCst)
                    {
                        machine.ready = true;
                        let _ = peer
                            .tx
                            .send(self::frame(20, endpoint, frame.payload, Role::Host));
                        drop(peers);
                        self.machine_presence(identity.sub);
                    }
                }
                (Role::Phone, 5) => {
                    let mut peers = self.peers.lock().unwrap();
                    let peer = peers.get_mut(&endpoint).unwrap();
                    if peer.ready {
                        return Err(1002);
                    }
                    peer.ready = true;
                    drop(peers);
                    self.presence(identity.sub);
                }
                _ => return Err(1002),
            }
            return Ok(());
        }
        // Machine frame, in the hub's refusal order (C1): a phone sender, a wrong kind or size (decode, above), a zero
        // target (the RELAY arm) or a self target 1002; no header 1002; a never-joined (or withdrawn) sender or a phone of
        // the account as target 4000; anything else not between two machine-ready hosts of one account is dropped and
        // the sender stays connected. Forwarded unchanged, no inserted S.
        if (23..=28).contains(&frame.kind) {
            let peers = self.peers.lock().unwrap();
            let sender = peers.get(&endpoint).unwrap();
            if frame.to == endpoint || !sender.xpeer {
                return Err(1002);
            }
            let Some(sender_machine) = sender.machine else {
                return Err(4000);
            };
            let target = peers
                .get(&frame.to)
                .filter(|target| target.identity.sub == identity.sub);
            if target.is_some_and(|target| target.role == Role::Phone) {
                return Err(4000);
            }
            let target = target.filter(|target| {
                target.role == Role::Host && target.machine.is_some_and(|machine| machine.ready)
            });
            let Some(target) = target.filter(|_| sender_machine.ready) else {
                return Ok(());
            };
            let forwarded = Frame {
                kind: frame.kind,
                from: endpoint,
                to: frame.to,
                payload: frame.payload,
            }
            .encode(Route::Forwarded(Role::Host))
            .map_err(|_| 1002u16)?;
            let _ = target.tx.send(Message::Binary(forwarded.into()));
            return Ok(());
        }
        // Peer frame: a live, ready, opposite-role endpoint of the same account only; `from` is overwritten.
        let peers = self.peers.lock().unwrap();
        let sender_ready = peers.get(&endpoint).is_some_and(|peer| peer.ready);
        let target = peers.get(&frame.to).filter(|target| {
            target.identity.sub == identity.sub && target.role != role && target.ready
        });
        let (Some(target), true) = (target, sender_ready) else {
            return Err(4000);
        };
        let mut payload = frame.payload.to_vec();
        if frame.kind == 13 {
            payload.splice(16..16, identity.session);
        }
        let forwarded = Frame {
            kind: frame.kind,
            from: endpoint,
            to: frame.to,
            payload: &payload,
        }
        .encode(Route::Forwarded(role))
        .map_err(|_| 1002u16)?;
        let _ = target.tx.send(Message::Binary(forwarded.into()));
        Ok(())
    }
}

pub fn frame_4(to: Endpoint, counter: u64) -> Message {
    frame(4, to, &counter.to_be_bytes(), Role::Host)
}

fn record(shared: &Shared, method: &str, target: &str, headers: &HeaderMap, body: &[u8]) {
    shared.seen.lock().unwrap().push(Seen {
        method: method.to_owned(),
        target: target.to_owned(),
        headers: headers
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_owned(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect(),
        body: body.to_vec(),
    });
}

async fn handle(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let (mut parts, body) = request.into_parts();
    let target = parts
        .uri
        .path_and_query()
        .map_or_else(String::new, |p| p.as_str().to_owned());
    let headers = parts.headers.clone();
    let method = parts.method.clone();
    if target == "/v1/remote/ws" && method == axum::http::Method::GET {
        record(&shared, method.as_str(), &target, &headers, &[]);
        if let Some((status, name)) = *shared.refuse.lock().unwrap() {
            let mut refused = error(status, name);
            if (300..400).contains(&status) {
                refused.headers_mut().insert(
                    "location",
                    "https://relay.fixture.test/v1/remote/elsewhere"
                        .parse()
                        .unwrap(),
                );
            }
            return refused;
        }
        let (identity, role) = match shared.identify(&headers) {
            Ok(admitted) => admitted,
            Err(refused) => return refused,
        };
        let upgrade =
            match <WebSocketUpgrade as axum::extract::FromRequestParts<()>>::from_request_parts(
                &mut parts,
                &(),
            )
            .await
            {
                Ok(upgrade) => upgrade,
                Err(rejection) => return rejection.into_response(),
            };
        let upgrade = if role == Role::Phone {
            upgrade.protocols(["fuigo-remote.v1"])
        } else {
            upgrade
        };
        let xpeer = role == Role::Host && !shared.no_xpeer.load(Ordering::SeqCst);
        let mut response =
            upgrade.on_upgrade(move |socket| serve(shared, socket, identity, role, xpeer));
        if xpeer {
            response
                .headers_mut()
                .insert("fuigo-xpeer", axum::http::HeaderValue::from_static("1"));
        }
        return response;
    }
    let body: Bytes = axum::body::to_bytes(body, 4_096).await.unwrap_or_default();
    record(&shared, method.as_str(), &target, &headers, &body);
    if target != "/v1/remote/renew" || method != axum::http::Method::POST {
        return error(400, "invalid");
    }
    let Ok((identity, _)) = shared.identify(&headers) else {
        return error(401, "unauthorized");
    };
    let endpoint = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|value| URL_SAFE_NO_PAD.decode(value["endpoint"].as_str()?).ok())
        .and_then(|bytes| Endpoint::try_from(bytes).ok());
    let peers = shared.peers.lock().unwrap();
    match endpoint.and_then(|endpoint| Some((endpoint, peers.get(&endpoint)?))) {
        Some((endpoint, peer)) if peer.identity == identity => {
            let _ = peer
                .tx
                .send(shared.lease_frame(identity, endpoint, peer.role));
            StatusCode::NO_CONTENT.into_response()
        }
        _ => error(409, "endpoint_gone"),
    }
}

async fn serve(
    shared: Arc<Shared>,
    mut socket: WebSocket,
    identity: Identity,
    role: Role,
    xpeer: bool,
) {
    let endpoint: Endpoint = loop {
        let candidate = rand::random::<[u8; 8]>();
        if candidate != RELAY && !shared.peers.lock().unwrap().contains_key(&candidate) {
            break candidate;
        }
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    shared.peers.lock().unwrap().insert(
        endpoint,
        Peer {
            identity,
            role,
            tx: tx.clone(),
            ready: false,
            registered: None,
            machine: None,
            xpeer,
        },
    );
    if role == Role::Host {
        let _ = tx.send(shared.host_state(identity.sub, endpoint));
        if let Some(code) = *shared.close_hosts.lock().unwrap() {
            let _ = tx.send(Message::Close(Some(CloseFrame {
                code,
                reason: "".into(),
            })));
        }
    }
    let _ = tx.send(shared.lease_frame(identity, endpoint, role));
    loop {
        tokio::select! {
            out = rx.recv() => {
                let Some(out) = out else { break };
                let closing = matches!(out, Message::Close(_));
                if socket.send(out).await.is_err() || closing {
                    break;
                }
            }
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) if text.as_str() == "ping" => {
                    if !shared.mute_pong.load(Ordering::SeqCst) {
                        let _ = tx.send(Message::Text("pong".into()));
                    }
                }
                Some(Ok(Message::Binary(bytes))) => {
                    if bytes.len() > 17 + 65_535 {
                        shared.drop_endpoint(endpoint, Some(1009));
                    } else if let Err(code) = shared.inbound(endpoint, &bytes) {
                        shared.drop_endpoint(endpoint, Some(code));
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => break,
            }
        }
    }
    shared.drop_endpoint(endpoint, None);
}

pub async fn start() -> Relay {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    let ca_key = KeyPair::generate().unwrap();
    let mut config = CertificateParams::new(Vec::<String>::new()).unwrap();
    config.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = config.self_signed(&ca_key).unwrap();
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec![HOST.to_owned()])
        .unwrap()
        .signed_by(&key, &ca, &ca_key)
        .unwrap();
    let tls = rustls::ServerConfig::builder_with_provider(
        rustls::crypto::ring::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.der().clone()],
        rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
    )
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_address = backend.local_addr().unwrap();
    let front = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = front.local_addr().unwrap();
    let shared = Arc::new(Shared::default());
    *shared.lease.lock().unwrap() = (90_000, 0);
    let app = Router::new().fallback(handle).with_state(shared.clone());
    tokio::spawn(async move { axum::serve(backend, app).await.unwrap() });
    tokio::spawn(async move {
        while let Ok((socket, _)) = front.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(mut tls) = acceptor.accept(socket).await
                    && let Ok(mut backend) = tokio::net::TcpStream::connect(backend_address).await
                {
                    let _ = tokio::io::copy_bidirectional(&mut tls, &mut backend).await;
                }
            });
        }
    });
    Relay {
        address,
        ca_pem: ca.pem(),
        shared,
    }
}

impl Relay {
    pub fn dial(&self) -> crate::phone::link::Dial {
        let mut roots = rustls::RootCertStore::empty();
        let der = rustls_pemfile_der(&self.ca_pem);
        roots.add(der).unwrap();
        let tls = rustls::ClientConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        crate::phone::link::Dial {
            address: self.address,
            tls: Arc::new(tls),
            root: reqwest::Certificate::from_pem(self.ca_pem.as_bytes()).unwrap(),
        }
    }

    /// A phone client of the fixture, for the routing checks.
    pub async fn phone(
        &self,
        secret: &str,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>
    {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
        let mut request = WSS.into_client_request().unwrap();
        let headers = request.headers_mut();
        headers.insert("origin", PAGE.parse().unwrap());
        headers.insert(
            "sec-websocket-protocol",
            format!("fuigo-remote.v1, bearer.{secret}").parse().unwrap(),
        );
        let dial = self.dial();
        let tcp = tokio::net::TcpStream::connect(self.address).await.unwrap();
        tokio_tungstenite::client_async_tls_with_config(
            request,
            tcp,
            None,
            Some(tokio_tungstenite::Connector::Rustls(dial.tls)),
        )
        .await
        .unwrap()
        .0
    }
}

fn rustls_pemfile_der(pem: &str) -> rustls::pki_types::CertificateDer<'static> {
    use rustls::pki_types::pem::PemObject as _;
    rustls::pki_types::CertificateDer::from_pem_slice(pem.as_bytes()).unwrap()
}

/// Wait up to `limit` for `done`, checking every 10 ms.
pub async fn eventually(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let until = tokio::time::Instant::now() + limit;
    while tokio::time::Instant::now() < until {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    done()
}

type Client =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

impl Relay {
    /// A raw host client of the fixture, for the routing checks.
    pub async fn raw_host(&self, secret: &str) -> Client {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
        let mut request = WSS.into_client_request().unwrap();
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {secret}").parse().unwrap());
        let tcp = tokio::net::TcpStream::connect(self.address).await.unwrap();
        tokio_tungstenite::client_async_tls_with_config(
            request,
            tcp,
            None,
            Some(tokio_tungstenite::Connector::Rustls(self.dial().tls)),
        )
        .await
        .unwrap()
        .0
    }
}

/// The next binary frame as (kind, from, to, payload); `None` on close.
pub async fn next(client: &mut Client) -> Option<(u8, Endpoint, Endpoint, Vec<u8>)> {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message as M;
    loop {
        match tokio::time::timeout(Duration::from_secs(10), client.next())
            .await
            .ok()??
            .ok()?
        {
            M::Binary(bytes) => {
                return Some((
                    bytes[0],
                    bytes[1..9].try_into().unwrap(),
                    bytes[9..17].try_into().unwrap(),
                    bytes[17..].to_vec(),
                ));
            }
            M::Close(_) => return None,
            _ => {}
        }
    }
}

pub async fn put(client: &mut Client, kind: u8, from: Endpoint, to: Endpoint, payload: &[u8]) {
    use futures_util::SinkExt as _;
    let mut bytes = vec![kind];
    bytes.extend(from);
    bytes.extend(to);
    bytes.extend(payload);
    let _ = client
        .send(tokio_tungstenite::tungstenite::Message::Binary(
            bytes.into(),
        ))
        .await;
}

fn identity(n: u128) -> Identity {
    Identity {
        sub: uuid::Uuid::from_u128(n / 10),
        session: [n as u8; 32],
    }
}

/// A ready host and a registered phone of account 1, and a phone of account 2.
async fn two_accounts(relay: &Relay) -> (Client, Endpoint, Client, Endpoint, Client) {
    for (secret, n) in [("aG9zdC1h", 11), ("cGhvbmUtYQ", 12), ("cGhvbmUtYg", 21)] {
        relay.shared.admit(secret, identity(n));
    }
    let mut host = relay.raw_host("aG9zdC1h").await;
    let (kind, _, host_e, state) = next(&mut host).await.unwrap();
    assert_eq!((kind, state.len()), (1, 10));
    assert_eq!(next(&mut host).await.unwrap().0, 7);
    let mut register = vec![1; 16];
    register.extend(b"\x04Desk");
    put(&mut host, 2, RELAY, RELAY, &register).await;
    put(&mut host, 3, RELAY, RELAY, &state[..8]).await;
    assert_eq!(next(&mut host).await.unwrap().0, 4);
    let mut phone = relay.phone("cGhvbmUtYQ").await;
    let (kind, _, phone_e, _) = next(&mut phone).await.unwrap();
    assert_eq!(kind, 7);
    put(&mut phone, 5, RELAY, RELAY, b"\x05Phone").await;
    let (kind, _, _, presence) = next(&mut phone).await.unwrap();
    assert_eq!((kind, presence[0], &presence[1..9]), (6, 1, &host_e[..]));
    let mut other = relay.phone("cGhvbmUtYg").await;
    assert_eq!(next(&mut other).await.unwrap().0, 7);
    put(&mut other, 5, RELAY, RELAY, b"\x05Other").await;
    let (kind, _, _, presence) = next(&mut other).await.unwrap();
    assert_eq!(
        (kind, presence),
        (6, vec![0]),
        "another account's host is never listed"
    );
    (host, host_e, phone, phone_e, other)
}

#[tokio::test]
async fn fixture_routes_within_one_account_and_sets_from_and_session() {
    let relay = start().await;
    let (mut host, host_e, mut phone, phone_e, mut other) = two_accounts(&relay).await;
    // Another account's phone addressing this host is refused: only the sender closes, the host hears nothing.
    put(&mut other, 13, RELAY, host_e, &[7; 64]).await;
    assert!(next(&mut other).await.is_none());
    put(&mut phone, 13, RELAY, host_e, &[3; 64]).await;
    let (kind, from, to, payload) = next(&mut host).await.unwrap();
    assert_eq!((kind, from, to), (13, phone_e, host_e));
    assert_eq!(
        &payload[16..48],
        &identity(12).session,
        "the relay inserts the phone's own S"
    );
    assert_eq!(
        (&payload[..16], &payload[48..]),
        (&[3; 16][..], &[3; 48][..])
    );
    // A spoofed `from` is malformed from a client: only the sender is closed and the host gets ENDPOINT_LOST.
    put(&mut phone, 15, [9; 8], host_e, &[0; 24]).await;
    assert!(next(&mut phone).await.is_none());
    assert_eq!(
        next(&mut host).await.unwrap(),
        (9, RELAY, host_e, phone_e.to_vec())
    );
}

#[tokio::test]
async fn fixture_refuses_oversize_and_closes_only_the_sender() {
    let relay = start().await;
    let (mut host, host_e, mut phone, phone_e, mut other) = two_accounts(&relay).await;
    put(&mut phone, 15, RELAY, host_e, &vec![0; 65_536]).await;
    assert!(next(&mut phone).await.is_none());
    assert_eq!(
        next(&mut host).await.unwrap(),
        (9, RELAY, host_e, phone_e.to_vec())
    );
    // The host and the other account stay connected.
    assert_eq!(relay.shared.endpoints(Role::Host), vec![host_e]);
    put(&mut other, 5, RELAY, RELAY, b"\x05Other").await;
    assert!(
        next(&mut other).await.is_none(),
        "a second registration is refused"
    );
}

#[tokio::test]
async fn fixture_admits_only_synthetic_secrets_and_exact_modes() {
    let relay = start().await;
    relay.shared.admit("aG9zdC1h", identity(11));
    #[allow(clippy::disallowed_methods)] // the in-process fixture on loopback
    let client = reqwest::Client::builder()
        .no_proxy()
        .resolve(HOST, relay.address)
        .add_root_certificate(relay.dial().root)
        .build()
        .unwrap();
    let jwt = "eyJhbGciOiJFUzI1NiJ9.eyJzdWIiOiJ4In0.c2ln";
    for (bearer, origin, status) in [
        (jwt, None, 401),
        ("aG9zdC1h=", None, 401),
        ("aG9zdC1h", Some(PAGE), 403),
        ("bm90LWFkbWl0dGVk", None, 401),
    ] {
        let mut request = client
            .get("https://relay.fixture.test/v1/remote/ws")
            .header("connection", "upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header(
                "sec-websocket-key",
                tokio_tungstenite::tungstenite::handshake::client::generate_key(),
            )
            .bearer_auth(bearer);
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        #[allow(clippy::disallowed_methods)] // the in-process fixture on loopback
        let response = request.send().await.unwrap();
        assert_eq!(response.status().as_u16(), status, "{bearer}");
    }
    assert!(relay.shared.endpoints(Role::Host).is_empty());
}

/// A host of identity `n` past HOST_READY, registered as machine `[n; 16]`.
async fn ready_host(relay: &Relay, n: u128) -> (Client, Endpoint) {
    let secret = URL_SAFE_NO_PAD.encode(format!("host-{n}"));
    relay.shared.admit(&secret, identity(n));
    let mut host = relay.raw_host(&secret).await;
    let (kind, _, me, state) = next(&mut host).await.unwrap();
    assert_eq!(kind, 1);
    assert_eq!(next(&mut host).await.unwrap().0, 7);
    let mut register = vec![n as u8; 16];
    register.extend(b"\x04Desk");
    put(&mut host, 2, RELAY, RELAY, &register).await;
    put(&mut host, 3, RELAY, RELAY, &state[..8]).await;
    assert_eq!(next(&mut host).await.unwrap().0, 4);
    (host, me)
}

/// The next frame that is not machine presence or loss, or the loss of a phone (WIRE 9).
async fn next_data(client: &mut Client) -> Option<(u8, Endpoint, Vec<u8>)> {
    loop {
        let (kind, from, _, payload) = next(client).await?;
        if !matches!(kind, 9 | 21 | 22) {
            return Some((kind, from, payload));
        }
    }
}

/// W-XPEER §3.1 in the fixture: the header on host upgrades only, the peer role after HOST_READY, both barriers,
/// presence with self, 22 on loss and withdrawal, and kinds 23-28 only between distinct machine-ready hosts of one
/// account, unchanged and without an inserted S. Every refusal closes only the sender.
#[tokio::test]
async fn fixture_passes_machine_kinds_only_between_ready_hosts_of_one_account() {
    let relay = start().await;
    // 17 before HOST_READY closes the sender (1002).
    let secret = URL_SAFE_NO_PAD.encode("host-early");
    relay.shared.admit(&secret, identity(19));
    let mut early = relay.raw_host(&secret).await;
    assert_eq!(next(&mut early).await.unwrap().0, 1);
    assert_eq!(next(&mut early).await.unwrap().0, 7);
    put(&mut early, 17, RELAY, RELAY, &[1, 1]).await;
    assert!(next(&mut early).await.is_none());

    let (mut a, a_e) = ready_host(&relay, 11).await;
    let (mut b, b_e) = ready_host(&relay, 13).await;
    relay.shared.set_peer_counter(SUB_1, 5);
    let alone = join_machines_at(&mut a, 5).await;
    assert_eq!(alone[0], 1, "full 21 even when alone, self included");
    assert_eq!(&alone[1..9], &a_e[..]);
    let both = join_machines_at(&mut b, 5).await;
    assert_eq!(both[0], 2);
    let (kind, _, _, refreshed) = next(&mut a).await.unwrap();
    assert_eq!((kind, refreshed), (21, both.clone()));
    assert_eq!(relay.shared.machine_ready(SUB_1).len(), 2);

    // Data passes unchanged; KK1 gets no inserted session.
    put(&mut a, 25, RELAY, b_e, &[3; 24]).await;
    assert_eq!(next_data(&mut b).await.unwrap(), (25, a_e, vec![3; 24]));
    put(&mut a, 26, RELAY, b_e, &[4; 64]).await;
    assert_eq!(next_data(&mut b).await.unwrap(), (26, a_e, vec![4; 64]));

    // A phone of the account sending 17 or 23 is closed (1002).
    for kind in [17u8, 23] {
        let secret = URL_SAFE_NO_PAD.encode(format!("phone-{kind}"));
        relay.shared.admit(&secret, identity(12));
        let mut phone = relay.phone(&secret).await;
        assert_eq!(next(&mut phone).await.unwrap().0, 7);
        let payload = if kind == 17 { vec![1, 1] } else { vec![0; 112] };
        let to = if kind == 17 { RELAY } else { a_e };
        put(&mut phone, kind, RELAY, to, &payload).await;
        assert!(next(&mut phone).await.is_none(), "phone kind {kind}");
    }
    // The hub's refusal order (C1). 1002 first: a self target or a zero target, even from a sender that never joined;
    // a wrong size, a spoofed source.
    for (from, to, payload) in [
        (RELAY, Target::Me, vec![5; 24]),
        (RELAY, Target::At(RELAY), vec![5; 24]),
        (RELAY, Target::At(a_e), vec![5; 23]),
        (b_e, Target::At(a_e), vec![5; 24]),
    ] {
        let (mut bad, me) = ready_host(&relay, 16).await;
        let to = match to {
            Target::Me => me,
            Target::At(to) => to,
        };
        put(&mut bad, 25, from, to, &payload).await;
        assert_eq!(
            close_code(&mut bad).await,
            Some(1002),
            "{to:?} {}",
            payload.len()
        );
    }
    // 4000: a sender that never joined, or withdrew; a phone of the account as target, from any sender.
    let (mut idle, _) = ready_host(&relay, 14).await;
    put(&mut idle, 25, RELAY, a_e, &[5; 24]).await;
    assert_eq!(close_code(&mut idle).await, Some(4000));
    let (mut left, _) = ready_host(&relay, 14).await;
    join_machines_at(&mut left, 5).await;
    put(&mut left, 17, RELAY, RELAY, &[1, 0]).await;
    put(&mut left, 25, RELAY, a_e, &[5; 24]).await;
    assert_eq!(close_code(&mut left).await, Some(4000));
    let secret = URL_SAFE_NO_PAD.encode("phone-target");
    relay.shared.admit(&secret, identity(12));
    let mut phone = relay.phone(&secret).await;
    let (_, _, phone_e, _) = next(&mut phone).await.unwrap();
    for joined in [false, true] {
        let (mut host, _) = ready_host(&relay, 17).await;
        if joined {
            join_machines_at(&mut host, 5).await;
        }
        put(&mut host, 25, RELAY, phone_e, &[5; 24]).await;
        assert_eq!(close_code(&mut host).await, Some(4000), "joined {joined}");
    }
    // Dropped, the sender stays connected: a joined sender before its 20, another account's ready host, an unknown
    // or departed endpoint, a host of the account that is not machine-ready.
    let (mut half, _) = ready_host(&relay, 15).await;
    put(&mut half, 17, RELAY, RELAY, &[1, 1]).await;
    assert_eq!(next(&mut half).await.unwrap().0, 18);
    put(&mut half, 25, RELAY, a_e, &[5; 24]).await;
    assert!(alive(&mut half).await);
    let (mut stranger, _) = ready_host(&relay, 21).await;
    join_machines_at(&mut stranger, PEER_COUNTER).await;
    put(&mut stranger, 25, RELAY, a_e, &[5; 24]).await;
    assert!(alive(&mut stranger).await);
    let (mut plain, plain_e) = ready_host(&relay, 18).await;
    let (mut sender, _) = ready_host(&relay, 16).await;
    join_machines_at(&mut sender, 5).await;
    for to in [[0x77; 8], plain_e] {
        put(&mut sender, 25, RELAY, to, &[5; 24]).await;
        assert!(alive(&mut sender).await, "{to:?}");
    }
    assert!(alive(&mut plain).await);
    // Only A and B stay machine-ready for the rest.
    drop(sender);
    assert!(
        eventually(Duration::from_secs(10), || relay
            .shared
            .machine_ready(SUB_1)
            .len()
            == 2)
        .await
    );
    // None of it reached A: its next data frame is B's.
    put(&mut b, 28, RELAY, a_e, &[6; 30]).await;
    assert_eq!(next_data(&mut a).await.unwrap(), (28, b_e, vec![6; 30]));

    // Withdrawal: 22 once to the survivors, then a refreshed 21 without the leaver.
    put(&mut b, 17, RELAY, RELAY, &[1, 0]).await;
    let lost = loop {
        let (kind, _, _, payload) = next(&mut a).await.unwrap();
        if kind == 22 && payload == b_e {
            break payload;
        }
    };
    assert_eq!(lost, b_e);
    let (kind, _, _, presence) = next(&mut a).await.unwrap();
    assert_eq!((kind, presence[0]), (21, 1));
    assert_eq!(relay.shared.machine_ready(SUB_1), vec![a_e]);
    // A new K suspends: 18 again, no traffic until 19 and 20.
    relay.shared.set_peer_counter(SUB_1, 6);
    assert_eq!(
        next_data(&mut a).await.unwrap(),
        (18, RELAY, 6u64.to_be_bytes().to_vec())
    );
    assert!(relay.shared.machine_ready(SUB_1).is_empty());

    // For X1 1, 2: a second join while joined or ready, and a 19 above K, close 1002 (no re-sent 18).
    for case in ["join twice", "join when ready", "ack above"] {
        let (mut host, _) = ready_host(&relay, 13).await;
        put(&mut host, 17, RELAY, RELAY, &[1, 1]).await;
        assert_eq!(next(&mut host).await.unwrap().0, 18);
        match case {
            "join twice" => put(&mut host, 17, RELAY, RELAY, &[1, 1]).await,
            "join when ready" => {
                put(&mut host, 19, RELAY, RELAY, &6u64.to_be_bytes()).await;
                assert_eq!(next_data(&mut host).await.unwrap().0, 20);
                put(&mut host, 17, RELAY, RELAY, &[1, 1]).await;
            }
            _ => put(&mut host, 19, RELAY, RELAY, &7u64.to_be_bytes()).await,
        }
        assert_eq!(close_code(&mut host).await, Some(1002), "{case}");
    }
    // For X1 6: a socket upgraded without the header (base relay, machine role off) closes 1002 on 17 and on 23-28.
    relay.shared.no_xpeer.store(true, Ordering::SeqCst);
    for kind in [17u8, 25] {
        let (mut host, _) = ready_host(&relay, 13).await;
        let (to, payload) = if kind == 17 {
            (RELAY, vec![1, 1])
        } else {
            (a_e, vec![5; 24])
        };
        put(&mut host, kind, RELAY, to, &payload).await;
        assert_eq!(
            close_code(&mut host).await,
            Some(1002),
            "kind {kind} without the header"
        );
    }
    relay.shared.no_xpeer.store(false, Ordering::SeqCst);
}

enum Target {
    Me,
    At(Endpoint),
}

/// The close code the fixture sent, skipping frames; `None` if the socket ended without one or stayed open 10 s.
async fn close_code(client: &mut Client) -> Option<u16> {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message as M;
    loop {
        match tokio::time::timeout(Duration::from_secs(10), client.next()).await {
            Ok(Some(Ok(M::Close(frame)))) => return frame.map(|frame| u16::from(frame.code)),
            Ok(Some(Ok(_))) => {}
            _ => return None,
        }
    }
}

/// The socket still answers a ping (so a refused frame was dropped, not closed); frames before the pong are skipped.
async fn alive(client: &mut Client) -> bool {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message as M;
    if client.send(M::text("ping")).await.is_err() {
        return false;
    }
    loop {
        match tokio::time::timeout(Duration::from_secs(10), client.next()).await {
            Ok(Some(Ok(M::Text(text)))) if text.as_str() == "pong" => return true,
            Ok(Some(Ok(M::Close(_)))) | Ok(Some(Err(_))) | Ok(None) | Err(_) => return false,
            Ok(Some(Ok(_))) => {}
        }
    }
}

const SUB_1: uuid::Uuid = uuid::Uuid::from_u128(1);

/// `join_machines` at a known K.
async fn join_machines_at(host: &mut Client, counter: u64) -> Vec<u8> {
    put(host, 17, RELAY, RELAY, &[1, 1]).await;
    let (kind, from, _, payload) = next(host).await.unwrap();
    assert_eq!(
        (kind, from, payload),
        (18, RELAY, counter.to_be_bytes().to_vec())
    );
    put(host, 19, RELAY, RELAY, &counter.to_be_bytes()).await;
    let (kind, _, _, payload) = next(host).await.unwrap();
    assert_eq!((kind, payload), (20, counter.to_be_bytes().to_vec()));
    loop {
        let (kind, _, _, presence) = next(host).await.unwrap();
        if kind == 21 {
            return presence;
        }
    }
}

/// A relay without the extension sends no header; hosts get it, phones never.
#[tokio::test]
async fn fixture_advertises_the_machine_extension_to_hosts_only() {
    let relay = start().await;
    let upgrade = |secret: &str, phone: bool| {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
        let mut request = WSS.into_client_request().unwrap();
        let headers = request.headers_mut();
        if phone {
            headers.insert("origin", PAGE.parse().unwrap());
            headers.insert(
                "sec-websocket-protocol",
                format!("fuigo-remote.v1, bearer.{secret}").parse().unwrap(),
            );
        } else {
            headers.insert("authorization", format!("Bearer {secret}").parse().unwrap());
        }
        request
    };
    relay.shared.admit("aG9zdA", identity(11));
    relay.shared.admit("cGhvbmU", identity(12));
    for (secret, phone, off, expected) in [
        ("aG9zdA", false, false, Some("1")),
        ("cGhvbmU", true, false, None),
        ("aG9zdA", false, true, None),
    ] {
        relay.shared.no_xpeer.store(off, Ordering::SeqCst);
        let tcp = tokio::net::TcpStream::connect(relay.address).await.unwrap();
        let (_, response) = tokio_tungstenite::client_async_tls_with_config(
            upgrade(secret, phone),
            tcp,
            None,
            Some(tokio_tungstenite::Connector::Rustls(relay.dial().tls)),
        )
        .await
        .unwrap();
        assert_eq!(
            response
                .headers()
                .get("fuigo-xpeer")
                .map(|value| value.to_str().unwrap()),
            expected
        );
    }
}
