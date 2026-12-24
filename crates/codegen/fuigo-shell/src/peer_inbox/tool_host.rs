//! The session's `PeerHost` (packet 9): what `list_agents`, `send_message` and `/peers` talk to.
//!
//! [`SessionPeerHost`] is the production host (over 8e's process-global inbox); [`UnavailableHost`] answers for a subagent
//! or a double.

use std::sync::Arc;

use fuigo_peer::host::{
    HostFuture, PeerHost, PeerHostError, PeerInboxStatus, PeerPage, PeerRow, Relation, SelfInfo,
    SendRequest, display_escape, render_list,
};
use fuigo_peer::{Address, DeliveryOutcome, Envelope};

/// The typed reason shown while a remote client is attached to this leader (S4.1).
pub(crate) const REMOTE_ATTACHED: &str =
    "peer messaging is unavailable: a remote client is connected to this Fuigo";

/// The typed reason shown while no inbox is started.
pub(crate) const NOT_STARTED: &str = "the peer inbox has not been started in this process";

pub(crate) struct UnavailableHost {
    reason: String,
}

impl UnavailableHost {
    pub(crate) fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl PeerHost for UnavailableHost {
    fn status(&self) -> PeerInboxStatus {
        PeerInboxStatus::Unavailable(self.reason.clone())
    }
    fn this_session(&self) -> Option<SelfInfo> {
        None
    }
    fn list(&self, _page: u32) -> HostFuture<'_, Result<PeerPage, PeerHostError>> {
        Box::pin(async move { Err(PeerHostError::Unavailable(self.reason.clone())) })
    }
    fn send(
        &self,
        _request: SendRequest,
    ) -> HostFuture<'_, Result<DeliveryOutcome, PeerHostError>> {
        Box::pin(async move { Err(PeerHostError::Unavailable(self.reason.clone())) })
    }
}

/// Longest the whole of other-host listing may take, and the longest one remote host or one remote send may take.
const REMOTE_LIST_TOTAL: std::time::Duration = std::time::Duration::from_secs(3);
const REMOTE_ONE: std::time::Duration = std::time::Duration::from_secs(1);
const REMOTE_SEND: std::time::Duration = std::time::Duration::from_secs(5);
/// Other hosts listed per call.
const MAX_REMOTE_HOSTS: usize = 8;

/// The production `PeerHost` of one main session: the process-global inbox ([`super::host::global`]) plus what only this
/// session knows (its denial ring and its live mode). Subagents get [`UnavailableHost`] instead.
pub(crate) struct SessionPeerHost {
    session_id: String,
    denials: fuigo_workspace::permission::DenialLog,
    mode: Arc<dyn Fn() -> fuigo_peer::PeerMode + Send + Sync>,
    /// S5.6: `(conversation id, received hop)` of the peer message in the running turn; `None` in a human-started turn.
    turn_conv: Arc<dyn Fn() -> Option<(String, u32)> + Send + Sync>,
    /// The session's real operator kind (Human / Auto / None), as packet 4 keeps it for this session.
    operator: Arc<dyn Fn() -> fuigo_peer::OperatorKind + Send + Sync>,
    seq: std::sync::atomic::AtomicU64,
}

