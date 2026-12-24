//! The sessions a host offers to peers (packet 8d; DESIGN S1.4, S3.6) and the per-connection [`InboxHost`].
//!
//! The ONLY way a message leaves this module is `MessageDeliveryHandle::deliver_peer_message`, which sends one
//! channel command and awaits the session's own admission decision. Nothing here builds a session command, touches
//! a command channel, submits to admission or reaches the host ingress; a source-pin test enforces it.
// Inert until packet 8e wires a host; only the tests construct these.
#![cfg_attr(not(test), allow(dead_code))]

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use fuigo_peer::limits::{LIST_PAGE_ROWS, MAX_ID_BYTES, MAX_LIST_ROWS};
use fuigo_peer::wire::{
    MAX_LIST_PAGES, ROSTER_CWD_BYTES, ROSTER_MODEL_BYTES, ROSTER_PENDING_BYTES,
    ROSTER_REPO_KEY_LEN, ROSTER_REPO_NAME_BYTES, ROSTER_SUMMARY_BYTES, ROSTER_TITLE_BYTES,
};
use fuigo_peer::{
    Address, BoundedId, DeliveryOutcome, Envelope, HostId, NoticeKind, OperatorKind, PeerMode,
    ROSTER_PAGE_ROWS, RejectReason, RosterRow, SessionRow, is_valid_display_name, roster_text,
};

use super::conn::InboxHost;
use super::host::{RegistryEntry, RegistryPort};
use super::watch::{SentWatch, WatchTable};
use crate::session::message_delivery::{MessageDeliveryHandle, PeerGate};
use crate::session::peer_admission::PeerSubmit;
use crate::session::peer_watch::NoticeOut;

/// Why a session could not be registered. Fixed variants only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegisterError {
    BadSessionId,
    BadField,
    Full,
}

/// Called with (peer host id from its hello, message id, kind) for each notice. Set by the host in 8e; none by
/// default, in which case a notice is acknowledged and dropped (there is no notice entry in the session yet).
///
/// The sink carries ONLY the typed kind and the bounded id: no free-text field. The id is peer-supplied and is
/// not checked against any outstanding message. 8e must NEVER render a peer-supplied string from it (not the id,
/// not anything derived from it) to a person or a model; match on the typed kind only.
pub(crate) type NoticeSink = Arc<dyn Fn(&HostId, &BoundedId, NoticeKind) + Send + Sync>;

struct Entry {
    incarnation: u64,
    handle: MessageDeliveryHandle,
    name: String,
    session_ref: String,
    /// Opt-in state kept by the session's admission state. A session that is not opted in (or is relay driven) is not
    /// listed and not addressable (S4.1): the registration stays, only the view of it changes.
    gate: Arc<PeerGate>,
}

#[derive(Default)]
struct Inner {
    machine_sends: HashMap<String, std::collections::VecDeque<MachineSent>>,
    /// Highest incarnation ever issued per session id. Survives `unregister`, so an old address is never revived.
    counters: HashMap<String, u64>,
    live: BTreeMap<String, Entry>,
    notice_sink: Option<NoticeSink>,
    /// Message ids each session sent (a bounded ring per session), so a notice reaches only the session that sent it.
    sent: HashMap<String, std::collections::VecDeque<Sent>>,
    /// Packet 11: the sender-side watches (`watch.rs`).
    watches: WatchTable,
    /// Where the sessions' watch books put the notices they produce (set by the inbox; the pump sends them).
    notice_out: Option<NoticeOut>,
    /// F1 lane A: the agent that answers `roster` and `stop` (set by the host when an agent serves the registry).
    registry: Option<RegistryPort>,
}

struct MachineSent {
    route: Arc<super::xpeer::Route>,
    wire_id: fuigo_peer::BoundedId,
    target: Address,
    deadline: u64,
    held: bool,
    notice: Option<NoticeKind>,
}

/// One outstanding record of a message a session sent (S9.3): the id, the target it went to and whether it is watched.
struct Sent {
    id: String,
    /// `None` only for a record made by the test-only `note_sent`: its host is not checked.
    target: Option<Address>,
    watch: bool,
    /// A `released` notice for this watched id was already accepted: a second one is a replay and is dropped.
    released_seen: bool,
}

impl Inner {
    /// The session's own sender-side watches go with it.
    fn watches_of_session_removed(&mut self, session_id: &str) {
        for w in self
            .watches
            .snapshot()
            .into_iter()
            .filter(|w| w.session_id == session_id)
        {
            self.watches.remove(&w.message_id);
        }
    }
}

/// Outstanding message ids kept per session.
const SENT_IDS_PER_SESSION: usize = 64;

/// Session id -> (incarnation, delivery handle, list fields) for one host. The incarnation counter lives in memory:
/// the host id is minted per process, so an address from an earlier process names another host anyway.
pub(crate) struct PeerDirectory {
    host_id: HostId,
    pub(super) machine_routes: super::xpeer::Routes,
    machine_lists: tokio::sync::Semaphore,
    inner: Mutex<Inner>,
    /// Armed watches over all sessions of this host (receiver side, S9.1): the host cap.
    watch_total: Arc<AtomicUsize>,
}

