use std::sync::{Arc, RwLock};

use fuigo_peer::host::{HostFuture, PairRef, RemoteDisplay, remote_target};
use fuigo_peer::{Address, BoundedId, Envelope, HostId, Op, Reply};
use sha2::{Digest, Sha256};

#[derive(Clone, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct VerifiedOrigin {
    pub(super) sub: [u8; 16],
    pub(super) pair: PairRef,
    pub(super) host: HostId,
    pub(super) generation: u64,
}

/// Route numbers are never reused in a process (W-XPEER §7.1 step 1).
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl VerifiedOrigin {
    /// The origin of one authenticated machine tunnel, minted by the link's machine driver only after the exchange's
    /// discovery pinned the other inbox (X1 `Step::Discovered`). Each call is a new generation: a new route needs
    /// fresh authorization and a stale result cannot rebind itself.
    pub(crate) fn discovered(sub: [u8; 16], pair: PairRef, host: HostId) -> Option<Self> {
        let generation = GENERATION
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .checked_add(1)?;
        Some(Self {
            sub,
            pair,
            host,
            generation,
        })
    }

    pub(crate) fn host(&self) -> &HostId {
        &self.host
    }
}

impl std::fmt::Debug for VerifiedOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedOrigin")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MachineGrant {
    pub(crate) display: RemoteDisplay,
    pub(crate) deliver_without_asking: bool,
}

pub(crate) trait Exchange: Send + Sync {
    fn exchange(&self, op: Op) -> HostFuture<'_, Option<Reply>>;
}

pub(crate) struct Route {
    pub(super) origin: VerifiedOrigin,
    grant: RwLock<(Option<MachineGrant>, u64)>,
    exchange: Arc<dyn Exchange>,
    serving: std::sync::OnceLock<Arc<dyn Exchange>>,
    /// Set when the route lives in a leader-mode pager's serving directory: grant changes go to the leader.
    forward: std::sync::OnceLock<std::sync::Weak<Serving>>,
    /// The pin reread from the store, set by the link (R-457 (3)): a revoke or choice-off counts at the next decision.
    recheck: std::sync::OnceLock<Recheck>,
    pub(super) listing: tokio::sync::Semaphore,
}

/// A lock-free read of this route's pin now (`None`: revoked or changed).
pub(crate) type Recheck = Box<dyn Fn() -> Option<MachineGrant> + Send + Sync>;

impl Route {
    pub(super) fn current(&self, origin: &VerifiedOrigin) -> Option<MachineGrant> {
        if &self.origin != origin {
            return None;
        }
        self.grant
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .clone()
    }

    /// A live route of the machine driver (X2b): the grant read from the pin at discovery.
    pub(crate) fn live(
        origin: VerifiedOrigin,
        grant: MachineGrant,
        exchange: Arc<dyn Exchange>,
    ) -> Arc<Self> {
        Arc::new(Self {
            origin,
            grant: RwLock::new((Some(grant), 0)),
            exchange,
            serving: Default::default(),
            forward: Default::default(),
            recheck: Default::default(),
            listing: tokio::sync::Semaphore::new(1),
        })
    }

    /// The grant reread from the store (5 s tick, before inbound work): a changed choice moves the revision, a
    /// revoked pin (`None`) ends it. An invalidated route stays invalid.
    pub(crate) fn origin(&self) -> &VerifiedOrigin {
        &self.origin
    }

    pub(crate) fn refresh(&self, grant: Option<MachineGrant>) {
        let mut locked = self.grant.write().unwrap_or_else(|e| e.into_inner());
        if locked.0.is_none() || locked.0 == grant {
            return;
        }
        let gone = grant.is_none();
        locked.0 = grant;
        locked.1 = locked.1.saturating_add(1);
        if let Some(serving) = self.forward.get().and_then(std::sync::Weak::upgrade) {
            let origin = self.origin.clone();
            serving.send(if gone {
                Forward::Invalidate(origin)
            } else {
                Forward::Route(origin)
            });
        }
    }

    pub(crate) fn set_recheck(&self, recheck: Recheck) {
        let _ = self.recheck.set(recheck);
    }

    /// The grant reread from the store now when the link set a recheck (else the cached one). A missing pin refuses
    /// this use only: an unreadable store must not end the route for good (the link's tick closes the tunnel of a
    /// real revoke).
    pub(super) fn rechecked(&self, origin: &VerifiedOrigin) -> Option<MachineGrant> {
        let cached = self.current(origin)?;
        let Some(recheck) = self.recheck.get() else {
            return Some(cached);
        };
        let grant = recheck()?;
        self.refresh(Some(grant));
        self.current(origin)
    }

    pub(super) fn use_serving_connection(&self, exchange: Arc<dyn Exchange>) {
        let _ = self.serving.set(exchange);
    }