impl SessionPeerHost {
    pub(crate) fn new(
        session_id: String,
        denials: fuigo_workspace::permission::DenialLog,
        mode: Arc<dyn Fn() -> fuigo_peer::PeerMode + Send + Sync>,
        turn_conv: Arc<dyn Fn() -> Option<(String, u32)> + Send + Sync>,
        operator: Arc<dyn Fn() -> fuigo_peer::OperatorKind + Send + Sync>,
    ) -> Self {
        Self {
            session_id,
            denials,
            mode,
            turn_conv,
            operator,
            seq: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

impl SessionPeerHost {
    /// The one construction of an outgoing envelope for this session: the host fills sender, mode, the denial stamp and, from the
    /// session's own turn state, the conversation and hop (S5.6): a send from a peer-started turn continues that conversation one
    /// hop further; from a human-started turn it starts a new one at hop 0. Never from the tool input.
    pub(crate) fn build_envelope(
        &self,
        from: Address,
        from_name: String,
        from_ref: String,
        message_id: String,
        seq: u64,
        body: String,
    ) -> Envelope {
        use crate::session::peer_message::{OutgoingParts, build_outgoing_envelope};
        let (conversation_id, hop) = match (self.turn_conv)() {
            Some((conversation, received)) => (
                conversation,
                fuigo_peer::next_hop(fuigo_peer::TurnOrigin::Peer, received),
            ),
            None => (
                message_id.clone(),
                fuigo_peer::next_hop(fuigo_peer::TurnOrigin::Human, 0),
            ),
        };
        let parts = OutgoingParts {
            message_id,
            seq,
            from,
            from_name,
            from_auto_title: None,
            from_ref,
            from_mode: (self.mode)(),
            // The session's real operator kind: the receiver's admission compares (mode, operator).
            from_operator: (self.operator)(),
            conversation_id,
            hop,
            body,
        };
        build_outgoing_envelope(
            parts,
            &self.denials,
            fuigo_workspace::permission::mono_secs(),
        )
    }
}

/// This session's address, name and ref from the directory's listing (the directory keeps its map private).
fn self_info(inbox: &super::PeerInbox, session_id: &str) -> Option<(Address, String, String)> {
    for page in 0..4u32 {
        let (rows, more) = inbox.directory().list_page(page);
        if let Some(r) = rows
            .into_iter()
            .find(|r| r.address.session_id() == session_id)
        {
            return Some((r.address, r.name, r.session_ref));
        }
        if !more {
            break;
        }
    }
    None
}

/// A same-host target takes the same path a message from another host takes: the connection host's `send`, which hands the
/// envelope to the session's delivery handle (`deliver_peer_message`) and nothing else.
#[cfg(any(unix, windows))]
async fn deliver_local(
    inbox: &super::PeerInbox,
    to: Address,
    envelope: Envelope,
    watch: bool,
) -> DeliveryOutcome {
    use super::conn::InboxHost;
    let host = super::directory::ConnHost::new(
        inbox.directory().clone(),
        super::directory::Origin::InProcess,
    );
    host.peer_hello(inbox.host_id());
    host.send_watched(to, envelope, watch).await
}

#[cfg(not(any(unix, windows)))]
async fn deliver_local(
    _inbox: &super::PeerInbox,
    _to: Address,
    _envelope: Envelope,
    _watch: bool,
) -> DeliveryOutcome {
    DeliveryOutcome::Rejected {
        reason: fuigo_peer::RejectReason::Unavailable,
    }
}

fn status_of(s: super::host::PeerInboxStatus) -> PeerInboxStatus {
    use super::host::PeerInboxStatus as S;
    match s {
        S::Available { .. } => PeerInboxStatus::Ready,
        S::NotStarted => PeerInboxStatus::Unavailable(NOT_STARTED.to_owned()),
        S::Unavailable { reason } => {
            PeerInboxStatus::Unavailable(super::host::reason_message(reason))
        }
    }
}

/// Other hosts' rows from the locator (display data only), minus ours.
#[cfg(unix)]
async fn other_hosts(inbox: &super::PeerInbox, cap: usize) -> Vec<fuigo_peer::HostRow> {
    let dir = inbox.peers_dir().clone();
    let bytes = tokio::task::spawn_blocking(move || {
        super::locator::read_locator(&dir, super::reap::LOCATOR_NAME)
    })
    .await
    .ok()
    .and_then(Result::ok)
    .flatten();
    let mut rows = super::reap::decode_rows(bytes.as_deref());
    rows.retain(|r| &r.host_id != inbox.host_id());
    rows.truncate(cap);
    rows
}

#[cfg(windows)]
async fn other_hosts(inbox: &super::PeerInbox, cap: usize) -> Vec<fuigo_peer::HostRow> {
    inbox.other_hosts(cap).await
}

/// One operation against the host a row names: the socket dial on unix, the pipe dial on Windows. A failure is `Err(())`
/// (the callers treat every failure alike: skip the host, or report `unavailable`).
#[cfg(unix)]
async fn dial_row(
    inbox: &super::PeerInbox,
    row: &fuigo_peer::HostRow,
    op: fuigo_peer::Op,
) -> Result<fuigo_peer::Reply, ()> {
    super::dial::dial(
        inbox.locations(),
        inbox.host_id(),
        &row.host_id,
        row.dir,
        op,
    )
    .await
    .map_err(|_| ())
}

#[cfg(windows)]
async fn dial_row(
    inbox: &super::PeerInbox,
    row: &fuigo_peer::HostRow,
    op: fuigo_peer::Op,
) -> Result<fuigo_peer::Reply, ()> {
    inbox.dial(&row.host_id, op).await.map_err(|_| ())
}

#[cfg(any(unix, windows))]
async fn remote_rows(inbox: &super::PeerInbox) -> Vec<PeerRow> {
    use fuigo_peer::{Op, Reply};
    let hosts = other_hosts(inbox, MAX_REMOTE_HOSTS).await;
    let mut out: Vec<PeerRow> = Vec::new();
    // Bounded in total: on the deadline whatever was gathered stays and the rest is skipped.
    let _ = tokio::time::timeout(REMOTE_LIST_TOTAL, async {
        for h in hosts {
            let one = dial_row(inbox, &h, Op::List { page: 0 });
            // An unreachable or slow host is skipped, never an error for the whole list.
            if let Ok(Ok(Reply::List { rows, .. })) = tokio::time::timeout(REMOTE_ONE, one).await {
                out.extend(rows.into_iter().map(|r| PeerRow {
                    address: r.address,
                    name: r.name,
                    session_ref: r.session_ref,
                    relation: Relation::Peer,
                    remote: None,
                }));
            }
        }
    })
    .await;
    out
}

#[cfg(not(any(unix, windows)))]
async fn remote_rows(_inbox: &super::PeerInbox) -> Vec<PeerRow> {
    Vec::new()
}

#[cfg(any(unix, windows))]
async fn remote_send(
    inbox: &super::PeerInbox,
    to: Address,
    envelope: Envelope,
    watch: bool,
) -> DeliveryOutcome {
    use fuigo_peer::{HostId, Op, RejectReason, Reply};
    let unavailable = DeliveryOutcome::Rejected {
        reason: RejectReason::Unavailable,
    };
    let target = HostId::of(&to);
    let Some(row) = other_hosts(inbox, MAX_REMOTE_HOSTS)
        .await
        .into_iter()
        .find(|r| r.host_id == target)
    else {
        return unavailable;
    };
    let call = dial_row(
        inbox,
        &row,
        Op::Send {
            to,
            envelope,
            watch,
        },
    );
    match tokio::time::timeout(REMOTE_SEND, call).await {
        Ok(Ok(Reply::Send { outcome })) => outcome,
        _ => unavailable,
    }
}

#[cfg(not(any(unix, windows)))]
async fn remote_send(
    _inbox: &super::PeerInbox,
    _to: Address,
    _envelope: Envelope,
    _watch: bool,
) -> DeliveryOutcome {
    DeliveryOutcome::Rejected {
        reason: fuigo_peer::RejectReason::Unavailable,
    }
}

/// The local page followed by the other hosts' rows, in all at most `MAX_LIST_ROWS`.
pub(crate) fn merge_rows(mut local: Vec<PeerRow>, remote: Vec<PeerRow>) -> Vec<PeerRow> {
    local.extend(remote);
    local.truncate(fuigo_peer::limits::MAX_LIST_ROWS);
    local
}

impl PeerHost for SessionPeerHost {
    fn status(&self) -> PeerInboxStatus {
        status_of(super::host::peer_inbox_status())
    }

    fn this_session(&self) -> Option<SelfInfo> {
        let inbox = super::host::global().inbox()?;
        let (address, name, session_ref) = self_info(&inbox, &self.session_id)?;
        Some(SelfInfo {
            address,
            name,
            session_ref,
            is_subagent: false,
        })
    }

    fn list(&self, page: u32) -> HostFuture<'_, Result<PeerPage, PeerHostError>> {
        Box::pin(async move {
            if super::driver::remote_attached() {
                return Err(PeerHostError::Unavailable(REMOTE_ATTACHED.to_owned()));
            }
            let inbox = super::host::global()
                .inbox()
                .ok_or_else(|| PeerHostError::Unavailable(NOT_STARTED.to_owned()))?;
            let me = self_info(&inbox, &self.session_id).map(|(a, _, _)| a);
            let (rows, more) = inbox.directory().list_page(page);
            let mut out: Vec<PeerRow> = rows
                .into_iter()
                .filter(|r| Some(&r.address) != me.as_ref())
                .map(|r| PeerRow {
                    address: r.address,
                    name: r.name,
                    session_ref: r.session_ref,
                    relation: Relation::SameHost,
                    remote: None,
                })
                .collect();
            if page == 0 {
                out = merge_rows(out, remote_rows(&inbox).await);
            }
            Ok(PeerPage {
                rows: out,
                more,
                partial: false,
            })
        })
    }

    fn list_agents(&self, page: u32) -> HostFuture<'_, Result<PeerPage, PeerHostError>> {
        Box::pin(async move {
            use fuigo_peer::limits::{LIST_PAGE_ROWS, MAX_LIST_HOSTS, MAX_LIST_ROWS};
            let Some(inbox) = super::host::global().inbox() else {
                return self.list(page).await;
            };
            let dir = inbox.directory();
            let mut routes = dir.machine_routes.routes();
            if routes.is_empty()
                || self
                    .this_session()
                    .is_none_or(|me| dir.machine_handle(&me.address).is_none())
            {
                return self.list(page).await;
            }
            routes.sort_by(|a, b| {
                (&a.origin.pair, a.origin.host.as_str())
                    .cmp(&(&b.origin.pair, b.origin.host.as_str()))
            });
            let mut partial = routes.len() > MAX_LIST_HOSTS;
            routes.truncate(MAX_LIST_HOSTS);
            let deadline = tokio::time::Instant::now() + REMOTE_LIST_TOTAL;
            let mut rows = Vec::new();
            for local_page in 0..fuigo_peer::wire::MAX_LIST_PAGES {
                let Ok(local) = tokio::time::timeout_at(deadline, self.list(local_page)).await
                else {
                    partial = true;
                    break;
                };
                let local = local?;
                rows.extend(local.rows);
                if !local.more {
                    break;
                }
            }
            use futures_util::{StreamExt, stream};
            let mut results = stream::iter(routes.into_iter().map(|route| async move {
                tokio::time::timeout(REMOTE_ONE, machine_rows(dir, route))
                    .await
                    .ok()
                    .flatten()
            }))
            .buffered(8);
            let complete = tokio::time::timeout_at(deadline, async {
                while let Some(result) = results.next().await {
                    match result {
                        Some((mut found, truncated)) => {
                            rows.append(&mut found);
                            partial |= truncated;
                        }
                        None => partial = true,
                    }
                    if rows.len() > MAX_LIST_ROWS {
                        partial = true;
                        break;
                    }
                }
            })
            .await
            .is_ok();
            rows.truncate(MAX_LIST_ROWS);
            let offset = page as usize * LIST_PAGE_ROWS;
            let more = rows.len() > offset + LIST_PAGE_ROWS;
            Ok(PeerPage {
                rows: rows.into_iter().skip(offset).take(LIST_PAGE_ROWS).collect(),
                more,
                partial: partial || !complete,
            })
        })
    }

    fn send(&self, request: SendRequest) -> HostFuture<'_, Result<DeliveryOutcome, PeerHostError>> {
        Box::pin(async move {
            // S4.1: a remote party must not use a session of this leader to message peers.
            if super::driver::remote_attached() {
                return Err(PeerHostError::Unavailable(REMOTE_ATTACHED.to_owned()));
            }
            let inbox = super::host::global()
                .inbox()
                .ok_or_else(|| PeerHostError::Unavailable(NOT_STARTED.to_owned()))?;
            let (from, from_name, from_ref) =
                self_info(&inbox, &self.session_id).ok_or_else(|| {
                    PeerHostError::Unavailable("this session has no address yet".to_owned())
                })?;
            if request.pair.is_none() && request.to == from {
                return Ok(DeliveryOutcome::Rejected {
                    reason: fuigo_peer::RejectReason::Unavailable,
                });
            }
            let message_id = uuid::Uuid::new_v4().simple().to_string();
            let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            let envelope = self.build_envelope(
                from,
                from_name,
                from_ref,
                message_id.clone(),
                seq,
                request.message,
            );
            if envelope.validate().is_err() {
                return Err(PeerHostError::Failed);
            }
            if let Some(pair) = request.pair {
                return send_machine(
                    inbox.directory(),
                    &self.session_id,
                    pair,
                    request.to,
                    envelope,
                    request.watch,
                )
                .await;
            }
            // Recorded before the send, so a notice that races the reply still finds this session (and, with a watch, the watch).
            let watch = request.watch;
            inbox
                .directory()
                .note_sent_to(&self.session_id, &message_id, &request.to, watch);
            let outcome = if request.to.host_id() == inbox.host_id().as_str() {
                deliver_local(&inbox, request.to, envelope, watch).await
            } else {
                remote_send(&inbox, request.to, envelope, watch).await
            };
            // A watch is outstanding only when the receiver armed it (`watching`) or holds the message (it arms at release).
            if watch
                && !matches!(
                    outcome,
                    DeliveryOutcome::Watching {} | DeliveryOutcome::Held { .. }
                )
            {
                inbox.directory().forget_watch(&message_id);
            }
            Ok(outcome)
        })
    }
}