impl PeerDirectory {
    pub(crate) fn new(host_id: HostId) -> Arc<Self> {
        Arc::new(Self {
            host_id,
            machine_routes: Default::default(),
            machine_lists: tokio::sync::Semaphore::new(8),
            inner: Mutex::new(Inner::default()),
            watch_total: Arc::default(),
        })
    }

    pub(crate) fn host_id(&self) -> &HostId {
        &self.host_id
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn set_notice_sink(&self, sink: NoticeSink) {
        self.lock().notice_sink = Some(sink);
    }

    pub(crate) fn set_registry(&self, port: RegistryPort) {
        self.lock().registry = Some(port);
    }

    /// F1 lane A: rows `[page * 16, page * 16 + 16)` of the resident main sessions the agent reports, in session-id order,
    /// and whether more follow. Unlike `list`, opt-in plays no part: the registry lists every main session of this host.
    /// `None` when `features.dashboard_registry` is off here.
    pub(crate) async fn roster_page(&self, page: u32) -> Option<(Vec<RosterRow>, bool)> {
        if !super::host::dashboard_registry_enabled() {
            return None;
        }
        let port = self.lock().registry.clone();
        let mut entries = match port {
            Some(port) => port.rows().await,
            None => Vec::new(),
        };
        entries.sort_by(|a, b| a.entry.session_id.cmp(&b.entry.session_id));
        entries.truncate(ROSTER_PAGE_ROWS * MAX_LIST_PAGES as usize);
        let start = (page as usize).saturating_mul(ROSTER_PAGE_ROWS);
        let more = entries.len() > start.saturating_add(ROSTER_PAGE_ROWS);
        let page_entries: Vec<RegistryEntry> = entries
            .into_iter()
            .skip(start)
            .take(ROSTER_PAGE_ROWS)
            .collect();
        let addresses: Vec<Option<Address>> = {
            let g = self.lock();
            page_entries
                .iter()
                .map(|e| {
                    let id = &e.entry.session_id;
                    let incarnation = g.live.get(id).map_or(0, |l| l.incarnation);
                    Address::new(self.host_id.as_str(), id, incarnation).ok()
                })
                .collect()
        };
        // Looked up when the session became resident (`note_session_cwd`); a folder not seen yet (the session changed
        // directory, or the cache started over) is looked up in the background and grouped from the next request. A
        // request never waits on git.
        let repos: Vec<(Option<String>, Option<String>)> = page_entries
            .iter()
            .map(|e| {
                note_session_cwd(&e.entry.cwd);
                cached_repo(&e.entry.cwd)
            })
            .collect();
        let pid = std::process::id();
        let rows = page_entries
            .into_iter()
            .zip(addresses)
            .enumerate()
            .filter_map(|(i, (e, address))| {
                let (repo_key, repo_name) = repos.get(i).cloned().unwrap_or((None, None));
                let RegistryEntry { entry, pending } = e;
                Some(RosterRow {
                    address: address?,
                    session_ref: roster_text(&entry.session_id, MAX_ID_BYTES),
                    title: roster_text(entry.title.as_deref().unwrap_or(""), ROSTER_TITLE_BYTES),
                    cwd: roster_text(&entry.cwd, ROSTER_CWD_BYTES),
                    repo_key,
                    repo_name: repo_name.map(|n| roster_text(&n, ROSTER_REPO_NAME_BYTES)),
                    is_worktree: entry.is_worktree,
                    model_id: entry.model_id.map(|m| roster_text(&m, ROSTER_MODEL_BYTES)),
                    activity: entry.activity,
                    pending: pending.map(|p| roster_text(&p, ROSTER_PENDING_BYTES)),
                    last_turn_summary: entry
                        .last_turn_summary
                        .map(|t| roster_text(&t, ROSTER_SUMMARY_BYTES)),
                    last_change_unix_ms: entry.last_change_unix_ms,
                    pid,
                })
            })
            .collect();
        Some((rows, more))
    }

    /// F1 lane A: ask the agent to stop the named session's turn. `None` when `features.dashboard_registry` is off here.
    pub(crate) async fn stop_session(&self, session_ref: &BoundedId) -> Option<bool> {
        if !super::host::dashboard_registry_enabled() {
            return None;
        }
        let port = self.lock().registry.clone();
        Some(match port {
            Some(port) => port.stop(session_ref.as_str()).await,
            None => false,
        })
    }

    /// Offer a session. Raises the incarnation (a re-registered id gets a NEW one) and returns the address.
    pub(crate) fn register(
        &self,
        session_id: &str,
        handle: MessageDeliveryHandle,
        name: &str,
        session_ref: &str,
    ) -> Result<Address, RegisterError> {
        if !is_valid_display_name(name) || session_ref.len() > MAX_ID_BYTES {
            return Err(RegisterError::BadField);
        }
        let mut g = self.lock();
        if !g.live.contains_key(session_id) && g.live.len() >= MAX_LIST_ROWS {
            return Err(RegisterError::Full);
        }
        let gate = handle.peer_gate().clone();
        let next = g
            .counters
            .get(session_id)
            .copied()
            .unwrap_or(0)
            .saturating_add(1);
        let address = Address::new(self.host_id.as_str(), session_id, next)
            .map_err(|_| RegisterError::BadSessionId)?;
        g.counters.insert(session_id.to_owned(), next);
        // A new incarnation starts with no sent ids: the previous session's ids are not its own.
        g.sent.remove(session_id);
        g.machine_sends.remove(session_id);
        g.live.insert(
            session_id.to_owned(),
            Entry {
                incarnation: next,
                handle,
                name: name.to_owned(),
                session_ref: session_ref.to_owned(),
                gate,
            },
        );
        Ok(address)
    }

    /// Test only: a record with no target, whose host is not checked.
    #[cfg(test)]
    pub(crate) fn note_sent(&self, session_id: &str, message_id: &str) {
        self.note_sent_inner(session_id, message_id, None, false);
    }

    /// Remember that `session_id` sent `message_id` to `target` (packet 9 calls this before it sends). A notice is accepted only
    /// for a recorded id AND only from the host `target` names (S9.3). `watch` also records the watch (packet 11). Bounded: the
    /// oldest id goes first.
    pub(crate) fn note_sent_to(
        &self,
        session_id: &str,
        message_id: &str,
        target: &Address,
        watch: bool,
    ) {
        self.note_sent_inner(session_id, message_id, Some(target.clone()), watch);
    }

    fn note_sent_inner(
        &self,
        session_id: &str,
        message_id: &str,
        target: Option<Address>,
        watch: bool,
    ) {
        let pushed_out = {
            let mut g = self.lock();
            if !g.live.contains_key(session_id) {
                return;
            }
            let ring = g.sent.entry(session_id.to_owned()).or_default();
            // A duplicate id is dropped: it must not push a live id out of the ring.
            if ring.iter().any(|m| m.id == message_id) {
                return;
            }
            if ring.len() >= SENT_IDS_PER_SESSION {
                ring.pop_front();
            }
            ring.push_back(Sent {
                id: message_id.to_owned(),
                target: target.clone(),
                watch,
                released_seen: false,
            });
            match (watch, target) {
                (true, Some(target)) => g.watches.add(SentWatch {
                    session_id: session_id.to_owned(),
                    message_id: message_id.to_owned(),
                    target,
                    since: std::time::Instant::now(),
                    gone_passes: 0,
                }),
                _ => Vec::new(),
            }
        };
        // Past a cap the oldest watch ends now, locally, as `unavailable` (never unbounded).
        for w in pushed_out {
            self.notify_local(&w.session_id, &w.message_id, Some(NoticeKind::Unavailable));
        }
    }

    /// The send was not accepted (rejected, or answered without a watch): the watch is not outstanding.
    pub(crate) fn forget_watch(&self, message_id: &str) {
        let mut g = self.lock();
        g.watches.remove(message_id);
        for ring in g.sent.values_mut() {
            for s in ring.iter_mut().filter(|s| s.id == message_id) {
                s.watch = false;
            }
        }
    }

    pub(super) fn with_watches<R>(&self, f: impl FnOnce(&mut WatchTable) -> R) -> R {
        f(&mut self.lock().watches)
    }

    /// Whether the session `a` names is registered here under that incarnation.
    pub(super) fn target_alive(&self, a: &Address) -> bool {
        self.lock()
            .live
            .get(a.session_id())
            .is_some_and(|e| e.incarnation == a.incarnation())
    }

    pub(crate) fn set_notice_out(&self, tx: NoticeOut) {
        self.lock().notice_out = Some(tx);
    }

    pub(crate) fn take_notice_out(&self) -> Option<NoticeOut> {
        self.lock().notice_out.take()
    }

    fn notice_out(&self) -> Option<NoticeOut> {
        self.lock().notice_out.clone()
    }

    /// The host is shutting down: every outstanding watch or hold record of every session is told `exited` (S9.2).
    pub(crate) fn announce_exit(&self) {
        let books: Vec<_> = self
            .lock()
            .live
            .values()
            .map(|e| e.handle.clone())
            .collect();
        for h in books {
            h.peer_gate().watches.end_all(NoticeKind::Exited);
        }
    }

    /// A local verdict for a session's own record (`None` = `outcome unknown`): the record is consumed and the session told.
    pub(super) fn notify_local(
        &self,
        session_id: &str,
        message_id: &str,
        kind: Option<NoticeKind>,
    ) {
        let (handle, target) = {
            let mut g = self.lock();
            g.watches.remove(message_id);
            let target = g.sent.get_mut(session_id).and_then(|ring| {
                let pos = ring.iter().position(|s| s.id == message_id)?;
                ring.remove(pos).and_then(|s| s.target)
            });
            (g.live.get(session_id).map(|e| e.handle.clone()), target)
        };
        if let Some(h) = handle {
            h.record_sent_notice_wake(
                message_id,
                kind,
                target.map_or_else(|| "(unknown)".to_owned(), |t| t.to_string()),
            );
        }
    }

    /// Deliver a typed notice to the session that sent `message_id`, when the notice comes from the host that message went to
    /// (`peer`); anything else is dropped (acknowledged, no effect).
    pub(super) fn route_notice(
        &self,
        message_id: &BoundedId,
        kind: NoticeKind,
        peer: Option<&HostId>,
    ) {
        // A remote client is attached: acknowledged and dropped, never delivered into a session. The sent id stays, so the
        // notice can still be consumed after detach.
        if crate::peer_inbox::driver::remote_attached() {
            return;
        }
        // Every kind is terminal for its message: the id is consumed, so a second notice for it (a replay, or a flood
        // of one known id) is unknown and dropped instead of filling the session's notice ring. The one exception is
        // `released` for a WATCHED message: the idle notice follows.
        let found = {
            let mut g = self.lock();
            let hit = g.sent.iter().find_map(|(sid, ring)| {
                let s = ring.iter().find(|s| {
                    s.id == message_id.as_str()
                        && s.target
                            .as_ref()
                            .is_none_or(|t| peer.is_some_and(|p| *p == HostId::of(t)))
                })?;
                Some((sid.clone(), s.target.clone(), s.watch, s.released_seen))
            });
            hit.and_then(|(sid, target, watch, released_seen)| {
                let keep = watch && kind == NoticeKind::Released;
                if keep {
                    // `released` is accepted at most once per id; the watch stays armed for the final kind.
                    if released_seen {
                        return None;
                    }
                    if let Some(s) = g
                        .sent
                        .get_mut(&sid)
                        .and_then(|ring| ring.iter_mut().find(|m| m.id == message_id.as_str()))
                    {
                        s.released_seen = true;
                    }
                } else {
                    if let Some(ring) = g.sent.get_mut(&sid) {
                        ring.retain(|m| m.id != message_id.as_str());
                    }
                    g.watches.remove(message_id.as_str());
                }
                Some((g.live.get(&sid).map(|e| e.handle.clone()), target))
            })
        };
        if let Some((Some(h), target)) = found {
            h.record_sent_notice_wake(
                message_id.as_str(),
                Some(kind),
                target.map_or_else(|| "(unknown)".to_owned(), |t| t.to_string()),
            );
        }
    }

    /// Stop offering a session. Its address is stale from now on, and stays stale if the id registers again.
    pub(crate) fn unregister(&self, session_id: &str) {
        let gone = {
            let mut g = self.lock();
            g.sent.remove(session_id);
            g.machine_sends.remove(session_id);
            g.watches_of_session_removed(session_id);
            g.live.remove(session_id)
        };
        // Packet 11: a session that ends tells every sender still waiting on it `exited`.
        if let Some(e) = gone {
            e.handle.peer_gate().watches.end_all(NoticeKind::Exited);
        }
    }

    /// Rows `[page * 64, page * 64 + 64)` in session-id order, and whether more follow.
    pub(crate) fn list_page(&self, page: u32) -> (Vec<SessionRow>, bool) {
        self.list_offered(page, false)
    }

    fn list_offered(&self, page: u32, machine: bool) -> (Vec<SessionRow>, bool) {
        let g = self.lock();
        let start = (page as usize).saturating_mul(LIST_PAGE_ROWS);
        // Only opted-in sessions are rows; the page boundaries count those.
        let offered: Vec<SessionRow> = g
            .live
            .iter()
            .filter(|(_, e)| e.gate.is_opted_in() && (!machine || e.gate.machine_available()))
            .filter_map(|(id, e)| {
                let address = Address::new(self.host_id.as_str(), id, e.incarnation).ok()?;
                Some(SessionRow {
                    address,
                    name: e.name.clone(),
                    session_ref: e.session_ref.clone(),
                })
            })
            .collect();
        let more = offered.len() > start.saturating_add(LIST_PAGE_ROWS);
        (
            offered
                .into_iter()
                .skip(start)
                .take(LIST_PAGE_ROWS)
                .collect(),
            more,
        )
    }

    /// The handle for `to` when it names THIS host and the session's CURRENT incarnation; else `None`.
    fn handle_for(&self, to: &Address) -> Option<MessageDeliveryHandle> {
        if to.host_id() != self.host_id.as_str() {
            return None;
        }
        let g = self.lock();
        let e = g.live.get(to.session_id())?;
        // Not opted in answers exactly like an unknown session: nothing reveals that it exists.
        (e.incarnation == to.incarnation() && e.gate.is_opted_in()).then(|| e.handle.clone())
    }

    pub(crate) fn machine_origin_available(&self) -> bool {
        !self.machine_routes.routes().is_empty()
    }

    pub(crate) fn set_direct_machine_owner(&self, session: &str, auto_answer: Option<bool>) {
        if let Some(entry) = self.lock().live.get(session) {
            entry.gate.set_owner(auto_answer.map(|auto_answer| {
                crate::session::message_delivery::PeerOwner::new(0, 1, auto_answer)
            }));
        }
    }

    pub(crate) fn machine_display(
        &self,
        pair: fuigo_peer::host::PairRef,
        address: &Address,
    ) -> Option<fuigo_peer::host::RemoteDisplay> {
        let route = self.machine_routes.exact(pair, &HostId::of(address))?;
        Some(route.current(&route.origin)?.display)
    }

    pub(crate) fn machine_grant(
        &self,
        origin: &super::xpeer::VerifiedOrigin,
    ) -> Option<super::xpeer::MachineGrant> {
        self.machine_routes
            .exact(origin.pair, &origin.host)?
            .current(origin)
    }

    pub(crate) async fn serve_machine_outbound(
        &self,
        origin: &super::xpeer::VerifiedOrigin,
        op: fuigo_peer::Op,
    ) -> Option<fuigo_peer::Reply> {
        let route = self.machine_routes.exact(origin.pair, &origin.host)?;
        route.current(origin)?;
        route.direct_exchange(op).await
    }

    pub(crate) fn set_machine_owner(
        &self,
        session: &str,
        owner: Option<crate::session::message_delivery::PeerOwner>,
        board: crate::leader::drivers::OwnerBoard,
    ) {
        if let Some(entry) = self.lock().live.get(session) {
            if owner.is_some() {
                entry
                    .gate
                    .bind_owner(owner, Some((board, session.to_owned())));
            } else {
                entry.gate.set_machine_off();
            }
        }
    }

    pub(crate) fn detach_machine_owner(&self, client: u64) {
        for entry in self.lock().live.values() {
            entry.gate.detach_owner(client);
        }
    }

    pub(crate) fn invalidate_machine_routes(&self) {
        for route in self.machine_routes.routes() {
            route.invalidate();
        }
    }

    pub(crate) fn invalidate_machine_origin(&self, origin: &super::xpeer::VerifiedOrigin) {
        for route in self.machine_routes.routes() {
            if route.origin == *origin {
                route.invalidate();
            }
        }
    }

    pub(crate) fn bind_machine_exchange(
        &self,
        origin: &super::xpeer::VerifiedOrigin,
        exchange: Arc<dyn super::xpeer::Exchange>,
    ) {
        if let Some(route) = self.machine_routes.exact(origin.pair, &origin.host)
            && route.current(origin).is_some()
        {
            route.use_serving_connection(exchange);
        }
    }

    pub(crate) async fn machine_checked_inbound(
        &self,
        origin: &super::xpeer::VerifiedOrigin,
        grant: &super::xpeer::MachineGrant,
        op: fuigo_peer::Op,
    ) -> Option<fuigo_peer::Reply> {
        let route = self.machine_routes.exact(origin.pair, &origin.host)?;
        (route.current(origin)?.eq(grant)).then_some(())?;
        self.machine_inbound(origin, op).await
    }

    pub(crate) async fn machine_inbound(
        &self,
        origin: &super::xpeer::VerifiedOrigin,
        op: fuigo_peer::Op,
    ) -> Option<fuigo_peer::Reply> {
        let route = self.machine_routes.exact(origin.pair, &origin.host)?;
        route.current(origin)?;
        if let Some(reply) = super::xpeer::forward_inbound(self, origin, &op).await {
            return reply;
        }
        self.receive_machine(route, op).await
    }

    pub(super) fn machine_handle(&self, to: &Address) -> Option<MessageDeliveryHandle> {
        self.handle_for(to)
            .filter(|handle| handle.peer_gate().remote_eligible())
    }

    pub(super) async fn receive_machine(
        &self,
        route: Arc<super::xpeer::Route>,
        op: fuigo_peer::Op,
    ) -> Option<fuigo_peer::Reply> {
        use fuigo_peer::{Op, Reply};
        if super::driver::remote_attached()
            || !self
                .machine_routes
                .exact(route.origin.pair, &route.origin.host)
                .is_some_and(|current| Arc::ptr_eq(&route, &current))
            || !super::xpeer::machine_op(&op)
        {
            return None;
        }
        match op {
            Op::List { page } => {
                let _permit = self.machine_lists.try_acquire().ok()?;
                let _route_permit = route.listing.try_acquire().ok()?;
                let (rows, more) = self.list_offered(page, true);
                Some(Reply::List { rows, more })
            }
            Op::Send {
                to,
                mut envelope,
                watch: false,
            } => {
                let unavailable = rejected(RejectReason::Unavailable);
                if envelope.body.is_empty() {
                    return Some(Reply::Send {
                        outcome: unavailable,
                    });
                }
                let Some(handle) = self.machine_handle(&to) else {
                    return Some(Reply::Send {
                        outcome: unavailable,
                    });
                };
                let origin = super::xpeer::RemoteMessage::bind(route, &mut envelope)?;
                let outcome = match handle.deliver_machine_peer(envelope, origin).await {
                    PeerSubmit::Outcome(outcome) => outcome,
                    _ => unavailable,
                };
                Some(Reply::Send { outcome })
            }
            Op::Notice {
                message_id,
                kind: kind @ (NoticeKind::Released | NoticeKind::Refused | NoticeKind::Expired),
            } => {
                self.machine_notice(&route, &message_id, kind);
                Some(Reply::Notice {})
            }
            _ => None,
        }
    }

    pub(super) fn note_machine_sent(
        &self,
        session: &str,
        route: Arc<super::xpeer::Route>,
        wire_id: fuigo_peer::BoundedId,
        target: Address,
    ) -> bool {
        let now = crate::session::peer_admission::now_mono();
        let mut g = self.lock();
        if !g
            .live
            .get(session)
            .is_some_and(|entry| entry.gate.remote_eligible())
        {
            return false;
        }
        if g.machine_sends.values().flatten().any(|entry| {
            entry.deadline > now && entry.wire_id == wire_id && Arc::ptr_eq(&entry.route, &route)
        }) {
            return false;
        }
        let rows = g.machine_sends.entry(session.to_owned()).or_default();
        rows.retain(|entry| {
            entry.deadline > now && entry.route.current(&entry.route.origin).is_some()
        });
        if rows.len() >= SENT_IDS_PER_SESSION {
            return false;
        }
        rows.push_back(MachineSent {
            route,
            wire_id,
            target,
            deadline: now + fuigo_peer::limits::HOLD_EXPIRY_SECS + 10,
            held: false,
            notice: None,
        });
        true
    }

    pub(super) fn finish_machine_send(
        &self,
        session: &str,
        route: &Arc<super::xpeer::Route>,
        id: &fuigo_peer::BoundedId,
        outcome: &DeliveryOutcome,
    ) {
        let next = {
            let mut g = self.lock();
            let Some(rows) = g.machine_sends.get_mut(session) else {
                return;
            };
            let Some(index) = rows
                .iter()
                .position(|row| row.wire_id == *id && Arc::ptr_eq(&row.route, route))
            else {
                return;
            };
            let Some(grant) = route
                .current(&route.origin)
                .filter(|_| matches!(outcome, DeliveryOutcome::Held { .. }))
            else {
                rows.remove(index);
                return;
            };
            let entry = &mut rows[index];
            if let Some(notice) = entry.notice {
                rows.remove(index);
                g.live
                    .get(session)
                    .map(|entry| (entry.handle.clone(), notice, grant.display))
            } else {
                entry.held = true;
                None
            }
        };
        if let Some((handle, notice, display)) = next {
            handle.record_sent_notice_from(id.as_str(), notice, Some(display));
        }
    }

    fn machine_notice(
        &self,
        route: &Arc<super::xpeer::Route>,
        id: &fuigo_peer::BoundedId,
        notice: NoticeKind,
    ) {
        let now = crate::session::peer_admission::now_mono();
        let handle = {
            let mut g = self.lock();
            let mut session = None;
            for (id_owner, rows) in &mut g.machine_sends {
                rows.retain(|row| {
                    row.deadline > now && row.route.current(&row.route.origin).is_some()
                });
                if let Some(index) = rows.iter().position(|row| {
                    row.wire_id == *id
                        && Arc::ptr_eq(&row.route, route)
                        && HostId::of(&row.target) == route.origin.host
                }) {
                    let row = &mut rows[index];
                    if row.held {
                        rows.remove(index);
                        session = Some(id_owner.clone());
                    } else if row.notice.is_none() {
                        row.notice = Some(notice);
                    }
                    break;
                }
            }
            session.and_then(|session| g.live.get(&session).map(|entry| entry.handle.clone()))
        };
        if let Some(handle) = handle
            && let Some(grant) = route.current(&route.origin)
        {
            handle.record_sent_notice_from(id.as_str(), notice, Some(grant.display));
        }
    }
}

/// Where the messages on one connection come from. Every caller of [`ConnHost::new`] names one, so no path is left
/// unchecked by default.
#[derive(Debug, Clone)]
pub(crate) enum Origin {
    /// A send inside this process (the tool host's same-host path): no socket is involved, nothing to prove.
    InProcess,
    /// A client of this host's inbox socket. `peer_pid` is the connecting process as the kernel reports it (`None`: unknown).
    Socket {
        peer_pid: Option<u32>,
        /// This host's own socket locations: a claimed host's socket is looked up in them, never where a locator row
        /// says (a row is written by any same-user process).
        #[cfg(unix)]
        loc: super::dial::Locations,
    },
}

/// The host side of ONE connection. Remembers the host id the peer announced in its hello.
pub(crate) struct ConnHost {
    dir: Arc<PeerDirectory>,
    origin: Origin,
    peer: Mutex<Option<HostId>>,
}

impl ConnHost {
    pub(crate) fn new(dir: Arc<PeerDirectory>, origin: Origin) -> Self {
        Self {
            dir,
            origin,
            peer: Mutex::new(None),
        }
    }