    pub(super) fn exchange(&self, op: Op) -> HostFuture<'_, Option<Reply>> {
        self.serving.get().unwrap_or(&self.exchange).exchange(op)
    }

    pub(super) fn direct_exchange(&self, op: Op) -> HostFuture<'_, Option<Reply>> {
        self.exchange.exchange(op)
    }

    #[cfg(test)]
    pub(super) fn fake(
        origin: VerifiedOrigin,
        label: &str,
        exchange: Arc<dyn Exchange>,
    ) -> Arc<Self> {
        let grant = MachineGrant {
            display: RemoteDisplay {
                pair: origin.pair,
                label: label.to_owned(),
            },
            deliver_without_asking: false,
        };
        Arc::new(Self {
            origin,
            grant: RwLock::new((Some(grant), 0)),
            exchange,
            serving: Default::default(),
            forward: Default::default(),
            recheck: Default::default(),
            listing: tokio::sync::Semaphore::new(1),
        })
    }

    #[cfg(test)]
    pub(super) fn choice_revision(&self) -> u64 {
        self.grant.read().unwrap_or_else(|e| e.into_inner()).1
    }

    #[cfg(test)]
    pub(super) fn set_choice(&self, pair: PairRef, revision: u64, enabled: bool) -> bool {
        let mut locked = self.grant.write().unwrap_or_else(|e| e.into_inner());
        if self.origin.pair != pair || locked.1 != revision {
            return false;
        }
        let Some(next) = revision.checked_add(1) else {
            return false;
        };
        let Some(grant) = &mut locked.0 else {
            return false;
        };
        grant.deliver_without_asking = enabled;
        locked.1 = next;
        true
    }

    pub(super) fn invalidate(&self) {
        self.grant.write().unwrap_or_else(|e| e.into_inner()).0 = None;
    }
}

#[derive(Default)]
pub(super) struct Routes(RwLock<Vec<Arc<Route>>>);

impl Routes {
    pub(super) fn routes(&self) -> Vec<Arc<Route>> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(super) fn exact(&self, pair: PairRef, host: &HostId) -> Option<Arc<Route>> {
        let routes = self.0.read().unwrap_or_else(|e| e.into_inner());
        let mut matches = routes
            .iter()
            .filter(|route| route.origin.pair == pair && &route.origin.host == host);
        let route = matches.next()?;
        if matches.next().is_some() || route.current(&route.origin).is_none() {
            return None;
        }
        Some(Arc::clone(route))
    }

    pub(super) fn install(&self, route: Arc<Route>) {
        let mut routes = self.0.write().unwrap_or_else(|e| e.into_inner());
        if routes
            .first()
            .is_some_and(|previous| previous.origin.sub != route.origin.sub)
        {
            return;
        }
        routes.retain(|previous| {
            previous.origin.pair != route.origin.pair
                || previous.origin.host != route.origin.host
                || previous.origin.generation >= route.origin.generation
                || previous.current(&previous.origin).is_some()
        });
        routes.push(route);
    }
}

impl Routes {
    pub(super) fn remove(&self, origin: &VerifiedOrigin) {
        self.0
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|route| route.origin != *origin);
    }
}

/// Publish a machine route in this process's directory (direct mode, or the serving pager in leader mode).
pub(crate) fn install_route(dir: &super::directory::PeerDirectory, route: Arc<Route>) {
    if let Some(serving) = serving_for(dir) {
        let _ = route.forward.set(Arc::downgrade(&serving));
        serving.send(Forward::Route(route.origin.clone()));
    }
    dir.machine_routes.install(route);
}

/// The tunnel ended: the route goes and every result still waiting on it fails.
pub(crate) fn remove_route(dir: &super::directory::PeerDirectory, origin: &VerifiedOrigin) {
    if let Some(route) = dir
        .machine_routes
        .routes()
        .into_iter()
        .find(|route| route.origin == *origin)
    {
        route.invalidate();
    }
    dir.machine_routes.remove(origin);
    if let Some(serving) = serving_for(dir) {
        serving.send(Forward::Invalidate(origin.clone()));
    }
}

#[derive(Clone)]
pub(crate) struct RemoteMessage {
    route: Arc<Route>,
    origin: VerifiedOrigin,
    wire_id: BoundedId,
    from: String,
}

impl std::fmt::Debug for RemoteMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RemoteMessage(..)")
    }
}

impl RemoteMessage {
    pub(super) fn bind(route: Arc<Route>, envelope: &mut Envelope) -> Option<Self> {
        let origin = route.origin.clone();
        if HostId::of(&envelope.from) != origin.host || route.current(&origin).is_none() {
            return None;
        }
        let wire_id = BoundedId::new(&envelope.message_id).ok()?;
        let from = remote_target(origin.pair, &envelope.from);
        let mut digest = Sha256::new();
        for field in [from.as_str(), wire_id.as_str()] {
            digest.update((field.len() as u32).to_be_bytes());
            digest.update(field.as_bytes());
        }
        envelope.message_id = format!("{:x}", digest.finalize());
        Some(Self {
            route,
            origin,
            wire_id,
            from,
        })
    }

    /// The grant at a decision (admission, release, queue commit): reread from the store first, so a revoke or a
    /// choice turned off takes effect now, not at the link's next 5 s reread (R-457 (3), §2.2).
    pub(crate) fn current(&self) -> Option<MachineGrant> {
        self.route.rechecked(&self.origin)
    }

    pub(crate) fn choice_revision(&self) -> u64 {
        self.route.grant.read().unwrap_or_else(|e| e.into_inner()).1
    }

    pub(crate) fn pair(&self) -> PairRef {
        self.origin.pair
    }