pub(super) async fn machine_rows(
    dir: &super::directory::PeerDirectory,
    route: Arc<super::xpeer::Route>,
) -> Option<(Vec<PeerRow>, bool)> {
    use crate::agent::roster::RosterOrigin;
    use fuigo_peer::{HostId, Op, Reply};

    if !dir
        .machine_routes
        .exact(route.origin.pair, &route.origin.host)
        .is_some_and(|current| Arc::ptr_eq(&route, &current))
    {
        return None;
    }
    let display = route.current(&route.origin)?.display;
    let origin = RosterOrigin::Remote {
        host: display.heading(),
    };
    let mut found = Vec::new();
    let mut truncated = true;
    for page in 0..fuigo_peer::wire::MAX_LIST_PAGES {
        let reply = route.exchange(Op::List { page }).await?;
        reply.validate().ok()?;
        let Reply::List { rows, more } = reply else {
            return None;
        };
        for row in rows {
            if HostId::of(&row.address) != route.origin.host {
                return None;
            }
            found.push((origin.clone(), row));
        }
        if !more {
            truncated = false;
            break;
        }
    }
    found.sort_by_key(|(_, row)| row.address.to_string());
    if found.windows(2).any(|adjacent| {
        adjacent[0].1.address == adjacent[1].1.address && adjacent[0].1 != adjacent[1].1
    }) {
        return None;
    }
    found.dedup_by(|a, b| a.1.address == b.1.address);
    route.current(&route.origin)?;
    let rows = found
        .into_iter()
        .filter_map(|(origin, row)| {
            let RosterOrigin::Remote { .. } = origin else {
                return None;
            };
            Some(PeerRow {
                address: row.address,
                name: row.name,
                session_ref: row.session_ref,
                relation: Relation::Peer,
                remote: Some(display.clone()),
            })
        })
        .collect();
    Some((rows, truncated))
}