    /// The envelope as admission may see it: a socket sender that is not proven to be the process running the inbox of
    /// the host it names keeps no mode and no operator (`unknown`, `none`), so it is held for the human, never refused
    /// for that alone. This narrows forgery, it does not close it: a process that listens on its own socket is proven
    /// as that host, and the mode it claims is still only a claim.
    async fn vet(&self, mut envelope: Envelope) -> Envelope {
        if !self.sender_proven(&envelope.from).await {
            envelope.from_mode = PeerMode::Unknown;
            envelope.from_operator = OperatorKind::None;
        }
        envelope
    }

    /// Proven: in process, or the kernel's pid of the connecting process equals the kernel's pid of the live listener on
    /// the claimed host's socket. The kernel captures both pids at connect and at listen.
    async fn sender_proven(&self, from: &Address) -> bool {
        let Origin::Socket { peer_pid, .. } = &self.origin else {
            return true;
        };
        let claimed = HostId::of(from);
        // Sends inside this process never use the socket: a socket client naming this host is not it.
        if claimed == self.dir.host_id {
            return false;
        }
        let Some(peer_pid) = *peer_pid else {
            return false;
        };
        self.listener_is(&claimed, peer_pid).await
    }

    /// Whether `pid` is the listener on `host`'s socket: at least one of the two directories this host can derive (home,
    /// then runtime) has a live listener, and EVERY live listener found has this pid. A second listener under the same
    /// host id in the other directory fails closed (held), so it cannot be proven as the window it shadows.
    #[cfg(unix)]
    async fn listener_is(&self, host: &HostId, pid: u32) -> bool {
        let Origin::Socket { loc, .. } = &self.origin else {
            return false;
        };
        let mut seen = false;
        for dir in [fuigo_peer::HostDir::Home, fuigo_peer::HostDir::Runtime] {
            if let Some(path) = loc.socket(host, dir)
                && let Some(listener) = super::dial::listener_pid(&path).await
            {
                if listener != pid {
                    return false;
                }
                seen = true;
            }
        }
        seen
    }