    pub(crate) fn from(&self) -> &str {
        &self.from
    }

    pub(crate) fn wire_id(&self) -> &BoundedId {
        &self.wire_id
    }

    pub(crate) fn display(&self) -> RemoteDisplay {
        // Display only: the cached grant, no store read (held lists render every row).
        self.route.current(&self.origin).map_or_else(
            || RemoteDisplay {
                pair: self.pair(),
                label: String::new(),
            },
            |grant| grant.display,
        )
    }

    pub(crate) fn sender_key(&self) -> String {
        format!("remote-{:x}", Sha256::digest(self.from.as_bytes()))
    }

    pub(crate) fn send_notice(&self, kind: fuigo_peer::NoticeKind) {
        // The decision that sends a notice reread the pin just before; the cached grant is enough here.
        if self.route.current(&self.origin).is_some() && !super::driver::remote_attached() {
            let route = Arc::clone(&self.route);
            let message_id = self.wire_id.clone();
            let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                return;
            };
            runtime.spawn(async move {
                if route.current(&route.origin).is_none() {
                    return;
                }
                let _ = route.exchange(Op::Notice { message_id, kind }).await;
            });
        }
    }
}

pub(crate) fn machine_op(op: &Op) -> bool {
    use fuigo_peer::NoticeKind;
    op.validate().is_ok()
        && serde_json::to_vec(op)
            .is_ok_and(|bytes| fuigo_peer::check_wire_frame(bytes.len()).is_ok())
        && matches!(
            op,
            Op::List { .. }
                | Op::Send { watch: false, .. }
                | Op::Notice {
                    kind: NoticeKind::Released | NoticeKind::Refused | NoticeKind::Expired,
                    ..
                }
        )
}

pub(super) async fn exact_target(route: &Route, target: &Address) -> bool {
    let mut matched = false;
    for page in 0..fuigo_peer::wire::MAX_LIST_PAGES {
        let Some(reply) = route.exchange(Op::List { page }).await else {
            return false;
        };
        if reply.validate().is_err() {
            return false;
        }
        let Reply::List { rows, more } = reply else {
            return false;
        };
        for row in rows {
            if HostId::of(&row.address) != route.origin.host {
                return false;
            }
            if row.address == *target {
                if matched {
                    return false;
                }
                matched = true;
            }
        }
        if !more {
            return matched && route.current(&route.origin).is_some();
        }
    }
    false
}

pub(crate) enum MachineRequest {
    Check(tokio::sync::oneshot::Sender<Option<MachineGrant>>),
    Outbound(tokio::sync::oneshot::Sender<Reply>),
}

#[derive(Default)]
pub(crate) struct Handoff {
    generation: u64,
    peers: std::collections::HashMap<crate::leader::ClientId, u64>,
    serving: Option<(crate::leader::ClientId, u64)>,
    offered: std::collections::HashSet<crate::leader::ClientId>,
    pending: std::collections::HashMap<u64, MachineRequest>,
    request_id: u64,
    last_inbound: Option<u64>,
    /// Origins the serving pager ended: a grant checked before the end never installs them (origins are not reused).
    ended: std::collections::VecDeque<VerifiedOrigin>,
}

impl Handoff {
    pub(crate) fn ready(
        &mut self,
        negotiated: bool,
        client: crate::leader::ClientId,
        host: &HostId,
    ) -> crate::leader::protocol::ServerMessage {
        use crate::leader::protocol::{ServerMessage, ServerXpeer};
        if !negotiated {
            return ServerMessage::Pong;
        }
        if let Some(&generation) = self.peers.get(&client) {
            return ServerMessage::Xpeer(ServerXpeer::Ready {
                generation,
                host: host.clone(),
            });
        }
        let Some(generation) = self.generation.checked_add(1) else {
            return ServerMessage::Pong;
        };
        self.generation = generation;
        self.peers.insert(client, generation);
        ServerMessage::Xpeer(ServerXpeer::Ready {
            generation,
            host: host.clone(),
        })
    }

    pub(crate) fn offer(&mut self, client: crate::leader::ClientId, generation: u64) -> bool {
        if !self.negotiated(client, generation) {
            return false;
        }
        self.offered.insert(client);
        if self.serving.is_some() {
            return false;
        }
        self.serving = Some((client, generation));
        true
    }

    pub(crate) fn negotiated(&self, client: crate::leader::ClientId, generation: u64) -> bool {
        self.peers.get(&client) == Some(&generation)
    }

    pub(crate) fn detach(&mut self, client: crate::leader::ClientId) {
        self.peers.remove(&client);
        self.offered.remove(&client);
        if self.serving.is_some_and(|(current, _)| current == client) {
            self.serving = None;
            self.pending.clear();
            self.last_inbound = None;
        }
    }

    pub(crate) fn reassign(&mut self) -> Option<(crate::leader::ClientId, u64)> {
        if self.serving.is_some() {
            return None;
        }
        let client = *self.offered.iter().min_by_key(|client| client.0)?;
        let generation = *self.peers.get(&client)?;
        self.serving = Some((client, generation));
        Some((client, generation))
    }

    pub(crate) fn is_participating(&self, client: crate::leader::ClientId) -> bool {
        self.peers.contains_key(&client)
    }

