//! The computer's link to the Murage Remote relay (design 3.3; `W-REMOTE-WIRE.md`, whose Amendments win).
//!
//! One outbound WebSocket per interactive process, following `agent/relay.rs` for the proxy, the TLS connect, the
//! keepalive and the 1-60 s backoff without sharing its code (design 2). The bearer goes only to the compiled relay,
//! on the upgrade and on `renew`; the refresh token never leaves `auth`. Nothing in the product starts a link yet
//! (REM/R3), and with Remote off or no compiled relay [`Link::run`] returns before any contact.

use std::future::Future;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use futures_util::{SinkExt as _, StreamExt as _};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{
    self, Message,
    client::IntoClientRequest as _,
    protocol::{CloseFrame, frame::coding::CloseCode},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::auth::{AuthError, RelayAccess, Session, Sessions};
use super::devices::PeerPin;
use super::devices::{
    CounterObservation, DeviceStore, PairingCounters, PeerCounters, PeerRow, PeerStore,
};
use super::keys::{PeerKey, StaticKey, key_id};
use super::noise::{Handshake, PeerBinding};
use super::peer::{Answer, Exchange, Side, Step};
use super::peer_pairing::{MachinePairing, PairingEvent};
use super::wire::{Endpoint, Frame, Role, Route};
use crate::peer_inbox::directory::PeerDirectory;
use crate::peer_inbox::xpeer::{MachineGrant, Route as MachineRoute, VerifiedOrigin};
use fuigo_peer::{HostId, Op, Reply};

/// The release relay, compiled in and never configured (design 4). `super::RELAY_URL` stays empty until MW ships.
pub const RELAY_WSS: &str = "wss://remote.murage.ai/v1/remote/ws";
const CONTROLS: &[&str] = &[
    "renew",
    "sessions",
    "remove",
    "unpair-all",
    "logout",
    "logout-all",
];
const RELAY: Endpoint = [0; 8];
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// The largest wire message is a full transport chunk (17 + 61,463 bytes); anything near the platform default of
/// 64 MiB is refused by the socket before it is buffered.
const MAX_MESSAGE: usize = 64 * 1024;
/// The relay's block list holds at most 256 sessions (DO revocation boundaries); a longer one is a hostile relay.
const MAX_BLOCKED: usize = 256;
/// KK tunnels remembered with their phone session, for SESSION_REMOVED; at most 16 phones per account reach a host.
const MAX_TUNNELS: usize = 64;

/// The phone session (S) behind each KK tunnel this host was offered, so a removal ends the established tunnels of
/// that session too, not only its next handshake (wire: "apply it in order before further sends").
#[derive(Default)]
struct Tunnels {
    open: std::collections::VecDeque<(Endpoint, [u8; 32])>,
    ended: std::collections::VecDeque<Endpoint>,
}

impl Tunnels {
    fn opened(&mut self, from: Endpoint, session: [u8; 32]) {
        self.open.retain(|(endpoint, _)| *endpoint != from);
        if self.open.len() >= MAX_TUNNELS {
            self.open.pop_front();
        }
        self.open.push_back((from, session));
    }

    fn lost(&mut self, departed: Endpoint) {
        self.open.retain(|(endpoint, _)| *endpoint != departed);
        self.ended.retain(|endpoint| *endpoint != departed);
    }

    /// Forget and return every endpoint whose session is blocked now; its later KK traffic is dropped.
    fn end_blocked(&mut self, blocked: &[[u8; 32]]) -> Vec<Endpoint> {
        let mut gone = Vec::new();
        self.open.retain(|(endpoint, session)| {
            let keep = !blocked.contains(session);
            if !keep {
                gone.push(*endpoint);
            }
            keep
        });
        for endpoint in &gone {
            if self.ended.len() >= MAX_BLOCKED {
                self.ended.pop_front();
            }
            self.ended.push_back(*endpoint);
        }
        gone
    }

    fn is_ended(&self, from: &Endpoint) -> bool {
        self.ended.contains(from)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LinkError {
    #[error("Fuigo Remote refused a relay destination.")]
    Destination,
}

/// What the footer shows. Only a named refusal from Members Auth signs out (R-408, R-409); a relay refusal, a lost
/// answer or a relay `retry` is "reconnecting"; no pairing that still qualifies is "pair again".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Off,
    Connecting,
    Ready,
    Reconnecting,
    SignedOut,
    PairAgain,
}

impl Status {
    pub fn message(self) -> &'static str {
        match self {
            Self::Off => "Remote is off.",
            Self::Connecting => "Connecting to Murage Remote.",
            Self::Ready => "Connected to Murage Remote.",
            Self::Reconnecting => "Murage Remote is reconnecting.",
            Self::SignedOut => {
                "Signed out of Murage Remote. Run fuigo remote login to sign in again."
            }
            Self::PairAgain => "Pair again at the terminal.",
        }
    }
}

/// The exact destination: equal byte for byte to its compiled pin, `wss` or `https` on the default port, no user
/// information, query or fragment, no address literal or local name, and admitted by the shared service gate.
pub fn gate(url: &str, pinned: &str) -> Result<url::Url, LinkError> {
    let parsed = url::Url::parse(url).map_err(|_| LinkError::Destination)?;
    let host = parsed.host_str().unwrap_or_default();
    let local = host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok()
        || host == "localhost"
        || host.ends_with(".localhost");
    if url != pinned
        || parsed.as_str() != url
        || !matches!(parsed.scheme(), "wss" | "https")
        || parsed.port().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || host.is_empty()
        || local
        || !parsed.path().starts_with("/v1/remote/")
        // No percent-encoding or other ambiguous spelling: letters, digits, `-` and `/` only.
        || !parsed
            .path()
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'/')
    {
        return Err(LinkError::Destination);
    }
    let origin = format!("https://{host}");
    crate::auth::session_delivery::service_session_url_gate(
        &format!("{origin}{}", parsed.path()),
        Some(&origin),
        "remote_relay",
    )
    .map_err(|_| LinkError::Destination)?;
    Ok(parsed)
}

/// Where the link connects. Release builds can only build [`Destination::release`].
#[derive(Clone)]
pub struct Destination {
    wss: &'static str,
    #[cfg(any(test, feature = "test-support"))]
    dial: Option<Dial>,
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
pub struct Dial {
    pub address: std::net::SocketAddr,
    pub tls: Arc<rustls::ClientConfig>,
    pub root: reqwest::Certificate,
}

impl Destination {
    /// `None` while the release pin is empty: no relay access at all.
    pub fn release() -> Option<Self> {
        let wss = super::RELAY_URL.filter(|url| *url == RELAY_WSS)?;
        gate(wss, RELAY_WSS).ok()?;
        Some(Self {
            wss,
            #[cfg(any(test, feature = "test-support"))]
            dial: None,
        })
    }

    /// The compiled fixture origin, admitted only in test builds (design 3.3, "Reference relay").
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture(wss: &'static str, dial: Dial) -> Self {
        Self {
            wss,
            dial: Some(dial),
        }
    }

    fn host(&self) -> Result<String, LinkError> {
        let url = gate(self.wss, self.wss)?;
        Ok(url.host_str().unwrap_or_default().to_owned())
    }

    /// One HTTPS control under `/v1/remote/` on the relay's own origin, by name.
    pub fn control(&self, name: &str) -> Result<url::Url, LinkError> {
        if !CONTROLS.contains(&name) {
            return Err(LinkError::Destination);
        }
        let raw = format!("https://{}/v1/remote/{name}", self.host()?);
        gate(&raw, &raw)
    }

    fn http(&self) -> Option<reqwest::Client> {
        let host = self.host().ok()?;
        let _ = &host;
        fuigo_extra_ca::build_reqwest_client(|builder| {
            let builder = builder
                .https_only(true)
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none());
            #[cfg(any(test, feature = "test-support"))]
            if let Some(dial) = &self.dial {
                return builder
                    .no_proxy()
                    .resolve(&host, dial.address)
                    .add_root_certificate(dial.root.clone());
            }
            builder
        })
        .ok()
    }
}

/// The source of the relay bearer: Members sign-in in the product, synthetic identities in the fixture tests.
pub trait Access: Send + Sync + 'static {
    /// `expired` asks for a checked renewal after the relay refused this session's token.
    fn access(
        &self,
        expired: Option<Session>,
    ) -> impl Future<Output = Result<RelayAccess, AuthError>> + Send;

    /// Whether `session` is still the saved login, read on every ping: a local logout in any process ends an open
    /// link within one ping interval, not at the next rotation.
    fn signed_in(&self, session: &Session) -> bool;
}

impl Access for Sessions {
    fn access(
        &self,
        expired: Option<Session>,
    ) -> impl Future<Output = Result<RelayAccess, AuthError>> + Send {
        self.relay_access(expired)
    }

    fn signed_in(&self, session: &Session) -> bool {
        self.state()
            .is_some_and(|now| now.sub == session.sub && now.session_id == session.session_id)
    }
}

/// Events for the pager endpoint (REM/R3). Peer frames arrive only after `HOST_READY`.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Ready(Endpoint),
    Peer {
        kind: u8,
        from: Endpoint,
        payload: Vec<u8>,
    },
    Lost(Endpoint),
    Down,
    /// Machine traffic (W-XPEER §§2.3, 3.1), only while the machine switch is on; nothing reaches the pager before X2b.
    Machine(MachineEvent),
}

/// The second readiness barrier and what passes it. Phones never cause one of these.
#[derive(Debug, PartialEq, Eq)]
pub enum MachineEvent {
    /// The relay acknowledged this host's peer counter (20 after 19): offers and machine traffic may start.
    Ready(Endpoint),
    /// The participating hosts of this account, this one included (21).
    Presence(Vec<MachineSeen>),
    /// A participating host went away (22): end its tunnel and handshakes, and a pairing with it.
    Lost(Endpoint),
    /// A frame of a host that is still there was refused per message: end its tunnel only. A stale pin's knock after
    /// a one-sided revoke never ends a new pairing with that machine.
    Refused(Endpoint),
    /// The peer role ended on this socket (withdrawn, unsaved or lower counter, switch off): end every machine tunnel.
    /// A withdrawal this link decided carries the attempt id it read then (R-473); `None` (a counter change) ends any.
    Down(Option<u64>),
    /// One frame of kinds 23 to 28 from another machine, past the peer barrier and the per-message checks.
    Frame {
        kind: u8,
        from: Endpoint,
        payload: Vec<u8>,
    },
}

/// One row of 21. Presence proves nothing about a machine: it only finds candidates (W-XPEER §2.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineSeen {
    pub endpoint: Endpoint,
    pub machine_id: [u8; 16],
    pub label: String,
}

fn machine_rows(payload: &[u8]) -> Vec<MachineSeen> {
    // The wire layer validated the shape (WIRE 6 payload); a short read here only ends the list.
    let mut rows = Vec::new();
    let mut rest = payload.get(1..).unwrap_or_default();
    while let Some((fixed, tail)) = rest.split_first_chunk::<24>() {
        let Some((&length, tail)) = tail.split_first() else {
            break;
        };
        let Some((label, tail)) = tail.split_at_checked(usize::from(length)) else {
            break;
        };
        rows.push(MachineSeen {
            endpoint: fixed[..8].try_into().unwrap_or_default(),
            machine_id: fixed[8..].try_into().unwrap_or_default(),
            label: String::from_utf8_lossy(label).into_owned(),
        });
        rest = tail;
    }
    rows
}

/// A peer frame from the pager endpoint; sent only while ready, never queued across a reconnect.
pub struct Outgoing {
    pub kind: u8,
    pub to: Endpoint,
    pub payload: Vec<u8>,
}