pub(super) async fn send_machine(
    dir: &super::directory::PeerDirectory,
    session: &str,
    pair: fuigo_peer::host::PairRef,
    to: Address,
    envelope: Envelope,
    watch: bool,
) -> Result<DeliveryOutcome, PeerHostError> {
    use fuigo_peer::{BoundedId, HostId, Op, RejectReason, Reply};
    let unavailable = Ok(DeliveryOutcome::Rejected {
        reason: RejectReason::Unavailable,
    });
    if watch || envelope.body.is_empty() || dir.machine_handle(&envelope.from).is_none() {
        return unavailable;
    }
    let Some(route) = dir.machine_routes.exact(pair, &HostId::of(&to)) else {
        return unavailable;
    };
    if !matches!(
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            super::xpeer::exact_target(&route, &to)
        )
        .await,
        Ok(true)
    ) {
        return unavailable;
    }
    let Ok(id) = BoundedId::new(&envelope.message_id) else {
        return unavailable;
    };
    // R-460 (3): the pin reread now, so a local revoke blocks this very send (no await from here to the Send).
    if route.rechecked(&route.origin).is_none() {
        return unavailable;
    }
    if !dir.note_machine_sent(session, Arc::clone(&route), id.clone(), to.clone()) {
        return unavailable;
    }
    let (outcome, reason) = match tokio::time::timeout(
        REMOTE_SEND,
        route.exchange(Op::Send {
            to,
            envelope,
            watch: false,
        }),
    )
    .await
    {
        Ok(Some(Reply::Send { outcome }))
            if route.current(&route.origin).is_some()
                && !matches!(outcome, DeliveryOutcome::Watching {}) =>
        {
            (outcome, None)
        }
        // R-457 (1): a definite refusal with its (locally fixed) reason, e.g. the update guidance; never "may have
        // been delivered".
        Ok(Some(Reply::Unavailable { reason })) => (
            DeliveryOutcome::Rejected {
                reason: RejectReason::Unavailable,
            },
            Some(reason),
        ),
        _ => (DeliveryOutcome::Unknown {}, None),
    };
    dir.finish_machine_send(session, &route, &id, &outcome);
    match reason {
        Some(reason) => Err(PeerHostError::Unavailable(reason.as_str().to_owned())),
        None => Ok(outcome),
    }
}