    pub(crate) fn serving(&self, client: crate::leader::ClientId, generation: u64) -> bool {
        self.serving == Some((client, generation))
    }

    pub(crate) fn accept_inbound(
        &mut self,
        client: crate::leader::ClientId,
        generation: u64,
        id: u64,
    ) -> bool {
        if !self.serving(client, generation) || self.last_inbound.is_some_and(|last| id <= last) {
            return false;
        }
        self.last_inbound = Some(id);
        true
    }

    pub(crate) fn end_origin(&mut self, origin: VerifiedOrigin) {
        if self.ended.len() >= 64 {
            self.ended.pop_front();
        }
        self.ended.push_back(origin);
    }

    pub(crate) fn origin_ended(&self, origin: &VerifiedOrigin) -> bool {
        self.ended.contains(origin)
    }

    pub(crate) fn has_service(&self) -> bool {
        self.serving.is_some()
    }

    pub(crate) fn is_serving(&self, client: crate::leader::ClientId) -> bool {
        self.serving.is_some_and(|(current, _)| current == client)
    }

    pub(crate) fn request(
        &mut self,
        request: MachineRequest,
    ) -> Option<(crate::leader::ClientId, u64, u64)> {
        self.pending.retain(|_, wait| match wait {
            MachineRequest::Check(tx) => !tx.is_closed(),
            MachineRequest::Outbound(tx) => !tx.is_closed(),
        });
        let (client, generation) = self.serving?;
        if self.pending.len() >= 64 {
            return None;
        }
        self.request_id = self.request_id.checked_add(1)?;
        self.pending.insert(self.request_id, request);
        Some((client, generation, self.request_id))
    }

    pub(crate) fn checked(
        &mut self,
        client: crate::leader::ClientId,
        generation: u64,
        id: u64,
        is_check: bool,
    ) -> Option<MachineRequest> {
        if !self.serving(client, generation)
            || self
                .pending
                .get(&id)
                .is_none_or(|pending| matches!(pending, MachineRequest::Check(_)) != is_check)
        {
            return None;
        }
        self.pending.remove(&id)
    }
}

/// The leader installs (or, for an origin it already holds, refreshes) the serving pager's route with the grant it
/// just checked (R-459 (2)); `None` ends it.
pub(crate) fn serve_route(
    dir: &super::directory::PeerDirectory,
    origin: VerifiedOrigin,
    grant: Option<MachineGrant>,
    exchange: Arc<dyn Exchange>,
    home: std::path::PathBuf,
) {
    let held = dir
        .machine_routes
        .routes()
        .into_iter()
        .find(|route| route.origin == origin);
    if let Some(route) = held
        .as_ref()
        .filter(|route| route.current(&route.origin).is_some())
    {
        route.refresh(grant);
        return;
    }
    let Some(grant) = grant else {
        return;
    };
    // A route the leader ended when its serving pager left comes back as a new route through the new one.
    if held.is_some() {
        dir.machine_routes.remove(&origin);
    }
    let route = Route::live(origin, grant, exchange);
    route.set_recheck(leader_recheck(home, &route.origin));
    dir.machine_routes.install(route);
}

/// R-460 (3) on a leader route: the leader rereads the pin from the same store the pager's link pins from (one home
/// per machine), so a local revoke or choice-off counts at the very next decision, not at the pager's 5 s reread.
fn leader_recheck(home: std::path::PathBuf, origin: &VerifiedOrigin) -> Recheck {
    let (sub, pair) = (uuid::Uuid::from_bytes(origin.sub), origin.pair);
    Box::new(move || {
        let host = crate::phone::keys::StaticKey::read(&home).ok()?;
        let mut store = crate::phone::devices::PeerStore::new(&home);
        let counters = crate::phone::devices::PeerCounters::load(&mut store, &host);
        let pin = store
            .qualifying(sub, &counters, &host)
            .into_iter()
            .find(|pin| pin.pair_ref == pair.0)?;
        Some(MachineGrant {
            display: RemoteDisplay {
                pair,
                label: pin.label,
            },
            deliver_without_asking: pin.deliver_without_asking,
        })
    })
}

/// What a leader-mode pager's serving directory hands to the leader (W-XPEER §7.1 leader handoff).
pub(crate) enum Forward {
    Route(VerifiedOrigin),
    Invalidate(VerifiedOrigin),
    Inbound(VerifiedOrigin, Box<Op>, tokio::sync::oneshot::Sender<Reply>),
}

/// The hand-on queues of one service: Inbound (bounded, 64) and Route/Invalidate (never dropped, review N1).
type Forwarders = (
    tokio::sync::mpsc::Sender<Forward>,
    tokio::sync::mpsc::UnboundedSender<Forward>,
);

/// The serving directory outlives one Serve: the link's routes stay in it, and the next Serve hands them on again.
struct Serving {
    dir: Arc<super::directory::PeerDirectory>,
    forward: RwLock<Option<Forwarders>>,
}