pub struct Handle {
    pub status: watch::Receiver<Status>,
    pub events: mpsc::Receiver<Event>,
    pub send: mpsc::Sender<Outgoing>,
    /// The pairing counter this link last observed for the signed-in account, set before `Ready`: offers and the
    /// endpoint's gate use it, never a fresh load that may be older when a mark could not be saved.
    pub observed: watch::Receiver<Option<(Uuid, u64)>>,
    /// Machine pairing for the pager's screens (R-453): present only with the machine switch on at spawn.
    pub machines: Option<MachineControl>,
    /// R-460 (2): the pair references of paired machines whose tunnel's first hello met another wire version (the
    /// Machines screen shows `peer::UPDATE_GUIDANCE` for them). A route that comes up, or a pin that is gone, clears
    /// its entry. Always empty with the machine switch off.
    pub incompatible: watch::Receiver<std::collections::BTreeSet<[u8; 16]>>,
    /// R-461: the pair references with a live route, installed after the tunnel's authenticated hellos (§2.3), never
    /// from relay presence. The route's end or a pin that is gone removes the entry. Always empty with the switch off.
    pub online: watch::Receiver<std::collections::BTreeSet<[u8; 16]>>,
    /// The phone sessions the relay reports removed on this connection (HOST_STATE and SESSION_REMOVED): their push
    /// registrations get nothing, even where the store is read-only and keeps them on disk.
    pub blocked: watch::Receiver<Vec<[u8; 32]>>,
    cancel: CancellationToken,
}

impl Handle {
    /// A handle over channels the caller drives itself, with no relay task behind it: nothing connects (the pager's
    /// tests of its event-loop wiring).
    pub fn detached(
        status: watch::Receiver<Status>,
        events: mpsc::Receiver<Event>,
        send: mpsc::Sender<Outgoing>,
        observed: watch::Receiver<Option<(Uuid, u64)>>,
    ) -> Self {
        Self {
            status,
            events,
            send,
            observed,
            machines: None,
            incompatible: watch::channel(Default::default()).1,
            online: watch::channel(Default::default()).1,
            blocked: watch::channel(Vec::new()).1,
            cancel: CancellationToken::new(),
        }
    }

    /// The removed sessions a detached handle reports.
    pub fn with_blocked(mut self, blocked: watch::Receiver<Vec<[u8; 32]>>) -> Self {
        self.blocked = blocked;
        self
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Clone, Copy)]
struct Timing {
    backoff_base: Duration,
    backoff_max: Duration,
    ping: Duration,
    retry: Duration,
}

const TIMING: Timing = Timing {
    backoff_base: Duration::from_secs(1),
    backoff_max: Duration::from_secs(60),
    ping: Duration::from_secs(15),
    retry: Duration::from_secs(5),
};

pub struct Link<A> {
    access: Arc<A>,
    home: PathBuf,
    label: String,
    enabled: bool,
    destination: Option<Destination>,
    timing: Timing,
    /// Set while the pager shows a pairing offer: only then may the link run with no qualifying pairing (the first
    /// pairing of a machine). Without it, no pairing means no connection.
    offer: Option<Arc<AtomicBool>>,
    observed: watch::Sender<Option<(Uuid, u64)>>,
    blocked: watch::Sender<Vec<[u8; 32]>>,
    /// The machine switch (`super::machines_enabled`, off in production), asked per message; tests inject it.
    machines: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Set while a machine pairing offer or an entered paste is live (X1): the peer role may join with no grant.
    machine_pairing: Option<Arc<AtomicBool>>,
    /// The machine driver's current attempt id, stored after `machine_pairing` (R-473).
    machine_attempt: Arc<AtomicU64>,
    /// The account and peer counter K this link acknowledged last (19): machine attempts capture it.
    peer_observed: watch::Sender<Option<(Uuid, u64)>>,
    /// The link drives machine events itself (production); X1's link tests read them from the event queue instead.
    drive_machines: bool,
    /// The machine driver's frames: drained apart from the pager's, so they never wait for the phone barrier.
    machine_outgoing: Option<mpsc::Receiver<Outgoing>>,
    /// Poked by the machine driver when `machine_pairing` changes, so the peer role joins at once (R-460 (5)).
    machine_wake: Option<Arc<tokio::sync::Notify>>,
    #[cfg(any(test, feature = "test-support"))]
    machine_directory: Option<Arc<PeerDirectory>>,
    /// Tests: the wire version this machine's tunnel exchange speaks (another release).
    #[cfg(test)]
    wire_version: Option<u32>,
    /// Tests: the tunnel hello this machine sends instead of its own (a forged-hello witness).
    #[cfg(test)]
    forged_hello: Option<Vec<u8>>,
    /// Tests: a withdrawal stops at each named point until the test answers (R-475 witnesses).
    #[cfg(test)]
    checkpoints: Option<Checkpoints>,
}

#[cfg(test)]
type Checkpoints = mpsc::Sender<(&'static str, tokio::sync::oneshot::Sender<()>)>;

enum End {
    /// No Members client in this build: remote is off, not signed out (REM/R2 review point 3).
    Off,
    SignedOut,
    PairAgain,
    Stopped,
    Retry {
        ready: bool,
        at_once: bool,
    },
}

const RETRY: End = End::Retry {
    ready: false,
    at_once: false,
};

enum Renewal {
    Done,
    Denied,
    Gone,
    Later(Duration),
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// This machine's pairing state for one connection.
struct Pairings {
    store: DeviceStore,
    counters: PairingCounters,
    host_key: StaticKey,
    /// Loaded only when the machine switch was on at the start of the connection: off reads no peers.json.
    machines: Option<Machines>,
}

struct Machines {
    store: PeerStore,
    counters: PeerCounters,
}

impl Pairings {
    /// Machine grants that qualify now (W-XPEER §2.4); zero when the switch was off at connect.
    fn machine_grants(&mut self, sub: Uuid) -> usize {
        let Self {
            machines, host_key, ..
        } = self;
        machines.as_mut().map_or(0, |machines| {
            machines
                .store
                .qualifying(sub, &machines.counters, host_key)
                .len()
        })
    }
}

/// The next frame of the machine driver; never ready once the driver is gone.
async fn machine_out(outgoing: &mut Option<mpsc::Receiver<Outgoing>>) -> Outgoing {
    if let Some(receiver) = outgoing
        && let Some(out) = receiver.recv().await
    {
        return out;
    }
    *outgoing = None;
    std::future::pending().await
}

/// Wakes when the machine driver changes the pairing flag; never without a driver.
async fn machine_wake(wake: Option<&tokio::sync::Notify>) {
    match wake {
        Some(wake) => wake.notified().await,
        None => std::future::pending().await,
    }
}

/// Device-store work can wait up to 10 s on a lock that a sandboxed command may hold: never on a runtime thread.
async fn off_runtime<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(work).await.ok()
}

async fn with_pairings<T: Send + 'static>(
    pairings: &Arc<std::sync::Mutex<Pairings>>,
    work: impl FnOnce(&mut Pairings) -> T + Send + 'static,
) -> Option<T> {
    let pairings = pairings.clone();
    off_runtime(move || work(&mut pairings.lock().unwrap_or_else(|e| e.into_inner()))).await
}

impl<A: Access> Link<A> {
    pub fn new(access: Arc<A>, home: &Path, label: &str) -> Self {
        Self {
            access,
            home: home.to_owned(),
            label: if super::offer::valid_label(label) {
                label.to_owned()
            } else {
                "Fuigo".to_owned()
            },
            enabled: super::enabled(),
            destination: Destination::release(),
            timing: TIMING,
            offer: None,
            observed: watch::channel(None).0,
            blocked: watch::channel(Vec::new()).0,
            machines: Arc::new(reread_every(PIN_REREAD, super::machines_enabled)),
            machine_pairing: None,
            machine_attempt: Arc::new(AtomicU64::new(0)),
            peer_observed: watch::channel(None).0,
            drive_machines: cfg!(not(test)),
            machine_outgoing: None,
            machine_wake: None,
            #[cfg(any(test, feature = "test-support"))]
            machine_directory: None,
            #[cfg(test)]
            wire_version: None,
            #[cfg(test)]
            forged_hello: None,
            #[cfg(test)]
            checkpoints: None,
        }
    }

    /// Join the peer role also with no machine grant while `live` is set (a machine pairing in progress).
    pub fn with_machine_pairing(mut self, live: Arc<AtomicBool>) -> Self {
        self.machine_pairing = Some(live);
        self
    }