/// `/peers list` and `/peers status` (human). Same data as the tools, escaped the same way.
pub(crate) async fn peers_command(args: &str, host: &dyn PeerHost) -> String {
    match (args, host.status()) {
        ("status", PeerInboxStatus::Ready) => "Peer inbox: ready.".to_owned(),
        ("status", PeerInboxStatus::Unavailable(r)) => {
            format!("Peer inbox: unavailable ({}).", display_escape(&r, 200))
        }
        ("list", PeerInboxStatus::Unavailable(r)) => {
            format!("Peer messaging is unavailable: {}", display_escape(&r, 200))
        }
        ("list", PeerInboxStatus::Ready) => {
            let Some(me) = host.this_session() else {
                return "Peer messaging is unavailable: this session has no address yet".to_owned();
            };
            match host.list_agents(0).await {
                Ok(page) => render_list(&me, 0, &page),
                Err(PeerHostError::Unavailable(r)) => {
                    format!("Peer messaging is unavailable: {}", display_escape(&r, 200))
                }
                Err(PeerHostError::Failed) => "The session list could not be read.".to_owned(),
            }
        }
        _ => "Usage: /peers list | status | clear-influence".to_owned(),
    }
}

// ---- F1 lane A: the dashboard's side of the registry ----------------------------------------------------------------------
//
// Read by the dashboard UI only, never by a model tool (`fuigo-peer/src/tools.rs` pins the tool set). Rows are display claims
// of a same-user process: every one is validated (caps, no control or bidi characters) on decode, and a stop goes only to the
// host that served the row.