impl Serving {
    fn sender(&self) -> Option<tokio::sync::mpsc::Sender<Forward>> {
        self.forward
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(inbound, _)| inbound.clone())
    }

    /// Not serving: nothing goes out (the leader already ended every route it held). Route and Invalidate are never
    /// dropped: a missed one leaves the leader's cached grant stale. Their queue has no cap; it takes one entry per
    /// tunnel or grant change, and the bridge reads it first.
    fn send(&self, forward: Forward) {
        if let Some((_, control)) = self
            .forward
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = control.send(forward);
        }
    }
}

#[cfg(not(test))]
static SERVING: RwLock<Option<Arc<Serving>>> = RwLock::new(None);

#[cfg(test)]
thread_local! {
    // Tests run many pagers in one process: each test thread has its own.
    static SERVING: std::cell::RefCell<Option<Arc<Serving>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(not(test))]
fn serving() -> Option<Arc<Serving>> {
    SERVING.read().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(test)]
fn serving() -> Option<Arc<Serving>> {
    SERVING.with(|cell| cell.borrow().clone())
}

#[cfg(not(test))]
fn set_serving(next: Option<Arc<Serving>>) {
    *SERVING.write().unwrap_or_else(|e| e.into_inner()) = next;
}

#[cfg(test)]
fn set_serving(next: Option<Arc<Serving>>) {
    SERVING.with(|cell| *cell.borrow_mut() = next);
}

/// The live hand-on sender, for a test that sends from another thread (the serving cell is per thread in tests).
#[cfg(test)]
pub(crate) fn serving_sender() -> Option<tokio::sync::mpsc::Sender<Forward>> {
    serving()?.sender()
}

fn serving_for(dir: &super::directory::PeerDirectory) -> Option<Arc<Serving>> {
    serving().filter(|serving| std::ptr::eq(Arc::as_ptr(&serving.dir), dir))
}

/// The directory of this pager while it serves its leader's inbox: the link's machine driver publishes its routes
/// here when the process has no inbox of its own.
pub(crate) fn serving_directory() -> Option<Arc<super::directory::PeerDirectory>> {
    serving().map(|serving| Arc::clone(&serving.dir))
}

/// The leader never answers an inbound op it dropped; the tunnel gets no reply after this.
const LEADER_INBOUND_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// An op of the other machine that reached the serving directory goes to the leader's directory.
pub(super) async fn forward_inbound(
    dir: &super::directory::PeerDirectory,
    origin: &VerifiedOrigin,
    op: &Op,
) -> Option<Option<Reply>> {
    let serving = serving_for(dir)?;
    // Not a machine op, or not serving: no answer, as the direct directory gives none.
    let Some(sender) = serving.sender().filter(|_| machine_op(op)) else {
        return Some(None);
    };
    let (answer, reply) = tokio::sync::oneshot::channel();
    if sender
        .send(Forward::Inbound(
            origin.clone(),
            Box::new(op.clone()),
            answer,
        ))
        .await
        .is_err()
    {
        return Some(None);
    }
    let answered = tokio::time::timeout(LEADER_INBOUND_WAIT, reply)
        .await
        .ok()
        .and_then(Result::ok);
    // R-462 (a): a Send the leader took and never answered (timeout, lost connection) may have been committed there:
    // uncertain, never "not accepted". One never handed on is refused explicitly (`refuse_unsent`).
    Some(answered.or_else(|| {
        matches!(op, Op::Send { .. }).then_some(Reply::Send {
            outcome: fuigo_peer::DeliveryOutcome::Unknown {},
        })
    }))
}

/// An Inbound that never reached the leader: a Send is a plain refusal (W-XPEER §3.2); other ops get no answer.
fn refuse_unsent(op: &Op, answer: tokio::sync::oneshot::Sender<Reply>) {
    if matches!(op, Op::Send { .. }) {
        let _ = answer.send(Reply::Send {
            outcome: fuigo_peer::DeliveryOutcome::Rejected {
                reason: fuigo_peer::RejectReason::Unavailable,
            },
        });
    }
}

/// A leader-mode pager serving its leader's inbox (R-459 (2)): a peer directory with the leader's HostId, no listener
/// and no sessions. The link's routes land in it; while a service lives, Route, Invalidate and Inbound go to the
/// leader, and a new service first hands on every live route.
pub struct LeaderService {
    generation: u64,
    serving: Arc<Serving>,
    sender: tokio::sync::mpsc::Sender<Forward>,
    forwards: tokio::sync::mpsc::Receiver<Forward>,
    control: tokio::sync::mpsc::UnboundedReceiver<Forward>,
    pending: std::collections::HashMap<u64, tokio::sync::oneshot::Sender<Reply>>,
    next_id: u64,
}

impl LeaderService {
    pub fn start(generation: u64, host: HostId) -> Self {
        let serving = match serving() {
            Some(serving) if serving.dir.host_id() == &host => serving,
            _ => {
                let serving = Arc::new(Serving {
                    dir: super::directory::PeerDirectory::new(host),
                    forward: RwLock::new(None),
                });
                set_serving(Some(Arc::clone(&serving)));
                serving
            }
        };
        let (sender, forwards) = tokio::sync::mpsc::channel(64);
        let (control_sender, control) = tokio::sync::mpsc::unbounded_channel();
        for route in serving.dir.machine_routes.routes() {
            if route.current(&route.origin).is_some() {
                let _ = control_sender.send(Forward::Route(route.origin.clone()));
            }
        }
        *serving.forward.write().unwrap_or_else(|e| e.into_inner()) =
            Some((sender.clone(), control_sender));
        Self {
            generation,
            serving,
            sender,
            forwards,
            control,
            pending: Default::default(),
            next_id: 0,
        }
    }