    fn machine_pairing_live(&self) -> bool {
        self.machine_pairing
            .as_ref()
            .is_some_and(|live| live.load(Ordering::SeqCst))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_machines(mut self, on: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.machines = on;
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_machine_driver(mut self) -> Self {
        self.drive_machines = true;
        self
    }

    /// The peer directory machine routes go to (tests run two machines in one process; production uses the
    /// process's own inbox).
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_machine_directory(mut self, dir: Arc<PeerDirectory>) -> Self {
        self.machine_directory = Some(dir);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_forged_hello(mut self, hello: Vec<u8>) -> Self {
        self.forged_hello = Some(hello);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_wire_version(mut self, version: u32) -> Self {
        self.wire_version = Some(version);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_checkpoints(mut self, checkpoints: Checkpoints) -> Self {
        self.checkpoints = Some(checkpoints);
        self
    }

    /// Tests: during a withdrawal, report `at` and wait for the test's answer.
    #[cfg(test)]
    async fn checkpoint(&self, withdrawing: bool, at: &'static str) {
        if let (true, Some(checkpoints)) = (withdrawing, &self.checkpoints) {
            let (go, answered) = tokio::sync::oneshot::channel();
            if checkpoints.send((at, go)).await.is_ok() {
                let _ = answered.await;
            }
        }
    }

    /// Tests: pin the keepalive (after `with_destination`), so nothing but the event under test wakes the loop.
    #[cfg(test)]
    pub(crate) fn with_ping(mut self, ping: Duration) -> Self {
        self.timing.ping = ping;
        self
    }

    /// Run also with no qualifying pairing while `live` is set: the pager sets it for the lifetime of an offer.
    pub fn with_offer(mut self, live: Arc<AtomicBool>) -> Self {
        self.offer = Some(live);
        self
    }

    fn offer_live(&self) -> bool {
        self.offer
            .as_ref()
            .is_some_and(|live| live.load(Ordering::SeqCst))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_destination(mut self, destination: Destination, enabled: bool) -> Self {
        self.destination = Some(destination);
        self.enabled = enabled;
        self.timing = Timing {
            backoff_base: Duration::from_millis(20),
            backoff_max: Duration::from_millis(200),
            ping: Duration::from_millis(300),
            retry: Duration::from_millis(50),
        };
        self
    }

    pub fn spawn(self) -> Handle {
        let (status, status_rx) = watch::channel(Status::Off);
        let (events, events_rx) = mpsc::channel(64);
        let (send, outgoing) = mpsc::channel(64);
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let observed = self.observed.subscribe();
        let blocked = self.blocked.subscribe();
        let (incompatible_tx, incompatible) = watch::channel(Default::default());
        let (online_tx, online) = watch::channel(Default::default());
        let (this, events, machines) =
            self.machine_driver(events, &cancel, incompatible_tx, online_tx);
        tokio::spawn(async move { this.run(status, events, outgoing, stop).await });
        Handle {
            status: status_rx,
            events: events_rx,
            send,
            observed,
            machines,
            incompatible,
            online,
            blocked,
            cancel,
        }
    }

    /// With the machine switch on (read once here, as the store load is per connection) the link drives machine
    /// events itself: 17 to 28 never reach the pager's event loop, and pairing joins the peer role while it is live.
    /// Switch off: nothing new runs and the events go straight through.
    fn machine_driver(
        self,
        events: mpsc::Sender<Event>,
        cancel: &CancellationToken,
        incompatible: watch::Sender<std::collections::BTreeSet<[u8; 16]>>,
        online: watch::Sender<std::collections::BTreeSet<[u8; 16]>>,
    ) -> (Self, mpsc::Sender<Event>, Option<MachineControl>) {
        let relay = self.destination.as_ref().map(|destination| destination.wss);
        let (true, Some(relay)) = (self.drive_machines && (self.machines)(), relay) else {
            return (self, events, None);
        };
        let live = Arc::new(AtomicBool::new(false));
        let mut this = self.with_machine_pairing(live.clone());
        let wake = Arc::new(tokio::sync::Notify::new());
        this.machine_wake = Some(wake.clone());
        let (send, machine_outgoing) = mpsc::channel(64);
        this.machine_outgoing = Some(machine_outgoing);
        let (link_events, mut from_link) = mpsc::channel(64);
        let (machine_tx, machine_rx) = mpsc::channel(64);
        let (commands, command_rx) = mpsc::channel(8);
        let (pairing_tx, pairing_rx) = mpsc::channel(16);
        let (requests, request_rx) = mpsc::channel(64);
        let (served, served_rx) = mpsc::channel(64);
        tokio::spawn(async move {
            while let Some(event) = from_link.recv().await {
                match event {
                    // A stopped driver never holds back the pager's events.
                    Event::Machine(event) => drop(machine_tx.send(event).await),
                    other => {
                        if events.send(other).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let driver = MachineDriver {
            home: this.home.clone(),
            label: this.label.clone(),
            relay,
            peer_observed: this.peer_observed.subscribe(),
            live,
            published: this.machine_attempt.clone(),
            wake,
            incompatible,
            online,
            send,
            events: pairing_tx,
            me: None,
            presence: Vec::new(),
            pairing: None,
            waiting: None,
            started_under: None,
            attempt: 0,
            tunnels: super::tunnel::Tunnels::new(
                super::tunnel::MACHINE,
                super::tunnel::MAX_MACHINE_TUNNELS,
            ),
            links: std::collections::HashMap::new(),
            link_ids: 0,
            requests,
            served,
            pins_due: Instant::now(),
            #[cfg(any(test, feature = "test-support"))]
            directory: this.machine_directory.clone(),
            #[cfg(test)]
            forged_hello: this.forged_hello.clone(),
            #[cfg(test)]
            wire_version: this.wire_version,
        };
        tokio::spawn(driver.run(
            machine_rx,
            command_rx,
            request_rx,
            served_rx,
            cancel.clone(),
        ));
        (
            this,
            link_events,
            Some(MachineControl {
                commands,
                events: pairing_rx,
            }),
        )
    }

    /// The reconnect loop. Remote off or no compiled relay: no contact of any kind.
    pub async fn run(
        mut self,
        status: watch::Sender<Status>,
        events: mpsc::Sender<Event>,
        mut outgoing: mpsc::Receiver<Outgoing>,
        cancel: CancellationToken,
    ) {
        let (true, Some(destination)) = (self.enabled, self.destination.clone()) else {
            status.send_replace(Status::Off);
            return;
        };
        let Some(http) = destination.http() else {
            status.send_replace(Status::Off);
            return;
        };
        let mut expired = None;
        let mut machine_outgoing = self.machine_outgoing.take();
        let mut attempt = 0u32;
        // Set while 4002 closes follow each other: only the first reconnects at once, the rest back off.
        let mut repeated_4002 = false;
        loop {
            status.send_replace(Status::Connecting);
            let end = tokio::select! {
                _ = cancel.cancelled() => End::Stopped,
                end = self.session(&destination, &http, &status, &events, &mut outgoing, &mut machine_outgoing, &mut expired, &cancel) => end,
            };
            // The pager hears `Down` even when its queue is full (REM/R3 review note 5); only a stop skips it.
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = events.send(Event::Down) => {}
            }
            let delay = match end {
                End::Stopped => return,
                End::Off => {
                    status.send_replace(Status::Off);
                    return;
                }
                End::SignedOut => {
                    status.send_replace(Status::SignedOut);
                    return;
                }
                End::PairAgain => {
                    status.send_replace(Status::PairAgain);
                    return;
                }
                End::Retry { ready, at_once } => {
                    status.send_replace(Status::Reconnecting);
                    if ready && !repeated_4002 {
                        attempt = 0;
                    }
                    if at_once && !repeated_4002 {
                        repeated_4002 = true;
                        Duration::ZERO
                    } else {
                        repeated_4002 &= at_once;
                        attempt = attempt.saturating_add(1);
                        self.backoff(attempt)
                    }
                }
            };
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }

    /// Jittered, doubling from the base to the cap (1-60 s in the product).
    fn backoff(&self, attempt: u32) -> Duration {
        let base = self.timing.backoff_base.as_millis() as u64;
        let cap = self.timing.backoff_max.as_millis() as u64;
        let high = base
            .saturating_mul(1 << attempt.saturating_sub(1).min(6))
            .min(cap);
        Duration::from_millis(rand::random_range(base..=high.max(base)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn session(
        &self,
        destination: &Destination,
        http: &reqwest::Client,
        status: &watch::Sender<Status>,
        events: &mpsc::Sender<Event>,
        outgoing: &mut mpsc::Receiver<Outgoing>,
        machine_outgoing: &mut Option<mpsc::Receiver<Outgoing>>,
        expired: &mut Option<Session>,
        cancel: &CancellationToken,
    ) -> End {
        let access = match self.access.access(expired.take()).await {
            Ok(access) => access,
            Err(AuthError::Unavailable) => return End::Off,
            Err(AuthError::SignedOut | AuthError::SessionChanged) => return End::SignedOut,
            Err(_) => return RETRY,
        };
        let home = self.home.clone();
        let with_machines = (self.machines)();
        let Some(Some(pairings)) = off_runtime(move || {
            let host_key = StaticKey::read(&home).ok()?;
            let mut store = DeviceStore::new(&home);
            let counters = PairingCounters::load(&mut store);
            let machines = with_machines.then(|| {
                let mut store = PeerStore::new(&home);
                let counters = PeerCounters::load(&mut store, &host_key);
                Machines { store, counters }
            });
            Some(Pairings {
                store,
                counters,
                host_key,
                machines,
            })
        })
        .await
        else {
            return End::PairAgain;
        };
        let pairings = Arc::new(std::sync::Mutex::new(pairings));
        let sub = access.session.sub;
        let qualifying = move |pairings: &mut Pairings| {
            let Pairings {
                store,
                counters,
                host_key,
                ..
            } = pairings;
            store.qualifying(sub, counters, host_key)
        };
        let Some((count, mark, mut machine_grants)) = with_pairings(&pairings, move |p| {
            (qualifying(p), p.counters.mark(sub), p.machine_grants(sub))
        })
        .await
        else {
            return End::PairAgain;
        };
        if count == 0 && machine_grants == 0 && !self.offer_live() && !self.machine_pairing_live() {
            return End::PairAgain;
        }
        self.observed.send_replace(Some((sub, mark)));
        let host_id = key_id(
            &with_pairings(&pairings, |p| p.host_key.public())
                .await
                .unwrap_or_default(),
        );
        let (socket, xpeer) = match connect(destination, access.bearer()).await {
            Ok(connected) => connected,
            Err(Some(status)) if status == 401 || status == 403 => {
                // A relay denial is not a sign-out: the next round asks Members Auth, whose answer decides.
                *expired = Some(access.session);
                return RETRY;
            }
            Err(_) => return RETRY,
        };
        let (mut sink, mut stream) = socket.split();
        let mut session = access.session;
        let mut bearer = zeroize::Zeroizing::new(access.bearer().to_owned());
        drop(access);
        let mut me: Option<Endpoint> = None;
        let mut applied: Option<u64> = None;
        let mut acked: Option<u64> = None;
        let mut registered = false;
        let mut ready = false;
        let mut deadline: Option<Instant> = None;
        let mut assigned_check: Option<u64> = None;
        let mut renew_at: Option<Instant> = None;
        let mut rotate_at = at_unix_ms(session.expiry.saturating_sub(60).saturating_mul(1000));
        let mut blocked: Vec<[u8; 32]> = Vec::new();
        let mut tunnels = Tunnels::default();
        let mut awaiting_pong = false;
        // The peer role (W-XPEER §3.1): joined with 17, counter acknowledged with 19, ready on the matching 20.
        let mut machine_joined = false;
        let mut machine_ever = false;
        let mut peer_acked: Option<u64> = None;
        let mut peer_ready = false;
        // The last 21 handed on since this socket became machine-ready: the hub repeats an identical one (a wake).
        let mut presence: Option<Vec<u8>> = None;
        let mut ping =
            tokio::time::interval_at(Instant::now() + self.timing.ping, self.timing.ping);
        // A long wait inside the loop (a renewal, a rotation) never makes two ticks fire back to back.
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let far = || Instant::now() + Duration::from_secs(86_400);
        macro_rules! close {
            ($code:expr) => {{
                let _ = sink
                    .send(Message::Close(Some(CloseFrame {
                        code: $code,
                        reason: "".into(),
                    })))
                    .await;
            }};
        }
        loop {
            // H gates all output until it applied HOST_STATE and holds a valid lease.
            if let (Some(counter), Some(_), None) = (applied, deadline, acked) {
                let mut frames = Vec::new();
                if !registered {
                    let mut register = host_id.to_vec();
                    register.push(self.label.len() as u8);
                    register.extend(self.label.as_bytes());
                    frames.push((2, register));
                }
                frames.push((3, counter.to_be_bytes().to_vec()));
                for (kind, payload) in frames {
                    let Ok(bytes) = (Frame {
                        kind,
                        from: RELAY,
                        to: RELAY,
                        payload: &payload,
                    })
                    .encode(Route::Client(Role::Host)) else {
                        return RETRY;
                    };
                    if sink.send(Message::binary(bytes)).await.is_err() {
                        return RETRY;
                    }
                }
                registered = true;
                acked = Some(counter);
            }
            // Join the peer role only after 4, with the relay's header, the switch, and a grant or a live pairing;
            // withdraw when that ends. Without all of them nothing of 17 to 28 is ever sent.
            if ready && xpeer {
                // Read before `live` (the driver stores it after): an attempt begun after this decision has a newer
                // id, so the withdrawal below never burns it (R-473).
                let seen = self.machine_attempt.load(Ordering::SeqCst);
                let mut want =
                    (self.machines)() && (machine_grants > 0 || self.machine_pairing_live());
                if machine_joined && !want && (self.machines)() {
                    // A pairing that just ended saved its grant after the last read (pairing frames reread nothing):
                    // reread before withdrawing, or the role drops until the next ping, 15 s later.
                    machine_grants = with_pairings(&pairings, move |p| p.machine_grants(sub))
                        .await
                        .unwrap_or(0);
                    want = machine_grants > 0 || self.machine_pairing_live();
                }
                let withdrawing = machine_joined && !want;
                #[cfg(test)]
                self.checkpoint(withdrawing, "withdraw").await;
                // `live` once more right before the off (R-475): an attempt begun since the decision keeps the role,
                // so the other machine sees no departure that fails its IK1. With the switch off the role goes.
                if withdrawing && (self.machines)() && self.machine_pairing_live() {
                    want = true;
                }
                #[cfg(test)]
                self.checkpoint(withdrawing, if want { "kept" } else { "off" })
                    .await;
                if want != machine_joined {
                    let Ok(bytes) = (Frame {
                        kind: 17,
                        from: RELAY,
                        to: RELAY,
                        payload: &[1, u8::from(want)],
                    })
                    .encode(Route::Client(Role::Host)) else {
                        return RETRY;
                    };
                    if sink.send(Message::binary(bytes)).await.is_err() {
                        return End::Retry {
                            ready,
                            at_once: false,
                        };
                    }
                    machine_joined = want;
                    machine_ever |= want;
                    peer_acked = None;
                    if std::mem::take(&mut peer_ready) {
                        let _ = events
                            .send(Event::Machine(MachineEvent::Down(Some(seen))))
                            .await;
                    }
                }
            }
            let lost = End::Retry {
                ready,
                at_once: false,
            };
            tokio::select! {
                _ = cancel.cancelled() => {
                    close!(CloseCode::Normal);
                    return End::Stopped;
                }
                () = machine_wake(self.machine_wake.as_deref()) => {}
                _ = ping.tick() => {
                    // A logout in this or another process ends the link here, whatever the relay says.
                    if !self.access.signed_in(&session) {
                        close!(CloseCode::Normal);
                        return End::SignedOut;
                    }
                    // Reconnect if no pong came by the next ping.
                    if awaiting_pong || sink.send(Message::text("ping")).await.is_err() {
                        return lost;
                    }
                    awaiting_pong = true;
                    // A pairing saved or revoked meanwhile decides whether the peer role stays joined.
                    if machine_ever || self.machine_pairing_live() {
                        machine_grants = with_pairings(&pairings, move |p| p.machine_grants(sub)).await.unwrap_or(0);
                    }
                }
                _ = tokio::time::sleep_until(deadline.unwrap_or_else(far)), if deadline.is_some() => {
                    // Both ends stop at the deadline.
                    close!(CloseCode::Normal);
                    return lost;
                }
                _ = tokio::time::sleep_until(renew_at.unwrap_or_else(far)), if renew_at.is_some() && me.is_some() => {
                    renew_at = None;
                    let renewal = renew(destination, http, me.unwrap_or(RELAY), &bearer, self.timing.retry).await;
                    // The wait is not the relay's silence: give the pong a full interval again.
                    ping.reset();
                    match renewal {
                        Renewal::Done => {}
                        Renewal::Denied => {
                            *expired = Some(session);
                            close!(CloseCode::Normal);
                            return lost;
                        }
                        Renewal::Gone => return lost,
                        Renewal::Later(after) => {
                            let next = Instant::now() + after;
                            renew_at = deadline.filter(|deadline| next < *deadline).map(|_| next);
                        }
                    }
                }
                _ = tokio::time::sleep_until(rotate_at) => {
                    let next = self.access.access(None).await;
                    ping.reset();
                    match next {
                        Ok(next) if next.bearer() != bearer.as_str() => {
                            // Present the replacement once, combined with any due renewal.
                            bearer = zeroize::Zeroizing::new(next.bearer().to_owned());
                            session = next.session;
                            renew_at = Some(Instant::now());
                            rotate_at = at_unix_ms(session.expiry.saturating_sub(60).saturating_mul(1000));
                        }
                        Ok(_) => rotate_at = Instant::now() + self.timing.retry,
                        Err(AuthError::Unavailable) => {
                            close!(CloseCode::Normal);
                            return End::Off;
                        }
                        Err(AuthError::SignedOut | AuthError::SessionChanged) => {
                            close!(CloseCode::Normal);
                            return End::SignedOut;
                        }
                        Err(_) => rotate_at = Instant::now() + self.timing.retry,
                    }
                }
                // The peer role runs independently of the phone barrier (§3.1): the driver's frames go out while the
                // phone barrier is down, so a stalled phone barrier never holds back the driver (or, through it, the
                // events behind its forwarder).
                out = machine_out(machine_outgoing) => {
                    if !(peer_ready && (23..=28).contains(&out.kind) && (self.machines)()) {
                        continue;
                    }
                    let Ok(bytes) = (Frame { kind: out.kind, from: RELAY, to: out.to, payload: &out.payload })
                        .encode(Route::Client(Role::Host)) else { continue };
                    if sink.send(Message::binary(bytes)).await.is_err() {
                        return lost;
                    }
                }
                out = outgoing.recv(), if ready => {
                    let Some(out) = out else { continue };
                    // Machine frames only past the second barrier and with the switch still on.
                    if (17..=28).contains(&out.kind) && !(peer_ready && (23..=28).contains(&out.kind) && (self.machines)()) {
                        continue;
                    }
                    let Ok(bytes) = (Frame { kind: out.kind, from: RELAY, to: out.to, payload: &out.payload })
                        .encode(Route::Client(Role::Host)) else { continue };
                    if sink.send(Message::binary(bytes)).await.is_err() {
                        return lost;
                    }
                }
                message = stream.next() => {
                    let bytes = match message {
                        Some(Ok(Message::Binary(bytes))) => bytes,
                        Some(Ok(Message::Text(text))) if text.as_str() == "pong" => {
                            awaiting_pong = false;
                            continue;
                        }
                        Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
                        Some(Ok(Message::Close(frame))) => {
                            return match frame.map(|frame| u16::from(frame.code)) {
                                // Definitive denial of this session: ask Members Auth before connecting again.
                                Some(4001) => {
                                    *expired = Some(session);
                                    lost
                                }
                                // Unpair all: read the new state at once (Amendment 2), never a sign-out.
                                Some(4002) => End::Retry { ready, at_once: true },
                                _ => lost,
                            };
                        }
                        Some(Ok(Message::Text(_))) => {
                            close!(CloseCode::Protocol);
                            return lost;
                        }
                        Some(Err(_)) | None => return lost,
                    };
                    let from_relay = bytes.get(1..9).is_some_and(|from| from == RELAY);
                    let kind = bytes.first().copied().unwrap_or_default();
                    let route = if from_relay {
                        Route::Control(Role::Host)
                    } else if machine_ever && (23..=28).contains(&kind) {
                        Route::Forwarded(Role::Host)
                    } else {
                        Route::Forwarded(Role::Phone)
                    };
                    let Ok(frame) = Frame::decode(&bytes, route) else {
                        close!(CloseCode::Protocol);
                        return lost;
                    };
                    // The first frame assigns this endpoint and is HOST_STATE.
                    if me.is_none() && frame.kind == 1 {
                        me = Some(frame.to);
                    }
                    if me != Some(frame.to) {
                        close!(CloseCode::Protocol);
                        return lost;
                    }
                    let payload = frame.payload;
                    // A host that never joined the peer role treats machine kinds as before: a protocol error.
                    if (17..=28).contains(&frame.kind) && !machine_ever {
                        close!(CloseCode::Protocol);
                        return lost;
                    }
                    match frame.kind {
                        1 => {
                            let counter = u64::from_be_bytes(payload[..8].try_into().unwrap_or_default());
                            blocked = payload[10..].chunks_exact(32).filter_map(|s| s.try_into().ok()).collect();
                            if blocked.len() > MAX_BLOCKED {
                                close!(CloseCode::Protocol);
                                return lost;
                            }
                            self.blocked.send_replace(blocked.clone());
                            for gone in tunnels.end_blocked(&blocked) {
                                let _ = events.send(Event::Lost(gone)).await;
                            }
                            let retired = blocked.clone();
                            let observed = with_pairings(&pairings, move |p| {
                                let observed = p.store.observe_counter(&mut p.counters, sub, counter);
                                if matches!(observed, CounterObservation::Current | CounterObservation::Increased) {
                                    p.store.retire_push(&retired);
                                }
                                (observed, qualifying(p), p.machine_grants(sub))
                            })
                            .await;
                            ping.reset();
                            match observed {
                                // The same four-part rule as at session start: machines keep a host with no phone.
                                Some((CounterObservation::Current | CounterObservation::Increased, 0, 0))
                                    if !self.offer_live() && !self.machine_pairing_live() =>
                                {
                                    close!(CloseCode::Normal);
                                    return End::PairAgain;
                                }
                                Some((CounterObservation::Current | CounterObservation::Increased, _, grants)) => {
                                    machine_grants = grants;
                                    self.observed.send_replace(Some((sub, counter)));
                                }
                                // Ignore a lower value and refuse service on an unsaved one; never acknowledge.
                                _ => {
                                    close!(CloseCode::Normal);
                                    return lost;
                                }
                            }
                            if applied != Some(counter) {
                                ready = false;
                                acked = None;
                            }
                            applied = Some(counter);
                        }
                        4 => {
                            if acked.is_some_and(|acked| acked.to_be_bytes() == payload) && !ready {
                                ready = true;
                                status.send_replace(Status::Ready);
                                let _ = events.send(Event::Ready(frame.to)).await;
                            }
                        }
                        7 => {
                            let field = |at: usize| u64::from_be_bytes(payload[at..at + 8].try_into().unwrap_or_default());
                            let (checked, until, renew) = (field(0), field(8), field(16));
                            if until <= now_ms() {
                                close!(CloseCode::Normal);
                                return lost;
                            }
                            deadline = Some(at_unix_ms(until));
                            if renew == 0 {
                                renew_at = None;
                            } else if assigned_check != Some(checked) {
                                // A duplicate assignment for the same check is ignored; an overdue one renews now.
                                assigned_check = Some(checked);
                                renew_at = Some(at_unix_ms(renew));
                            }
                        }
                        8 => {
                            let removed: [u8; 32] = payload.try_into().unwrap_or_default();
                            if blocked.contains(&removed) {
                                continue;
                            }
                            if blocked.len() >= MAX_BLOCKED {
                                close!(CloseCode::Protocol);
                                return lost;
                            }
                            blocked.push(removed);
                            self.blocked.send_replace(blocked.clone());
                            for gone in tunnels.end_blocked(&blocked) {
                                let _ = events.send(Event::Lost(gone)).await;
                            }
                            let retired = blocked.clone();
                            with_pairings(&pairings, move |p| p.store.retire_push(&retired)).await;
                            ping.reset();
                        }
                        9 => {
                            let departed = payload.try_into().unwrap_or_default();
                            tunnels.lost(departed);
                            let _ = events.send(Event::Lost(departed)).await;
                        }
                        18 if machine_joined => {
                            // A join or a new K suspends peer routing until 19 and the matching 20 (§2.4, R-405).
                            let value = u64::from_be_bytes(payload.try_into().unwrap_or_default());
                            let observed = with_pairings(&pairings, move |p| {
                                let machines = p.machines.as_mut()?;
                                let observed = machines.store.observe_counter(&mut machines.counters, sub, value);
                                Some((observed, p.machine_grants(sub)))
                            })
                            .await
                            .flatten();
                            ping.reset();
                            if std::mem::take(&mut peer_ready) {
                                let _ = events.send(Event::Machine(MachineEvent::Down(None))).await;
                            }
                            peer_acked = None;
                            if let Some((CounterObservation::Current | CounterObservation::Increased, grants)) = observed {
                                machine_grants = grants;
                                let Ok(bytes) = (Frame { kind: 19, from: RELAY, to: RELAY, payload: &value.to_be_bytes() })
                                    .encode(Route::Client(Role::Host)) else {
                                    return RETRY;
                                };
                                if sink.send(Message::binary(bytes)).await.is_err() {
                                    return lost;
                                }
                                peer_acked = Some(value);
                                self.peer_observed.send_replace(Some((sub, value)));
                            }
                            // Lower or unsaved: never acknowledged; the role stays suspended on this socket.
                        }
                        20 if machine_joined => {
                            if peer_acked.is_some_and(|acked| acked.to_be_bytes() == payload) && !peer_ready {
                                peer_ready = true;
                                presence = None;
                                let _ = events.send(Event::Machine(MachineEvent::Ready(frame.to))).await;
                            }
                        }
                        // An identical repeated 21 starts no handshake or UI work. 21 and 22 may come in separate rounds.
                        21 if peer_ready && presence.as_deref() != Some(payload) => {
                            presence = Some(payload.to_vec());
                            let _ = events.send(Event::Machine(MachineEvent::Presence(machine_rows(payload)))).await;
                        }
                        22 if machine_joined => {
                            let departed = payload.try_into().unwrap_or_default();
                            let _ = events.send(Event::Machine(MachineEvent::Lost(departed))).await;
                        }
                        // The peer role runs independently of the phone barrier (§3.1): a phone counter change never
                        // drops a frame the relay still forwards. Before 20 or after a withdrawal `Down` already went out.
                        kind @ 23..=28 if peer_ready && !from_relay => {
                            // Per message: the switch, then pairing frames only during a pairing and tunnel frames
                            // only with a grant that still qualifies (revoke, reset or sign-out stop the next one).
                            let allowed = (self.machines)()
                                && if kind <= 25 {
                                    self.machine_pairing_live()
                                } else {
                                    // Kept, so a revoke withdraws the role at the loop top, not at the next ping.
                                    machine_grants = with_pairings(&pairings, move |p| p.machine_grants(sub)).await.unwrap_or(0);
                                    machine_grants > 0
                                };
                            // Never a silent drop: a refused frame ends its sender's tunnel (Noise counts every record).
                            let event = if allowed {
                                MachineEvent::Frame { kind, from: frame.from, payload: payload.to_vec() }
                            } else {
                                MachineEvent::Refused(frame.from)
                            };
                            let _ = events.send(Event::Machine(event)).await;
                        }
                        kind @ (10 | 12 | 13 | 15) if ready => {
                            // The relay rejects a blocked session on KK1; the host refuses it too.
                            if kind == 13 && blocked.iter().any(|s| payload.get(16..48) == Some(s)) {
                                continue;
                            }
                            // A removed session's tunnel stays ended on this socket.
                            if matches!(kind, 13 | 15) && tunnels.is_ended(&frame.from) {
                                continue;
                            }
                            if kind == 13 && let Some(session) = payload.get(16..48).and_then(|s| s.try_into().ok()) {
                                tunnels.opened(frame.from, session);
                            }
                            let _ = events
                                .send(Event::Peer { kind, from: frame.from, payload: payload.to_vec() })
                                .await;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

/// The relay advertises the machine extension with `Fuigo-XPeer: 1` on the upgrade response; without it no 17.
fn with_xpeer(
    (socket, response): (Socket, tungstenite::handshake::client::Response),
) -> (Socket, bool) {
    let xpeer = response
        .headers()
        .get("fuigo-xpeer")
        .is_some_and(|value| value.as_bytes() == b"1");
    (socket, xpeer)
}

fn limits() -> tungstenite::protocol::WebSocketConfig {
    tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE))
}

/// The upgrade: Authorization bearer, no Origin or subprotocol, no query. `Err(Some(status))` is an HTTP answer.
async fn connect(destination: &Destination, bearer: &str) -> Result<(Socket, bool), Option<u16>> {
    let host = destination.host().map_err(|_| None)?;
    let mut request = destination.wss.into_client_request().map_err(|_| None)?;
    fuigo_secrets::sent_credentials::record(bearer);
    let mut value =
        tungstenite::http::HeaderValue::from_str(&format!("Bearer {bearer}")).map_err(|_| None)?;
    value.set_sensitive(true);
    request
        .headers_mut()
        .insert(tungstenite::http::header::AUTHORIZATION, value);
    let attempt = async {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(dial) = &destination.dial {
            let tcp = tokio::net::TcpStream::connect(dial.address).await?;
            let connector = tokio_tungstenite::Connector::Rustls(dial.tls.clone());
            return tokio_tungstenite::client_async_tls_with_config(
                request,
                tcp,
                Some(limits()),
                Some(connector),
            )
            .await
            .map(with_xpeer);
        }
        match crate::agent::proxy::resolve_proxy_for_host(&host) {
            Some(proxy) => {
                let tunnel = crate::agent::proxy::connect_via_proxy(&proxy, &host, 443)
                    .await
                    .map_err(|_| tungstenite::Error::ConnectionClosed)?;
                tokio_tungstenite::client_async_with_config(request, tunnel, Some(limits()))
                    .await
                    .map(with_xpeer)
            }
            None => {
                let connector =
                    tokio_tungstenite::Connector::Rustls(fuigo_extra_ca::rustls_client_config());
                tokio_tungstenite::connect_async_tls_with_config(
                    request,
                    Some(limits()),
                    false,
                    Some(connector),
                )
                .await
                .map(with_xpeer)
            }
        }
    };
    match tokio::time::timeout(CONNECT_TIMEOUT, attempt).await {
        Ok(Ok(socket)) => Ok(socket),
        // A redirect or refusal is never followed.
        Ok(Err(tungstenite::Error::Http(response))) => Err(Some(response.status().as_u16())),
        _ => Err(None),
    }
}

async fn renew(
    destination: &Destination,
    http: &reqwest::Client,
    endpoint: Endpoint,
    bearer: &str,
    retry: Duration,
) -> Renewal {
    let Ok(url) = destination.control("renew") else {
        return Renewal::Gone;
    };
    fuigo_secrets::sent_credentials::record(bearer);
    let body = serde_json::json!({
        "endpoint": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(endpoint)
    });
    let request = http
        .post(url)
        .header(reqwest::header::CACHE_CONTROL, "no-store")
        .bearer_auth(bearer)
        .json(&body);
    let Ok(response) = fuigo_extra_ca::dispatch::send(request).await else {
        return Renewal::Later(retry);
    };
    match response.status().as_u16() {
        204 => Renewal::Done,
        401 | 403 => Renewal::Denied,
        409 => Renewal::Gone,
        _ => {
            // Retry-After is honored only within the lease; the caller drops a retry past the deadline.
            let after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
                .map_or(retry, Duration::from_secs);
            Renewal::Later(after.max(retry))
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn at_unix_ms(ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(ms.saturating_sub(now_ms()))
}

// --- Machines (W-XPEER, XP/X2b): the link's own driver of machine events, so the pager never sees 17-28. ---

/// What the pager asks of a machine pairing (R-453): one attempt at a time, from the interactive pager only.
pub enum PairCommand {
    /// A: show an offer. Answered with the attempt id and the paste, or the reason there is none.
    Offer(tokio::sync::oneshot::Sender<Result<(u64, String), String>>),
    /// B: the paste from hidden input. Answered with the attempt id once IK started, or the reason it did not.
    Enter(
        zeroize::Zeroizing<String>,
        tokio::sync::oneshot::Sender<Result<u64, String>>,
    ),
    /// B: the user agreed after the warning.
    Consent,
    /// A: the code typed in the modal.
    Code(zeroize::Zeroizing<Vec<u8>>),
    Cancel,
}

/// The pager's side of machine pairing: commands in, [`PairingEvent`]s out. Present only with the machine switch on.
pub struct MachineControl {
    pub commands: mpsc::Sender<PairCommand>,
    pub events: mpsc::Receiver<AttemptEvent>,
}

/// One pairing event and the attempt it belongs to (R-456): the id the Offer or Enter answer gave. Events of an
/// attempt the pager no longer shows (cancelled, replaced) are dropped by comparing ids.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptEvent {
    pub attempt: u64,
    pub event: PairingEvent,
}

/// How long a pairing command waits for the peer role to become ready (17 to 20 and the first 21).
const PAIRING_START: Duration = Duration::from_secs(30);

enum Waiting {
    Offer(tokio::sync::oneshot::Sender<Result<(u64, String), String>>),
    Enter(
        zeroize::Zeroizing<String>,
        tokio::sync::oneshot::Sender<Result<u64, String>>,
    ),
}

struct MachineDriver {
    home: PathBuf,
    label: String,
    relay: &'static str,
    /// The account and peer counter K the link acknowledged last (set at 19, before 20).
    peer_observed: watch::Receiver<Option<(Uuid, u64)>>,
    /// The flag the link reads to join the peer role with no grant: set for the life of an attempt.
    live: Arc<AtomicBool>,
    /// `attempt` as the link reads it, stored after `live` (R-473).
    published: Arc<AtomicU64>,
    /// Wakes the link loop on every change of `live` (R-460 (5)).
    wake: Arc<tokio::sync::Notify>,
    /// Pairs whose tunnel met another wire version at its first hello (R-460 (2)): `Handle::incompatible`.
    incompatible: watch::Sender<std::collections::BTreeSet<[u8; 16]>>,
    /// Pairs with a live route (R-461): `Handle::online`.
    online: watch::Sender<std::collections::BTreeSet<[u8; 16]>>,
    send: mpsc::Sender<Outgoing>,
    events: mpsc::Sender<AttemptEvent>,
    /// The id of the current (or last) attempt; each Offer or Enter starts a new one.
    attempt: u64,
    me: Option<Endpoint>,
    presence: Vec<MachineSeen>,
    pairing: Option<MachinePairing>,
    waiting: Option<(Waiting, Instant)>,
    /// The (sub, K) the attempt started under: a change burns it.
    started_under: Option<(Uuid, u64)>,
    tunnels: super::tunnel::Tunnels,
    links: std::collections::HashMap<Endpoint, PeerLink>,
    link_ids: u64,
    requests: mpsc::Sender<TunnelRequest>,
    served: mpsc::Sender<(Endpoint, u64, u32, Reply)>,
    pins_due: Instant,
    #[cfg(any(test, feature = "test-support"))]
    directory: Option<Arc<PeerDirectory>>,
    #[cfg(test)]
    forged_hello: Option<Vec<u8>>,
    #[cfg(test)]
    wire_version: Option<u32>,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Blocking store work for one attempt: this machine's peer key for `sub` (the saved one or a new one held in memory),
/// refusing a damaged or read-only pairing folder first (§2.2 step 1).
fn attempt_key(home: &Path, sub: Uuid) -> Result<(PeerKey, [u8; 16]), String> {
    let store = PeerStore::new(home);
    if store.damaged() {
        return Err(super::devices::DAMAGED_PEERS_MESSAGE.to_owned());
    }
    store.check_writable().map_err(|error| error.to_string())?;
    let host = StaticKey::read(home)
        .map_err(|_| "Fuigo Remote is not set up on this machine".to_owned())?;
    let key = match store.local_key(sub) {
        Ok(Some(key)) => key,
        Ok(None) => PeerKey::generate().map_err(|error| error.to_string())?,
        Err(_) => return Err(super::devices::DAMAGED_PEERS_MESSAGE.to_owned()),
    };
    Ok((key, key_id(&host.public())))
}

/// The save of one confirmed row (§2.2 step 5) under the store lock, with counters read now.
fn save_row(home: &Path, sub: Uuid, row: PeerRow, key: &PeerKey) -> std::io::Result<()> {
    let host = StaticKey::read(home)?;
    let mut store = PeerStore::new(home);
    let counters = PeerCounters::load(&mut store, &host);
    store.pair_confirmed(row, sub, key, &counters, &host)
}

impl MachineDriver {
    /// The link reads `live` at its loop top: wake it so the peer role joins (or leaves) now, not at the next ping.
    fn set_live(&self, on: bool) {
        self.live.store(on, Ordering::SeqCst);
        // After `live`: a link that read this id, then `live` off, decided before the attempt began (R-473).
        self.published.store(self.attempt, Ordering::SeqCst);
        self.wake.notify_one();
    }

    async fn run(
        mut self,
        mut machine: mpsc::Receiver<MachineEvent>,
        mut commands: mpsc::Receiver<PairCommand>,
        mut requests: mpsc::Receiver<TunnelRequest>,
        mut served: mpsc::Receiver<(Endpoint, u64, u32, Reply)>,
        cancel: CancellationToken,
    ) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                event = machine.recv() => match event {
                    Some(event) => self.machine(event).await,
                    None => break,
                },
                command = commands.recv() => match command {
                    Some(command) => self.command(command).await,
                    None => break,
                },
                Some(request) = requests.recv() => self.request(request).await,
                Some((from, id, seq, reply)) = served.recv() => self.served(from, id, seq, reply).await,
                _ = tick.tick() => {
                    self.tick().await;
                    self.tunnel_tick().await;
                }
                changed = self.peer_observed.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let now = *self.peer_observed.borrow_and_update();
                    if self.started_under.is_some() && self.started_under != now {
                        self.interrupted().await;
                    }
                    // A new K: every tunnel bound to another counter ends (an identical re-acknowledgement keeps them).
                    let stale: Vec<Endpoint> = self
                        .links
                        .iter()
                        .filter(|(_, link)| now.is_none_or(|(_, k)| link.pin.counter != k))
                        .map(|(endpoint, _)| *endpoint)
                        .collect();
                    for endpoint in stale {
                        self.close_link(endpoint).await;
                    }
                }
            }
        }
        self.set_live(false);
        self.close_all_links().await;
    }

    async fn emit(&mut self, out: Vec<Outgoing>, events: Vec<PairingEvent>) {
        for frame in out {
            let _ = self.send.send(frame).await;
        }
        if events
            .iter()
            .any(|event| matches!(event, PairingEvent::Paired { .. }))
        {
            // The new pin starts its tunnel at the next second's tick, not at the next 5 s reread.
            self.pins_due = Instant::now();
        }
        let ended = events.iter().any(|event| {
            matches!(
                event,
                PairingEvent::Paired { .. } | PairingEvent::Incomplete | PairingEvent::Failed(_)
            )
        });
        for event in events {
            let attempt = self.attempt;
            let _ = self.events.send(AttemptEvent { attempt, event }).await;
        }
        if ended || self.pairing.as_ref().is_some_and(|pairing| !pairing.live()) {
            self.pairing = None;
            self.started_under = None;
            self.set_live(self.waiting.is_some());
        }
    }

    async fn interrupted(&mut self) {
        let events = self
            .pairing
            .as_mut()
            .map(MachinePairing::interrupted)
            .unwrap_or_default();
        self.emit(Vec::new(), events).await;
    }

    async fn machine(&mut self, event: MachineEvent) {
        match event {
            MachineEvent::Ready(me) => {
                if self.me.is_some_and(|before| before != me) {
                    self.interrupted().await;
                }
                if self.me != Some(me) {
                    self.close_all_links().await;
                }
                self.me = Some(me);
                self.presence.clear();
            }
            MachineEvent::Presence(rows) => {
                // No 22 is guaranteed: a counterpart missing from a new list is gone.
                let gone: Vec<Endpoint> = self
                    .presence
                    .iter()
                    .map(|seen| seen.endpoint)
                    .filter(|endpoint| !rows.iter().any(|seen| seen.endpoint == *endpoint))
                    .collect();
                self.presence = rows;
                for endpoint in gone {
                    self.lost(endpoint).await;
                }
                self.start_waiting().await;
                self.connect().await;
            }
            MachineEvent::Lost(endpoint) => self.lost(endpoint).await,
            MachineEvent::Refused(endpoint) => self.close_link(endpoint).await,
            MachineEvent::Down(seen) => {
                // An attempt begun after the link decided to withdraw is kept (R-473): `live` makes the link rejoin,
                // and `me` stays, so a Ready with another endpoint still burns it.
                if seen.is_none_or(|seen| seen == self.attempt) {
                    self.me = None;
                    self.interrupted().await;
                }
                self.presence.clear();
                self.close_all_links().await;
            }
            MachineEvent::Frame {
                kind: kind @ super::peer_pairing::IK1..=super::peer_pairing::IK_DATA,
                from,
                payload,
            } => self.pairing_frame(kind, from, payload).await,
            MachineEvent::Frame {
                kind,
                from,
                payload,
            } => self.tunnel_frame(kind, from, payload).await,
        }
    }

    async fn lost(&mut self, endpoint: Endpoint) {
        self.close_link(endpoint).await;
        let events = self
            .pairing
            .as_mut()
            .map(|pairing| pairing.lost(endpoint))
            .unwrap_or_default();
        self.emit(Vec::new(), events).await;
    }

    /// Store work (a save) runs off the runtime with the attempt moved in and back.
    async fn pairing_frame(&mut self, kind: u8, from: Endpoint, payload: Vec<u8>) {
        let (Some(mut pairing), Some((sub, _))) = (self.pairing.take(), self.started_under) else {
            return;
        };
        let presence = self.presence.clone();
        let home = self.home.clone();
        let done = off_runtime(move || {
            let mut save = |row, key: &PeerKey| save_row(&home, sub, row, key);
            let result = pairing.frame(kind, from, &payload, &presence, unix_now(), &mut save);
            (pairing, result)
        })
        .await;
        let Some((pairing, (out, events))) = done else {
            self.emit(
                Vec::new(),
                vec![PairingEvent::Failed(super::peer_pairing::FAILED)],
            )
            .await;
            return;
        };
        self.pairing = Some(pairing);
        self.emit(out, events).await;
    }

    async fn command(&mut self, command: PairCommand) {
        match command {
            PairCommand::Offer(answer) => self.begin(Waiting::Offer(answer)).await,
            PairCommand::Enter(paste, answer) => self.begin(Waiting::Enter(paste, answer)).await,
            PairCommand::Consent => {
                let result = self.pairing.as_mut().map(MachinePairing::consent);
                if let Some((out, events)) = result {
                    self.emit(out, events).await;
                }
            }
            PairCommand::Code(code) => {
                let (Some(mut pairing), Some((sub, _))) = (self.pairing.take(), self.started_under)
                else {
                    return;
                };
                let home = self.home.clone();
                let done = off_runtime(move || {
                    let mut save = |row, key: &PeerKey| save_row(&home, sub, row, key);
                    let result = pairing.typed(&code, unix_now(), &mut save);
                    (pairing, result)
                })
                .await;
                match done {
                    Some((pairing, (out, events))) => {
                        self.pairing = Some(pairing);
                        self.emit(out, events).await;
                    }
                    None => {
                        self.emit(
                            Vec::new(),
                            vec![PairingEvent::Failed(super::peer_pairing::FAILED)],
                        )
                        .await
                    }
                }
            }
            PairCommand::Cancel => {
                self.waiting = None;
                let result = self.pairing.as_mut().map(MachinePairing::cancel);
                let (out, events) = result.unwrap_or_default();
                self.emit(out, events).await;
                self.set_live(self.pairing.is_some());
            }
        }
    }

    /// One attempt at a time: a new command ends an older attempt first. The link joins the peer role for it.
    async fn begin(&mut self, waiting: Waiting) {
        if self.pairing.is_some() {
            let result = self.pairing.as_mut().map(MachinePairing::cancel);
            let (out, events) = result.unwrap_or_default();
            self.emit(out, events).await;
        }
        self.attempt = self.attempt.wrapping_add(1);
        self.waiting = Some((waiting, Instant::now() + PAIRING_START));
        self.set_live(true);
        self.start_waiting().await;
    }

    /// Start a waiting command once this side is peer-ready and listed: A needs its endpoint, B also the offering
    /// machine in presence.
    async fn start_waiting(&mut self) {
        let (Some(me), Some((sub, counter))) = (self.me, *self.peer_observed.borrow()) else {
            return;
        };
        if self.presence.is_empty() || self.waiting.is_none() {
            return;
        }
        // The paste can outrun the 21 that lists the offering machine. A paste that does not decode goes on, so
        // that `enter` answers with why.
        if let Some((Waiting::Enter(paste, _), _)) = &self.waiting
            && let Ok(offer) = super::peer_pairing::PeerOffer::decode(paste, self.relay, unix_now())
            && !self
                .presence
                .iter()
                .any(|seen| seen.endpoint == offer.endpoint && seen.machine_id == offer.machine_id)
        {
            return;
        }
        let Some((waiting, _)) = self.waiting.take() else {
            return;
        };
        let home = self.home.clone();
        let Some(prepared) = off_runtime(move || attempt_key(&home, sub)).await else {
            return;
        };
        let (key, machine_id) = match prepared {
            Ok(prepared) => prepared,
            Err(reason) => {
                match waiting {
                    Waiting::Offer(answer) => drop(answer.send(Err(reason))),
                    Waiting::Enter(_, answer) => drop(answer.send(Err(reason))),
                }
                self.set_live(false);
                return;
            }
        };
        let ctx = super::peer_pairing::Context {
            sub,
            counter,
            machine_id,
            endpoint: me,
            label: self.label.clone(),
            key,
        };
        let now = unix_now();
        let started = match waiting {
            Waiting::Offer(answer) => match MachinePairing::offer(ctx, now, self.relay) {
                Ok((pairing, paste)) => {
                    let _ = answer.send(Ok((self.attempt, paste)));
                    Some(pairing)
                }
                Err(error) => {
                    let _ = answer.send(Err(error.to_string()));
                    None
                }
            },
            Waiting::Enter(paste, answer) => {
                match MachinePairing::enter(ctx, &paste, self.relay, &self.presence, now) {
                    Ok((pairing, out)) => {
                        let _ = answer.send(Ok(self.attempt));
                        for frame in out {
                            let _ = self.send.send(frame).await;
                        }
                        Some(pairing)
                    }
                    Err(error) => {
                        let _ = answer.send(Err(error.to_string()));
                        None
                    }
                }
            }
        };
        self.started_under = started.as_ref().map(|_| (sub, counter));
        self.set_live(started.is_some());
        self.pairing = started;
    }

    async fn tick(&mut self) {
        if let Some((_, deadline)) = &self.waiting
            && Instant::now() >= *deadline
        {
            let reason = "Machine pairing is not available right now. Try again.".to_owned();
            match self.waiting.take().map(|(waiting, _)| waiting) {
                Some(Waiting::Offer(answer)) => drop(answer.send(Err(reason))),
                Some(Waiting::Enter(_, answer)) => {
                    // Ready and listed, so it was waiting for the offering machine alone.
                    let reason = if self.me.is_some() && !self.presence.is_empty() {
                        super::peer_pairing::PairError::NotPresent.to_string()
                    } else {
                        reason
                    };
                    drop(answer.send(Err(reason)))
                }
                None => {}
            }
            self.set_live(self.pairing.is_some());
        }
        let result = self
            .pairing
            .as_mut()
            .map(|pairing| pairing.tick(unix_now()));
        if let Some((out, events)) = result {
            self.emit(out, events).await;
        }
    }
}

// --- Machine tunnels (W-XPEER §§2.3, 3.1, 3.2; X2b): KK over 26-28, the version and hello preamble, one X1
// exchange per tunnel, and the live route it publishes in this process's peer directory. ---

const MACHINE_VERSION: &[u8] = br#"{"op":"version","v":1}"#;
/// Pins and grants are reread at least this often, so a removed pairing closes an idle tunnel (§2.4).
const PIN_REREAD: Duration = Duration::from_secs(5);

/// The machine switch reads config files and the link loop asks on every pass: keep the answer for `every` (review N4).
fn reread_every(every: Duration, read: fn() -> bool) -> impl Fn() -> bool + Send + Sync {
    let last = std::sync::Mutex::new(None::<(std::time::Instant, bool)>);
    move || {
        let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, on)) = *last
            && at.elapsed() < every
        {
            return on;
        }
        let on = read();
        *last = Some((std::time::Instant::now(), on));
        on
    }
}
/// Requests waiting behind the one in flight, per tunnel.
const MAX_QUEUED: usize = 16;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineHello {
    op: String,
    machine_id: String,
}

fn machine_hello(machine_id: &[u8; 16]) -> Vec<u8> {
    format!(
        r#"{{"op":"hello","machine_id":"{}"}}"#,
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(machine_id)
    )
    .into_bytes()
}

fn proves(bytes: &[u8], machine_id: &[u8; 16]) -> bool {
    bytes.starts_with(br#"{"op":"#)
        && serde_json::from_slice::<MachineHello>(bytes).is_ok_and(|hello| {
            hello.op == "hello"
                && hello.machine_id
                    == base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(machine_id)
        })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TunnelStage {
    /// Waiting for the other side's version.
    Version,
    /// Waiting for the other side's hello.
    Hello,
    Live,
}

struct PeerLink {
    id: u64,
    pin: PeerPin,
    initiator: bool,
    stage: TunnelStage,
    exchange: Option<Exchange>,
    route: Option<Arc<MachineRoute>>,
    queue: std::collections::VecDeque<TunnelRequest>,
    in_flight: Option<(bool, tokio::sync::oneshot::Sender<Option<Reply>>)>,
}

/// One op for a machine, from the route's exchange to the driver.
struct TunnelRequest {
    endpoint: Endpoint,
    id: u64,
    op: Op,
    answer: tokio::sync::oneshot::Sender<Option<Reply>>,
}

/// The route's way to the tunnel: the driver serializes ops, one in flight per tunnel.
struct TunnelExchange {
    requests: mpsc::Sender<TunnelRequest>,
    endpoint: Endpoint,
    id: u64,
}

impl crate::peer_inbox::xpeer::Exchange for TunnelExchange {
    fn exchange(&self, op: Op) -> fuigo_peer::host::HostFuture<'_, Option<Reply>> {
        Box::pin(async move {
            let (answer, reply) = tokio::sync::oneshot::channel();
            let is_send = matches!(op, Op::Send { .. });
            if self
                .requests
                .try_send(TunnelRequest {
                    endpoint: self.endpoint,
                    id: self.id,
                    op,
                    answer,
                })
                .is_err()
            {
                return refused(is_send);
            }
            tokio::time::timeout(super::peer::OP_DEADLINE + Duration::from_secs(1), reply)
                .await
                .ok()?
                .ok()?
        })
    }
}

/// What a machine request came to, for `xpeer::Exchange` (`None` is "no valid answer"): a send that was never
/// handed on is a plain refusal, never the uncertainty text (W-XPEER §3.2).
fn answered(answer: Answer, is_send: bool) -> Option<Reply> {
    let unavailable = |reason: &str| {
        fuigo_peer::wire::ReasonText::new(reason)
            .ok()
            .map(|reason| Reply::Unavailable { reason })
    };
    match answer {
        // Fixed local rendering (§3.2): the other machine's own reason text never reaches the user or the model.
        Answer::Reply(Reply::Unavailable { .. }) => unavailable(OTHER_MACHINE_UNAVAILABLE),
        Answer::Reply(reply) => Some(reply),
        // R-457 (1): another version answered; nothing was handed on.
        Answer::NotSent(super::peer::Failure::Update) => unavailable(super::peer::UPDATE_GUIDANCE),
        Answer::NotSent(_) if is_send => Some(Reply::Send {
            outcome: fuigo_peer::DeliveryOutcome::Rejected {
                reason: fuigo_peer::RejectReason::Unavailable,
            },
        }),
        Answer::NotSent(_) | Answer::MayHaveBeenDelivered => None,
    }
}

/// Shown for any `Unavailable` the other machine answers.
const OTHER_MACHINE_UNAVAILABLE: &str = "The other machine did not accept this.";

/// The reply to an op this machine's host did not answer: `Unavailable` fits every op.
fn unavailable_reply() -> Option<Reply> {
    fuigo_peer::wire::ReasonText::new("not available on this machine")
        .ok()
        .map(|reason| Reply::Unavailable { reason })
}

/// The answer to a request that never left this machine: a send is a definite refusal, never "may have been
/// delivered"; other ops have no answer.
fn refused(is_send: bool) -> Option<Reply> {
    is_send.then_some(Reply::Send {
        outcome: fuigo_peer::DeliveryOutcome::Rejected {
            reason: fuigo_peer::RejectReason::Unavailable,
        },
    })
}

/// This machine's peer key, its machine ID and the pins that admit a machine now (blocking store work).
fn machine_keys(home: &Path, sub: Uuid) -> Option<(PeerKey, [u8; 16], Vec<PeerPin>)> {
    let host = StaticKey::read(home).ok()?;
    let mut store = PeerStore::new(home);
    let counters = PeerCounters::load(&mut store, &host);
    let pins = store.qualifying(sub, &counters, &host);
    let key = store.local_key(sub).ok()??;
    Some((key, key_id(&host.public()), pins))
}

fn current_pins(home: &Path, sub: Uuid) -> Vec<PeerPin> {
    let Ok(host) = StaticKey::read(home) else {
        return Vec::new();
    };
    let mut store = PeerStore::new(home);
    let counters = PeerCounters::load(&mut store, &host);
    store.qualifying(sub, &counters, &host)
}

/// N2: a tunnel's pin still holds only with the same machine, key, pair reference and counter.
fn same_pin(a: &PeerPin, b: &PeerPin) -> bool {
    a.machine_id == b.machine_id
        && a.peer_static_public == b.peer_static_public
        && a.pair_ref == b.pair_ref
        && a.counter == b.counter
}

fn grant(pin: &PeerPin) -> MachineGrant {
    MachineGrant {
        display: fuigo_peer::host::RemoteDisplay {
            pair: fuigo_peer::host::PairRef(pin.pair_ref),
            label: pin.label.clone(),
        },
        deliver_without_asking: pin.deliver_without_asking,
    }
}

impl MachineDriver {
    fn directory(&self) -> Option<Arc<PeerDirectory>> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(dir) = &self.directory {
            return Some(dir.clone());
        }
        crate::peer_inbox::host::global()
            .inbox()
            .map(|inbox| inbox.directory().clone())
            .or_else(crate::peer_inbox::xpeer::serving_directory)
    }

    async fn send_outputs(&mut self, out: Vec<super::tunnel::Output>) {
        for output in out {
            if let Ok(frame) = output.into_outgoing() {
                let _ = self.send.send(frame).await;
            }
        }
    }

    /// The lower machine ID starts KK to each listed machine it holds a pin for (§2.3); the other waits for 26.
    async fn connect(&mut self) {
        let (Some(me), Some((sub, _))) = (self.me, *self.peer_observed.borrow()) else {
            return;
        };
        let candidates: Vec<MachineSeen> = self
            .presence
            .iter()
            .filter(|seen| seen.endpoint != me && !self.links.contains_key(&seen.endpoint))
            .cloned()
            .collect();
        if candidates.is_empty() {
            return;
        }
        let home = self.home.clone();
        let Some(Some((key, own, pins))) = off_runtime(move || machine_keys(&home, sub)).await
        else {
            return;
        };
        let mut out = Vec::new();
        for seen in candidates {
            let mut matching = pins.iter().filter(|pin| pin.machine_id == seen.machine_id);
            let (Some(pin), None) = (matching.next(), matching.next()) else {
                continue;
            };
            if own >= seen.machine_id || !self.tunnels.admits(&seen.endpoint) {
                continue;
            }
            let Ok(binding) = PeerBinding::paired(
                sub,
                pin.counter,
                pin.pair_ref,
                (own, me),
                (seen.machine_id, seen.endpoint),
            ) else {
                continue;
            };
            let Ok(handshake) = Handshake::peer_paired(&key, &pin.peer_static_public, &binding)
            else {
                continue;
            };
            if self.tunnels.initiate(
                seen.endpoint,
                seen.machine_id,
                handshake,
                &own,
                pin.peer_static_public,
                &mut out,
            ) {
                let link = self.new_link(pin.clone(), true);
                self.links.insert(seen.endpoint, link);
            }
        }
        self.send_outputs(out).await;
    }

    fn new_link(&mut self, pin: PeerPin, initiator: bool) -> PeerLink {
        self.link_ids = self.link_ids.wrapping_add(1);
        PeerLink {
            id: self.link_ids,
            pin,
            initiator,
            stage: TunnelStage::Version,
            exchange: None,
            route: None,
            queue: std::collections::VecDeque::new(),
            in_flight: None,
        }
    }

    async fn tunnel_frame(&mut self, kind: u8, from: Endpoint, payload: Vec<u8>) {
        let (Some(me), Some((sub, _))) = (self.me, *self.peer_observed.borrow()) else {
            return;
        };
        let mut out = Vec::new();
        match kind {
            26 => {
                // Initiator M then Noise message 1; M must be the one presence lists for that endpoint.
                let Some((machine, first)) = payload.split_first_chunk::<16>() else {
                    return;
                };
                let machine = *machine;
                if !self
                    .presence
                    .iter()
                    .any(|seen| seen.endpoint == from && seen.machine_id == machine)
                {
                    return;
                }
                let home = self.home.clone();
                let Some(Some((key, own, pins))) =
                    off_runtime(move || machine_keys(&home, sub)).await
                else {
                    return;
                };
                let mut matching = pins.iter().filter(|pin| pin.machine_id == machine);
                let (Some(pin), None) = (matching.next(), matching.next()) else {
                    return;
                };
                if own <= machine {
                    return;
                }
                let Ok(binding) =
                    PeerBinding::paired(sub, pin.counter, pin.pair_ref, (own, me), (machine, from))
                else {
                    return;
                };
                let Ok(handshake) = Handshake::peer_paired(&key, &pin.peer_static_public, &binding)
                else {
                    return;
                };
                if self
                    .links
                    .get(&from)
                    .is_some_and(|link| link.stage == TunnelStage::Live)
                {
                    // Never replace a live tunnel with a new handshake.
                    return;
                }
                if self.tunnels.respond(
                    from,
                    machine,
                    handshake,
                    first,
                    &pin.peer_static_public,
                    &mut out,
                ) {
                    self.drop_link(from);
                    let link = self.new_link(pin.clone(), false);
                    self.links.insert(from, link);
                }
                self.send_outputs(out).await;
            }
            27 => {
                if !self.links.contains_key(&from) {
                    return;
                }
                if self.tunnels.finish(from, &payload) {
                    self.tunnels.seal(from, MACHINE_VERSION, &mut out);
                    self.send_outputs(out).await;
                } else {
                    self.close_link(from).await;
                }
            }
            28 => {
                let Some(link) = self.links.get(&from) else {
                    return;
                };
                // N2: the sender's own pin, per message, not "some machine is paired".
                let shown = link.pin.clone();
                let home = self.home.clone();
                let still = off_runtime(move || current_pins(&home, sub))
                    .await
                    .unwrap_or_default()
                    .iter()
                    .any(|pin| same_pin(pin, &shown));
                if !still {
                    self.close_link(from).await;
                    return;
                }
                match self
                    .tunnels
                    .receive(std::time::Instant::now(), from, &payload, &mut out)
                {
                    super::tunnel::Received::Message { bytes, .. } => {
                        self.send_outputs(out).await;
                        self.tunnel_message(from, bytes).await;
                    }
                    super::tunnel::Received::TooLarge => self.close_link(from).await,
                    super::tunnel::Received::Nothing => {
                        self.send_outputs(out).await;
                        if self.tunnels.device(&from).is_none() {
                            self.close_link(from).await;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    async fn tunnel_message(&mut self, from: Endpoint, bytes: Vec<u8>) {
        let Some(own) = self.own_machine() else {
            return self.close_link(from).await;
        };
        #[cfg(test)]
        let forged = self.forged_hello.clone();
        #[cfg(not(test))]
        let forged: Option<Vec<u8>> = None;
        let self_hello = |own: [u8; 16]| forged.clone().unwrap_or_else(|| machine_hello(&own));
        let Some(link) = self.links.get_mut(&from) else {
            return;
        };
        let mut writes: Vec<Vec<u8>> = Vec::new();
        let mut start = false;
        match (link.stage, link.initiator) {
            (TunnelStage::Version, initiator) if bytes == MACHINE_VERSION => {
                if initiator {
                    writes.push(self_hello(own));
                } else {
                    writes.push(MACHINE_VERSION.to_vec());
                }
                link.stage = TunnelStage::Hello;
            }
            (TunnelStage::Hello, initiator) if proves(&bytes, &link.pin.machine_id) => {
                if !initiator {
                    writes.push(self_hello(own));
                }
                link.stage = TunnelStage::Live;
                start = true;
            }
            (TunnelStage::Live, _) => {
                let steps = link
                    .exchange
                    .as_mut()
                    .map(|exchange| exchange.receive_deferred(std::time::Instant::now(), &bytes));
                return match steps {
                    Some(Ok(steps)) => self.steps(from, steps).await,
                    _ => self.close_link(from).await,
                };
            }
            _ => return self.close_link(from).await,
        }
        let mut out = Vec::new();
        for write in writes {
            self.tunnels.seal(from, &write, &mut out);
        }
        self.send_outputs(out).await;
        if start {
            let Some(dir) = self.directory() else {
                return self.close_link(from).await;
            };
            let Some(link) = self.links.get_mut(&from) else {
                return;
            };
            self.tunnels.set_open(&from);
            let side = if link.initiator {
                Side::Initiator
            } else {
                Side::Responder
            };
            #[cfg(test)]
            let version = self.wire_version.unwrap_or(fuigo_peer::wire::WIRE_VERSION);
            #[cfg(not(test))]
            let version = fuigo_peer::wire::WIRE_VERSION;
            match Exchange::speaking(
                side,
                dir.host_id().clone(),
                std::time::Instant::now(),
                version,
            ) {
                Ok((exchange, steps)) => {
                    link.exchange = Some(exchange);
                    self.steps(from, steps).await;
                }
                Err(_) => self.close_link(from).await,
            }
        }
    }

    fn own_machine(&self) -> Option<[u8; 16]> {
        Some(key_id(&StaticKey::read(&self.home).ok()?.public()))
    }

    async fn steps(&mut self, from: Endpoint, steps: Vec<Step>) {
        for step in steps {
            match step {
                Step::Write(record) => {
                    let mut out = Vec::new();
                    self.tunnels.seal(from, &record, &mut out);
                    self.send_outputs(out).await;
                    if self.tunnels.device(&from).is_none() {
                        return self.close_link(from).await;
                    }
                }
                Step::Discovered(host) => self.discovered(from, host).await,
                Step::Answered(answer) => {
                    if let Some((is_send, answer_to)) = self
                        .links
                        .get_mut(&from)
                        .and_then(|link| link.in_flight.take())
                    {
                        let _ = answer_to.send(answered(answer, is_send));
                    }
                    self.pump(from).await;
                }
                Step::End => return self.close_link(from).await,
                Step::Serve(seq, op) => self.serve(from, seq, *op),
            }
        }
    }

    /// The other inbox is pinned: publish this tunnel's route (fresh origin, grant from the pin).
    async fn discovered(&mut self, from: Endpoint, host: HostId) {
        let (Some(dir), Some((sub, _))) = (self.directory(), *self.peer_observed.borrow()) else {
            return self.close_link(from).await;
        };
        let requests = self.requests.clone();
        let Some(link) = self.links.get_mut(&from) else {
            return;
        };
        let pair = fuigo_peer::host::PairRef(link.pin.pair_ref);
        let Some(origin) = VerifiedOrigin::discovered(*sub.as_bytes(), pair, host) else {
            return self.close_link(from).await;
        };
        let route = MachineRoute::live(
            origin,
            grant(&link.pin),
            Arc::new(TunnelExchange {
                requests,
                endpoint: from,
                id: link.id,
            }),
        );
        // Store reads take no lock (atomic replace), so a decision on the session may make this one directly.
        let (home, shown) = (self.home.clone(), link.pin.clone());
        route.set_recheck(Box::new(move || {
            current_pins(&home, sub)
                .iter()
                .find(|pin| same_pin(pin, &shown))
                .map(grant)
        }));
        crate::peer_inbox::xpeer::install_route(&dir, route.clone());
        link.route = Some(route);
        let pair_ref = link.pin.pair_ref;
        self.incompatible
            .send_if_modified(|set| set.remove(&pair_ref));
        self.online.send_if_modified(|set| set.insert(pair_ref));
        let home = self.home.clone();
        off_runtime(move || PeerStore::new(&home).touch(pair_ref, unix_now())).await;
    }

    /// An op of the other machine: the directory decides what this machine exposes and holds (N3); the reply goes
    /// back through the same tunnel generation.
    fn serve(&mut self, from: Endpoint, seq: u32, op: Op) {
        let (Some(dir), Some(link)) = (self.directory(), self.links.get(&from)) else {
            return;
        };
        let Some(origin) = link.route.as_ref().map(|route| route.origin().clone()) else {
            return;
        };
        let served = self.served.clone();
        let id = link.id;
        tokio::spawn(async move {
            let Some(reply) = dir
                .machine_inbound(&origin, op)
                .await
                .or_else(unavailable_reply)
            else {
                return;
            };
            let _ = served.send((from, id, seq, reply)).await;
        });
    }

    async fn served(&mut self, from: Endpoint, id: u64, seq: u32, reply: Reply) {
        let steps = match self.links.get_mut(&from) {
            Some(link) if link.id == id => link
                .exchange
                .as_mut()
                .map(|exchange| exchange.reply(std::time::Instant::now(), seq, reply)),
            _ => return,
        };
        match steps {
            Some(Ok(steps)) => self.steps(from, steps).await,
            _ => self.close_link(from).await,
        }
    }

    async fn request(&mut self, request: TunnelRequest) {
        match self.links.get_mut(&request.endpoint) {
            Some(link)
                if link.id == request.id
                    && link.route.is_some()
                    && link.queue.len() < MAX_QUEUED =>
            {
                let endpoint = request.endpoint;
                link.queue.push_back(request);
                self.pump(endpoint).await;
            }
            _ => {
                let is_send = matches!(request.op, Op::Send { .. });
                drop(request.answer.send(refused(is_send)));
            }
        }
    }

    /// One request in flight per tunnel: the next one starts after the answer.
    async fn pump(&mut self, from: Endpoint) {
        let Some(link) = self.links.get_mut(&from) else {
            return;
        };
        if link.in_flight.is_some() {
            return;
        }
        let Some(next) = link.queue.pop_front() else {
            return;
        };
        let is_send = matches!(next.op, Op::Send { .. });
        let Some(exchange) = link.exchange.as_mut() else {
            let _ = next.answer.send(refused(is_send));
            return;
        };
        match exchange.request(std::time::Instant::now(), next.op) {
            Ok(steps) => {
                link.in_flight = Some((is_send, next.answer));
                Box::pin(self.steps(from, steps)).await;
            }
            Err(super::peer::RequestError::Exhausted) => {
                let _ = next.answer.send(refused(is_send));
                self.close_link(from).await;
            }
            Err(_) => drop(next.answer.send(refused(is_send))),
        }
    }

    /// The tunnel ends: its route goes, the request in flight gets its final answer, queued ones fail.
    async fn close_link(&mut self, from: Endpoint) {
        let mut out = Vec::new();
        self.tunnels.close(from, &mut out);
        self.drop_link(from);
    }

    fn drop_link(&mut self, from: Endpoint) {
        let Some(mut link) = self.links.remove(&from) else {
            return;
        };
        if link.exchange.as_ref().is_some_and(Exchange::other_version) {
            let pair_ref = link.pin.pair_ref;
            self.incompatible
                .send_if_modified(|set| set.insert(pair_ref));
        }
        if let (Some(route), Some(dir)) = (&link.route, self.directory()) {
            crate::peer_inbox::xpeer::remove_route(&dir, route.origin());
        }
        // Another live tunnel of the same pair (a newer endpoint) keeps it online.
        let pair_ref = link.pin.pair_ref;
        if !self
            .links
            .values()
            .any(|other| other.route.is_some() && other.pin.pair_ref == pair_ref)
        {
            self.online.send_if_modified(|set| set.remove(&pair_ref));
        }
        if let Some((is_send, answer)) = link.in_flight.take() {
            let last = link
                .exchange
                .as_mut()
                .and_then(Exchange::broken)
                .unwrap_or(Answer::NotSent(super::peer::Failure::Broken));
            let _ = answer.send(answered(last, is_send));
        }
        for queued in link.queue.drain(..) {
            let is_send = matches!(queued.op, Op::Send { .. });
            let _ = queued.answer.send(refused(is_send));
        }
    }

    async fn close_all_links(&mut self) {
        let all: Vec<Endpoint> = self.links.keys().copied().collect();
        for endpoint in all {
            self.close_link(endpoint).await;
        }
        let mut out = Vec::new();
        self.tunnels.close_all(&mut out);
    }

    /// Deadlines of each exchange, and every 5 s the pins: a revoked or changed pin ends its tunnel, a changed
    /// choice moves the route's grant.
    async fn tunnel_tick(&mut self) {
        let now = std::time::Instant::now();
        let ends: Vec<Endpoint> = self.links.keys().copied().collect();
        for endpoint in ends {
            let steps = self
                .links
                .get_mut(&endpoint)
                .and_then(|link| link.exchange.as_mut())
                .map(|exchange| exchange.tick(now))
                .unwrap_or_default();
            self.steps(endpoint, steps).await;
        }
        if Instant::now() < self.pins_due {
            return;
        }
        self.pins_due = Instant::now() + PIN_REREAD;
        let Some((sub, _)) = *self.peer_observed.borrow() else {
            return;
        };
        let home = self.home.clone();
        let pins = off_runtime(move || current_pins(&home, sub))
            .await
            .unwrap_or_default();
        let mut gone = Vec::new();
        for (endpoint, link) in &self.links {
            match pins.iter().find(|pin| same_pin(pin, &link.pin)) {
                Some(pin) => {
                    if let Some(route) = &link.route {
                        route.refresh(Some(grant(pin)));
                    }
                }
                None => gone.push(*endpoint),
            }
        }
        for endpoint in gone {
            self.close_link(endpoint).await;
        }
        self.incompatible.send_if_modified(|set| {
            let before = set.len();
            set.retain(|pair_ref| pins.iter().any(|pin| pin.pair_ref == *pair_ref));
            set.len() != before
        });
        self.online.send_if_modified(|set| {
            let before = set.len();
            set.retain(|pair_ref| pins.iter().any(|pin| pin.pair_ref == *pair_ref));
            set.len() != before
        });
        // A pairing saved since the last list starts its tunnel without waiting for presence to change.
        self.connect().await;
    }
}

#[cfg(test)]
#[path = "tests/link.rs"]
mod tests;