/// What one other host answered a dashboard.
#[derive(Debug, Clone, PartialEq)]
pub enum HostRoster {
    /// A host with the registry: its rows, every page up to the list cap.
    Rows(Vec<fuigo_peer::RosterRow>),
    /// An older (1.0.50) host that answers only `list`: names only, and no stop.
    Legacy(Vec<fuigo_peer::SessionRow>),
}

/// One host's answer, for paging and the `list` fallback. `None`: unreachable, or the registry is off there (hidden).
#[cfg(any(unix, windows))]
async fn host_roster(inbox: &super::PeerInbox, row: &fuigo_peer::HostRow) -> Option<HostRoster> {
    use fuigo_peer::{Op, Reply};
    let mut rows = Vec::new();
    for page in 0..fuigo_peer::wire::MAX_LIST_PAGES {
        match tokio::time::timeout(REMOTE_ONE, dial_row(inbox, row, Op::Roster { page })).await {
            Ok(Ok(Reply::Roster {
                rows: mut got,
                more,
            })) => {
                // A host speaks only for its own sessions: a row naming another host is dropped, so a Stop built from a
                // row can never be aimed elsewhere.
                got.retain(|r| r.address.host_id() == row.host_id.as_str());
                rows.extend(got);
                if !more {
                    break;
                }
            }
            // A host with the registry off answers `unavailable`: it asked to be hidden, so no `list` fallback.
            Ok(Ok(_)) if page == 0 => return None,
            // A 1.0.50 host cannot decode `roster` and closes: ask again with `list` on a fresh connection.
            Ok(Err(())) if page == 0 => {
                let legacy =
                    tokio::time::timeout(REMOTE_ONE, dial_row(inbox, row, Op::List { page: 0 }))
                        .await;
                return match legacy {
                    Ok(Ok(Reply::List { rows, .. })) => Some(HostRoster::Legacy(rows)),
                    _ => None,
                };
            }
            Err(_) if page == 0 => return None,
            // A later page failed: keep what arrived.
            _ => break,
        }
    }
    Some(HostRoster::Rows(rows))
}