    /// The next packet for the leader. Cancel-safe.
    pub async fn next_packet(&mut self) -> crate::leader::protocol::ClientXpeer {
        use crate::leader::protocol::ClientXpeer;
        let generation = self.generation;
        loop {
            // Route/Invalidate first: a route reaches the leader before any Inbound queued after it.
            let forward = tokio::select! {
                biased;
                Some(forward) = self.control.recv() => forward,
                Some(forward) = self.forwards.recv() => forward,
                else => return std::future::pending().await,
            };
            match forward {
                Forward::Route(origin) => return ClientXpeer::Route { generation, origin },
                Forward::Invalidate(origin) => {
                    return ClientXpeer::Invalidate { generation, origin };
                }
                Forward::Inbound(origin, op, answer) => {
                    self.pending.retain(|_, waiting| !waiting.is_closed());
                    let Some(id) = self.next_id.checked_add(1) else {
                        refuse_unsent(&op, answer);
                        continue;
                    };
                    if self.pending.len() >= 64 {
                        refuse_unsent(&op, answer);
                        continue;
                    }
                    self.next_id = id;
                    self.pending.insert(id, answer);
                    return ClientXpeer::Inbound {
                        generation,
                        id,
                        origin,
                        op,
                    };
                }
            }
        }
    }

    /// The leader's answer to an Inbound of this generation; unmatched or repeated ids are dropped.
    pub fn result(&mut self, generation: u64, id: u64, reply: Reply) {
        if generation == self.generation
            && reply.validate().is_ok()
            && let Some(answer) = self.pending.remove(&id)
        {
            let _ = answer.send(reply);
        }
    }

    pub fn directory(&self) -> ServingDirectory {
        ServingDirectory(Arc::clone(&self.serving.dir))
    }
}