    #[cfg(windows)]
    async fn listener_is(&self, host: &HostId, pid: u32) -> bool {
        super::win_pipe::listener_pid(host).await == Some(pid)
    }

    #[cfg(not(any(unix, windows)))]
    async fn listener_is(&self, _host: &HostId, _pid: u32) -> bool {
        false
    }

    fn peer(&self) -> Option<HostId> {
        self.peer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// Removes a watch registered by a send that was dropped before it settled (a deadline, a closed connection).
struct UnsettledWatch {
    gate: Arc<crate::session::message_delivery::PeerGate>,
    id: String,
    armed: bool,
}

impl UnsettledWatch {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for UnsettledWatch {
    fn drop(&mut self) {
        if self.armed {
            self.gate.watches.forget(&self.id);
        }
    }
}

fn rejected(reason: RejectReason) -> DeliveryOutcome {
    DeliveryOutcome::Rejected { reason }
}

impl InboxHost for ConnHost {
    async fn list(&self, page: u32) -> (Vec<SessionRow>, bool) {
        self.dir.list_page(page)
    }

    async fn roster(&self, page: u32) -> Option<(Vec<RosterRow>, bool)> {
        self.dir.roster_page(page).await
    }

    async fn stop(&self, session_ref: BoundedId) -> Option<bool> {
        self.dir.stop_session(&session_ref).await
    }

    async fn send(&self, to: Address, envelope: Envelope) -> DeliveryOutcome {
        // F1 lane A: the host may run for the registry alone; nothing is delivered with peer messaging off.
        if !crate::session::peer_message::peer_messaging_enabled() {
            return rejected(RejectReason::Unavailable);
        }
        // Consistency check, NOT a security claim: any same-user process can announce any host id.
        if self.peer().as_ref() != Some(&HostId::of(&envelope.from)) {
            return rejected(RejectReason::Unavailable);
        }
        // Not ours, unknown session or an old incarnation: nothing is delivered.
        let Some(handle) = self.dir.handle_for(&to) else {
            return rejected(RejectReason::Unavailable);
        };
        let envelope = self.vet(envelope).await;
        // The one hand-in point. Delivery is a single unbounded-channel send inside this call; if this future is
        // dropped (deadline, closed connection) before the send it delivers nothing, after the send it has delivered
        // the whole message: there is no partial state.
        match handle.deliver_peer_message(envelope).await {
            PeerSubmit::Outcome(o) => o,
            PeerSubmit::Invalid => rejected(RejectReason::TooLarge),
            PeerSubmit::SessionClosed => rejected(RejectReason::Unavailable),
        }
    }

    async fn send_watched(&self, to: Address, envelope: Envelope, watch: bool) -> DeliveryOutcome {
        if !crate::session::peer_message::peer_messaging_enabled() {
            return rejected(RejectReason::Unavailable);
        }
        // The same consistency check and addressing as `send`; nothing is registered for a message that cannot be addressed.
        if self.peer().as_ref() != Some(&HostId::of(&envelope.from)) {
            return rejected(RejectReason::Unavailable);
        }
        let Some(handle) = self.dir.handle_for(&to) else {
            return rejected(RejectReason::Unavailable);
        };
        let out = self.dir.notice_out();
        let book = &handle.peer_gate().watches;
        let (id, from) = (envelope.message_id.clone(), envelope.from.clone());
        if !watch {
            // A plain record is registered before the send: a held message tells its sender when it is released, expires or is
            // refused (S9.3), and a delivered one lets an explicit refusal (the model's tool) reach the sender while its turn
            // runs. It is dropped silently when that turn ends.
            let Some(out) = out else {
                return self.send(to, envelope).await;
            };
            book.register_plain(&id, &from, &out);
            let guard = UnsettledWatch {
                gate: handle.peer_gate().clone(),
                id: id.clone(),
                armed: true,
            };
            let outcome = self.send(to, envelope).await;
            let held = matches!(outcome, DeliveryOutcome::Held { .. });
            let rejected_now = !matches!(
                outcome,
                DeliveryOutcome::Delivered {} | DeliveryOutcome::Held { .. }
            );
            book.settled(&id, &from, held, rejected_now, &out);
            guard.disarm();
            return outcome;
        }
        // A watch needs a way to send its notice, a free slot (per session: the sender's own oldest ends `unavailable`, else
        // `rate_limited`; per host: refused).
        let Some(out) = out else {
            return rejected(RejectReason::Unavailable);
        };
        if envelope.body.is_empty() {
            // Watch-only: the SAME gate as a message (ingress allowance, then the admission decision for this sender). Only an
            // admitted one registers a watch; a would-be hold is refused; nothing is inserted into the conversation.
            return match handle.probe_peer_watch(self.vet(envelope).await).await {
                PeerSubmit::Outcome(DeliveryOutcome::Delivered {}) => {
                    match book.watch_only(&id, &from, &out, &self.dir.watch_total) {
                        Ok(()) => DeliveryOutcome::Watching {},
                        Err(reason) => rejected(reason),
                    }
                }
                PeerSubmit::Outcome(o @ DeliveryOutcome::Rejected { .. }) => o,
                PeerSubmit::Outcome(_) => rejected(RejectReason::PolicyRefused),
                PeerSubmit::Invalid => rejected(RejectReason::TooLarge),
                PeerSubmit::SessionClosed => rejected(RejectReason::Unavailable),
            };
        }
        if let Err(reason) = book.register_watch(&id, &from, &out, &self.dir.watch_total) {
            return rejected(reason);
        }
        // From here until `settled` the record is unbound: if this future is dropped the guard removes it.
        let guard = UnsettledWatch {
            gate: handle.peer_gate().clone(),
            id: id.clone(),
            armed: true,
        };
        let outcome = self.send(to, envelope).await;
        let (held, rejected_now) = (
            matches!(outcome, DeliveryOutcome::Held { .. }),
            !matches!(
                outcome,
                DeliveryOutcome::Delivered {} | DeliveryOutcome::Held { .. }
            ),
        );
        book.settled(&id, &from, held, rejected_now, &out);
        guard.disarm();
        if matches!(outcome, DeliveryOutcome::Delivered {}) {
            DeliveryOutcome::Watching {}
        } else {
            outcome
        }
    }

    async fn notice(&self, message_id: BoundedId, kind: NoticeKind) {
        // Acknowledged and dropped with peer messaging off (the host may run for the registry alone).
        if !crate::session::peer_message::peer_messaging_enabled() {
            return;
        }
        self.dir
            .route_notice(&message_id, kind, self.peer().as_ref());
        let (sink, peer) = (self.dir.lock().notice_sink.clone(), self.peer());
        if let (Some(sink), Some(peer)) = (sink, peer) {
            sink(&peer, &message_id, kind);
        }
    }

    fn peer_hello(&self, host: &HostId) {
        *self
            .peer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(host.clone());
    }
}

/// `cwd` -> [`repo_of`], filled when a session becomes resident. Bounded: a process with more distinct folders than this
/// starts over, and a miss only means the row is not grouped until the background lookup lands.
/// A repository's grouping key and display label.
type Repo = (Option<String>, Option<String>);

static REPOS: std::sync::LazyLock<Mutex<HashMap<String, Repo>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
const MAX_REPOS: usize = 256;

fn repos() -> std::sync::MutexGuard<'static, HashMap<String, Repo>> {
    REPOS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A main session became resident in `cwd` (`MvpAgent::insert_resident`): look its repository up once, off the caller's
/// thread, for the registry rows. Nothing happens with the registry off, outside a runtime, or for a folder already
/// known or being looked up (an ungrouped placeholder holds its place, so a wedged folder costs one lookup).
pub(crate) fn note_session_cwd(cwd: &str) {
    if !super::host::dashboard_registry_enabled() {
        return;
    }
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    {
        let mut map = repos();
        if map.contains_key(cwd) {
            return;
        }
        if map.len() >= MAX_REPOS {
            map.clear();
        }
        map.insert(cwd.to_owned(), (None, None));
    }
    let cwd = cwd.to_owned();
    drop(rt.spawn_blocking(move || {
        let repo = repo_of(&cwd);
        repos().insert(cwd, repo);
    }));
}

fn cached_repo(cwd: &str) -> (Option<String>, Option<String>) {
    repos().get(cwd).cloned().unwrap_or((None, None))
}

/// The grouping key and label of the repository holding `cwd`: a 16-hex hash of its common git directory (worktrees of one
/// repository share it) and the main working tree's folder name. `(None, None)` outside a repository.
pub fn repo_of(cwd: &str) -> (Option<String>, Option<String>) {
    use sha2::Digest as _;
    let path: &std::path::Path = &fuigo_paths::path_from_key(cwd);
    let Ok(repo) = git2::Repository::discover(path) else {
        return (None, None);
    };
    let common = repo.commondir();
    let common = dunce::canonicalize(common).unwrap_or_else(|_| common.to_path_buf());
    let digest = sha2::Sha256::digest(common.to_string_lossy().as_bytes());
    let key: String = digest
        .iter()
        .take(ROSTER_REPO_KEY_LEN / 2)
        .map(|b| format!("{b:02x}"))
        .collect();
    let name = fuigo_workspace::session::git::main_worktree_root(&repo, path)
        .and_then(|root| root.file_name().map(|n| n.to_string_lossy().into_owned()));
    (Some(key), name)
}