/// Why this process cannot dial other hosts: its own peer inbox is not running.
#[cfg(any(unix, windows))]
fn registry_not_running() -> String {
    if !super::host::host_runs() {
        return "the dashboard registry and peer messaging are both off".to_owned();
    }
    match status_of(super::host::global().status()) {
        PeerInboxStatus::Unavailable(reason) => reason,
        PeerInboxStatus::Ready => NOT_STARTED.to_owned(),
    }
}

/// Every other running Fuigo of this user (from the locator, at most 64) with what it answered. A host that answered
/// nothing is left out. Bounded in total. `Err(reason)` when this process's own peer inbox is not running.
#[cfg(any(unix, windows))]
pub async fn registry_rosters() -> Result<Vec<(fuigo_peer::HostId, HostRoster)>, String> {
    let Some(inbox) = super::host::global().inbox() else {
        return Err(registry_not_running());
    };
    let hosts = other_hosts(&inbox, fuigo_peer::limits::MAX_LIST_HOSTS).await;
    // Hosts are asked side by side; each is bounded, so one slow host costs only its own rows.
    let asks = hosts.iter().map(|h| async {
        let roster = tokio::time::timeout(REMOTE_LIST_TOTAL, host_roster(&inbox, h)).await;
        roster.ok().flatten().map(|r| (h.host_id.clone(), r))
    });
    Ok(futures::future::join_all(asks)
        .await
        .into_iter()
        .flatten()
        .collect())
}

/// Ask `host` to stop `session_ref`'s turn (the Esc path). True only when that host answered that it did.
#[cfg(any(unix, windows))]
pub async fn registry_stop(host: &fuigo_peer::HostId, session_ref: &str) -> Result<bool, String> {
    let Some(inbox) = super::host::global().inbox() else {
        return Err(registry_not_running());
    };
    let Ok(session_ref) = fuigo_peer::BoundedId::new(session_ref) else {
        return Ok(false);
    };
    let Some(row) = other_hosts(&inbox, fuigo_peer::limits::MAX_LIST_HOSTS)
        .await
        .into_iter()
        .find(|r| &r.host_id == host)
    else {
        return Ok(false);
    };
    let op = fuigo_peer::Op::Stop { session_ref };
    Ok(matches!(
        tokio::time::timeout(REMOTE_ONE, dial_row(&inbox, &row, op)).await,
        Ok(Ok(fuigo_peer::Reply::Stop { stopped: true }))
    ))
}

#[cfg(not(any(unix, windows)))]
pub async fn registry_rosters() -> Result<Vec<(fuigo_peer::HostId, HostRoster)>, String> {
    Err("peer messaging is not supported on this platform".to_owned())
}

#[cfg(not(any(unix, windows)))]
pub async fn registry_stop(_host: &fuigo_peer::HostId, _session_ref: &str) -> Result<bool, String> {
    Err("peer messaging is not supported on this platform".to_owned())
}