impl Drop for LeaderService {
    fn drop(&mut self) {
        // R-464 (2): closed first, so a Send arriving during shutdown is refused at the send, not dropped unanswered
        // (which reads as uncertain). Inbound still queued here never reached the leader.
        self.forwards.close();
        // `try_recv` reports Empty (not Disconnected) while a send that already holds a permit is still writing;
        // stopping there would drop that Send unanswered, so drain until the channel reports Disconnected.
        loop {
            match self.forwards.try_recv() {
                Ok(Forward::Inbound(_, op, answer)) => refuse_unsent(&op, answer),
                Ok(_) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => std::thread::yield_now(),
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        let mut forward = self
            .serving
            .forward
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if forward
            .as_ref()
            .is_some_and(|(current, _)| current.same_channel(&self.sender))
        {
            *forward = None;
        }
    }
}

/// The serving directory, for answering the leader's Check and Outbound off the bridge's loop.
#[derive(Clone)]
pub struct ServingDirectory(Arc<super::directory::PeerDirectory>);

impl ServingDirectory {
    pub async fn serve(
        self,
        packet: crate::leader::protocol::ServerXpeer,
    ) -> Option<crate::leader::protocol::ClientXpeer> {
        use crate::leader::protocol::{ClientXpeer, ServerXpeer};
        match packet {
            ServerXpeer::Check {
                generation,
                id,
                origin,
            } => Some(ClientXpeer::Checked {
                generation,
                id,
                grant: self.0.machine_grant(&origin),
            }),
            ServerXpeer::Outbound {
                generation,
                id,
                origin,
                op,
            } if machine_op(&op) => Some(ClientXpeer::Result {
                generation,
                id,
                reply: self.0.serve_machine_outbound(&origin, *op).await?,
            }),
            _ => None,
        }
    }
}

#[cfg(test)]
pub(crate) fn route_count(dir: &super::directory::PeerDirectory) -> usize {
    dir.machine_routes.routes().len()
}

/// The first route's grant as a decision sees it now (the pin reread when the route has a recheck).
#[cfg(test)]
pub(crate) fn first_rechecked(dir: &super::directory::PeerDirectory) -> Option<MachineGrant> {
    let route = dir.machine_routes.routes().into_iter().next()?;
    route.rechecked(&route.origin)
}

#[cfg(test)]
pub(crate) fn first_grant(dir: &super::directory::PeerDirectory) -> Option<MachineGrant> {
    let route = dir.machine_routes.routes().into_iter().next()?;
    route.current(&route.origin)
}

#[cfg(test)]
pub(crate) async fn first_exchange(dir: &super::directory::PeerDirectory, op: Op) -> Option<Reply> {
    let route = dir.machine_routes.routes().into_iter().next()?;
    route.exchange(op).await
}

/// A send of the `send_message` tool's machine branch, for the link witnesses.
#[cfg(test)]
pub(crate) async fn send_machine(
    dir: &super::directory::PeerDirectory,
    session: &str,
    pair: PairRef,
    to: Address,
    envelope: Envelope,
) -> Result<fuigo_peer::DeliveryOutcome, fuigo_peer::host::PeerHostError> {
    super::tool_host::send_machine(dir, session, pair, to, envelope, false).await
}

/// Seams for the pager's leader-bridge test (R-462 (b)): a leader with the machine handoff on, and a route in the
/// serving directory as the link installs one. Built only with `test-support`.
#[cfg(feature = "test-support")]
pub mod test_support {
    use super::*;
    use crate::peer_inbox::directory::PeerDirectory;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const LEADER_HOST: &str = "0123456789abcdef0123456789abcdef";
    const OTHER_HOST: &str = "fedcba9876543210fedcba9876543210";

    /// A leader whose machine directory has no sessions.
    pub struct MachineLeader {
        pub cancel: tokio_util::sync::CancellationToken,
        dir: Arc<PeerDirectory>,
        _server: crate::leader::server::ServerHandle,
    }

    /// `home` is the pin store the leader's routes reread.
    pub async fn machine_leader(
        socket: std::path::PathBuf,
        home: std::path::PathBuf,
    ) -> Option<MachineLeader> {
        let dir = PeerDirectory::new(HostId::new(LEADER_HOST).ok()?);
        let server =
            crate::leader::server::spawn_machine_test_leader(socket, &dir, true, Some(home))
                .await
                .ok()?;
        Some(MachineLeader {
            cancel: server.cancel.clone(),
            dir,
            _server: server,
        })
    }

    impl MachineLeader {
        pub fn routes(&self) -> usize {
            self.dir.machine_routes.routes().len()
        }

        /// The leader lists the other machine through its route (Outbound to the serving pager).
        pub async fn list(&self) -> Option<Reply> {
            let route = self.dir.machine_routes.routes().into_iter().next()?;
            route.exchange(Op::List { page: 0 }).await
        }
    }

    /// A pager-side serving directory is published (a Serve started a `LeaderService`).
    pub fn serving() -> bool {
        serving_directory().is_some()
    }

    /// The other machine's tunnel: answers every op with an empty list and counts them.
    #[derive(Default)]
    struct Tunnel(AtomicUsize);

    impl Exchange for Tunnel {
        fn exchange(&self, _op: Op) -> HostFuture<'_, Option<Reply>> {
            Box::pin(async move {
                self.0.fetch_add(1, Ordering::SeqCst);
                Some(Reply::List {
                    rows: Vec::new(),
                    more: false,
                })
            })
        }
    }

    pub struct ServingRoute {
        dir: Arc<PeerDirectory>,
        origin: VerifiedOrigin,
        tunnel: Arc<Tunnel>,
    }

    /// Install a route in the serving directory, as the link does for a discovered tunnel.
    pub fn serving_route() -> Option<ServingRoute> {
        let dir = serving_directory()?;
        let origin =
            VerifiedOrigin::discovered([1; 16], PairRef([2; 16]), HostId::new(OTHER_HOST).ok()?)?;
        let grant = MachineGrant {
            display: RemoteDisplay {
                pair: origin.pair,
                label: "Laptop".to_owned(),
            },
            deliver_without_asking: false,
        };
        let tunnel = Arc::new(Tunnel::default());
        install_route(&dir, Route::live(origin.clone(), grant, tunnel.clone()));
        Some(ServingRoute {
            dir,
            origin,
            tunnel,
        })
    }

    impl ServingRoute {
        /// An op of the other machine arriving through the tunnel.
        pub async fn inbound(&self, op: Op) -> Option<Reply> {
            self.dir.machine_inbound(&self.origin, op).await
        }

        /// Ops that went out through the tunnel.
        pub fn tunnel_ops(&self) -> usize {
            self.tunnel.0.load(Ordering::SeqCst)
        }
    }

    /// R-467 (1): one terminal's own peer directory, so a test runs two machines in one process (production uses the
    /// process's inbox). Opaque: only the helpers below reach it.
    #[derive(Clone)]
    pub struct MachineDirectory(Arc<PeerDirectory>);

    impl MachineDirectory {
        pub fn new(host: &str) -> Option<Self> {
            Some(Self(PeerDirectory::new(HostId::new(host).ok()?)))
        }

        /// Live machine routes (one per paired machine with an open tunnel).
        pub fn route_count(&self) -> usize {
            self.0.machine_routes.routes().len()
        }

        /// A session `id` with the real admission state, as a pager terminal has it: opted in, inbound Accept, a
        /// present human owner, ask-first, no tools (the safe receiving surface).
        pub fn register(&self, id: &str) -> Option<Terminal> {
            use crate::session::message_delivery::PeerOwner;
            use crate::session::peer_admission::{
                Live, OperatorPresence, PeerAdmissionConfig, PeerAdmissionState,
            };
            // Its own ingress with the real limits, as a session of another process has.
            let state = Arc::new(PeerAdmissionState::with_host(Arc::new(
                std::sync::Mutex::new(fuigo_peer::PeerIngress::default()),
            )));
            state.configure(PeerAdmissionConfig {
                opted_in: true,
                policy: fuigo_config_types::PeerInboundPolicy::Accept,
                operator: OperatorPresence::Present,
                relay_driven: false,
            });
            let owner = PeerOwner::new(1, 1, false);
            let tools = Arc::new(fuigo_tools::registry::types::FinalizedToolset::empty_for_test());
            let gate = state.gate();
            gate.set_interactive();
            gate.set_owner(Some(owner));
            gate.set_tool_surface(Arc::clone(&tools));
            let live = Live {
                feature_on: true,
                receiver_mode: ask_first(),
            };
            let (handle, notices) = crate::session::message_delivery::peer_test_admission_session(
                id,
                Arc::clone(&state),
                live,
            );
            let address = self.0.register(id, handle, id, "ref").ok()?;
            Some(Terminal {
                dir: Arc::clone(&self.0),
                session: id.to_owned(),
                address,
                state,
                owner,
                notices: tokio::sync::Mutex::new(notices),
                _tools: tools,
            })
        }
    }

    fn ask_first() -> fuigo_peer::PeerMode {
        fuigo_peer::PeerMode::new(false, fuigo_peer::PeerBase::Default, false)
    }

    /// The link's machine routes go to `dir` instead of the process's inbox.
    pub fn with_directory<A: crate::phone::link::Access>(
        link: crate::phone::link::Link<A>,
        dir: &MachineDirectory,
    ) -> crate::phone::link::Link<A> {
        link.with_machine_directory(Arc::clone(&dir.0))
    }

    /// A registered session of one terminal: it sends to the other machine, and its human sees and releases what it
    /// holds.
    pub struct Terminal {
        dir: Arc<PeerDirectory>,
        session: String,
        address: Address,
        state: Arc<crate::session::peer_admission::PeerAdmissionState>,
        owner: crate::session::message_delivery::PeerOwner,
        notices: tokio::sync::Mutex<
            tokio::sync::mpsc::UnboundedReceiver<(String, fuigo_peer::NoticeKind)>,
        >,
        /// The gate holds the tool surface weakly.
        _tools: Arc<fuigo_tools::registry::types::FinalizedToolset>,
    }

    impl Terminal {
        pub fn address(&self) -> &Address {
            &self.address
        }

        /// Send `body` as message `id` to `to` through the paired machine's route, as the send tool does.
        pub async fn send(
            &self,
            to: &Address,
            id: &str,
            body: &str,
        ) -> Result<fuigo_peer::DeliveryOutcome, fuigo_peer::host::PeerHostError> {
            use crate::session::peer_message::{OutgoingParts, build_outgoing_envelope};
            let host = HostId::of(to);
            let Some(route) = self
                .dir
                .machine_routes
                .routes()
                .into_iter()
                .find(|route| route.origin.host == host)
            else {
                return Err(fuigo_peer::host::PeerHostError::Unavailable(
                    "no route".to_owned(),
                ));
            };
            // The stamping constructor, as the send tool builds it (S7.2); this terminal has no denials.
            let envelope = build_outgoing_envelope(
                OutgoingParts {
                    message_id: id.into(),
                    seq: 1,
                    from: self.address.clone(),
                    from_name: "sender".into(),
                    from_auto_title: None,
                    from_ref: "3f2a9c10".into(),
                    from_mode: ask_first(),
                    from_operator: fuigo_peer::OperatorKind::Human,
                    conversation_id: "c-1".into(),
                    hop: 1,
                    body: body.into(),
                },
                &fuigo_workspace::permission::DenialLog::default(),
                fuigo_workspace::permission::mono_secs(),
            );
            super::super::tool_host::send_machine(
                &self.dir,
                &self.session,
                route.origin.pair,
                to.clone(),
                envelope,
                false,
            )
            .await
        }

        /// What this terminal's human sees held, oldest first: each row's trusted origin (the paired machine's local
        /// label; a remote message's ID is not the sender's).
        pub fn held(&self) -> Vec<String> {
            self.state
                .list_held_as(crate::session::peer_admission::now_mono(), Some(self.owner))
                .into_iter()
                .map(|row| row.remote.map_or_else(String::new, |origin| origin.label))
                .collect()
        }

        /// The released messages the session takes for its next turn, as their bodies (the delivery after a release).
        pub fn drain(&self) -> Vec<String> {
            let live = crate::session::peer_admission::Live {
                feature_on: true,
                receiver_mode: ask_first(),
            };
            self.state
                .drain(crate::session::peer_admission::now_mono(), &live)
                .0
                .into_iter()
                .map(|envelope| envelope.body)
                .collect()
        }

        /// The human releases the held row at `index` (oldest first).
        pub fn release(&self, index: usize) -> bool {
            let now = crate::session::peer_admission::now_mono();
            let live = crate::session::peer_admission::Live {
                feature_on: true,
                receiver_mode: ask_first(),
            };
            self.state
                .list_held_as(now, Some(self.owner))
                .into_iter()
                .nth(index)
                .is_some_and(|row| {
                    self.state
                        .release_as(&row.message_id, &row.token, now, &live, Some(self.owner))
                        .is_ok()
                })
        }

        /// The next typed notice about a message this terminal sent: its id and kind.
        pub async fn next_notice(
            &self,
            within: std::time::Duration,
        ) -> Option<(String, fuigo_peer::NoticeKind)> {
            tokio::time::timeout(within, self.notices.lock().await.recv())
                .await
                .ok()
                .flatten()
        }
    }
}
