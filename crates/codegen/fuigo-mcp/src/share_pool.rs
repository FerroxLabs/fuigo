use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use fuigo_tty_utils::ProcessScope;
use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

use crate::servers::{
    CallDelivery, DeferredStartCheck, McpClient, McpClientEvent, STDIO_SHUTDOWN_GRACE,
    start_pooled_stdio,
};
use crate::share_types::{
    MembershipId, Prepared, SessionIncarnation, ShareChange, ShareError, ShareKey, ShareStatus,
    ShareView, SourceRevision,
};

pub struct ShareHost(SharePool);

#[derive(Clone)]
pub struct SharePool(Arc<Pool>);

#[cfg(test)]
type TestStart = fn(oneshot::Sender<bool>) -> Result<Arc<McpClient>, ShareError>;

struct Pool {
    runtime: Handle,
    salt: [u8; 32],
    map: Mutex<Entries>,
    wake: Notify,
    closing: CancellationToken,
    #[cfg(test)]
    test_start: Option<TestStart>,
}

#[derive(Default)]
struct Entries {
    next_id: u64,
    sources: HashMap<ShareKey, Arc<Generation>>,
    prepared: u64,
    pending: Vec<(ShareKey, SourceRevision, u64, Weak<AtomicBool>)>,
    failures: HashMap<ShareKey, Backoff>,
    /// Per source: the current revision, the key that made it current, and every key seen before it.
    revisions: HashMap<ShareKey, (SourceRevision, ShareKey, Vec<ShareKey>)>,
}

struct Backoff {
    revision: SourceRevision,
    attempts: usize,
    retry: Option<Instant>,
}

const RETRY_BACKOFF_SECS: [u64; 3] = [1, 4, 16];
const RETRY_COOLDOWN: Duration = Duration::from_secs(60);

impl Entries {
    // Only preparations made before the retirement was first seen. A session that prepares
    // again after its call failed on a crash keeps that fresh preparation.
    fn invalidate(&mut self, source: ShareKey, through: SourceRevision, before: u64) {
        self.pending.retain(|(s, revision, seq, valid)| {
            let Some(valid) = valid.upgrade() else {
                return false;
            };
            if *s == source && *revision <= through && *seq <= before {
                valid.store(false, Relaxed);
                return false;
            }
            true
        });
    }
}

// Transitions and admission serialize on Pool::map. Shared references keep the
// exact generation alive for late guards, even after it has left the map.
struct Generation {
    id: u64,
    source: ShareKey,
    key: ShareKey,
    revision: SourceRevision,
    scope: ProcessScope,
    changes: watch::Sender<ShareChange>,
    publishing: AtomicBool,
    approved: AtomicBool,
    tools: AtomicU64,
    resources: AtomicU64,
    members: AtomicUsize,
    calls: AtomicUsize,
    client: OnceLock<Arc<McpClient>>,
    retiring: OnceLock<Instant>,
    cutoff: OnceLock<u64>,
    error: OnceLock<ShareError>,
    broken: CancellationToken,
    ended: CancellationToken,
    restart: bool,
}

impl Generation {
    fn change(&self) -> ShareChange {
        let status = if self.ended.is_cancelled() {
            ShareStatus::Closed
        } else if self.retiring.get().is_some() || self.broken.is_cancelled() {
            ShareStatus::Draining
        } else if self.client.get().is_some() {
            ShareStatus::Ready
        } else {
            ShareStatus::Starting
        };
        ShareChange {
            status,
            generation: self.id,
            tools_revision: self.tools.load(Relaxed),
            resources_revision: self.resources.load(Relaxed),
        }
    }

    fn retire(&self, map: &mut Entries) {
        if self
            .retiring
            .set(Instant::now() + STDIO_SHUTDOWN_GRACE)
            .is_ok()
        {
            let before = *self.cutoff.get_or_init(|| map.prepared);
            map.invalidate(self.source, self.revision, before);
        }
    }

    fn same(change: &ShareChange, view: &ShareChange) -> bool {
        change.generation == view.generation && change.status == view.status
    }

    // A receiver may be holding a watch borrow on the very thread that retired us.
    fn publish(self: &Arc<Self>, runtime: &Handle) {
        if self
            .publishing
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        let generation = self.clone();
        runtime.spawn_blocking(move || {
            generation.changes.send_if_modified(|previous| {
                generation
                    .publishing
                    .swap(false, std::sync::atomic::Ordering::AcqRel);
                let latest = generation.change();
                let changed = latest != *previous;
                *previous = latest;
                changed
            });
        });
    }
}

pub struct Reservation {
    lease: Lease,
    deadline: Instant,
    check: DeferredStartCheck,
    name: String,
    denylist: u64,
}

pub struct Lease(Arc<Member>);

struct Member {
    pool: SharePool,
    generation: Arc<Generation>,
    id: MembershipId,
    revoked: CancellationToken,
    detached: AtomicBool,
    endpoint: mpsc::Sender<()>,
}

impl Member {
    fn is_revoked(&self) -> bool {
        self.revoked.is_cancelled()
            || self.endpoint.is_closed()
            || self.pool.0.closing.is_cancelled()
    }

    fn live(&self) -> bool {
        !self.is_revoked()
            && !self.detached.load(Relaxed)
            && !self.generation.ended.is_cancelled()
            && !self.generation.broken.is_cancelled()
    }

    fn remove(&self, revoke: bool) {
        let pool = &self.pool.0;
        let mut map = pool.map.lock();
        if self.detached.swap(true, Relaxed) {
            return;
        }
        if revoke {
            self.revoked.cancel();
        }
        let g = &self.generation;
        if g.members.fetch_sub(1, Relaxed) == 1 {
            if g.approved.load(Relaxed) {
                g.retire(&mut map);
            } else {
                let _ = g.retiring.set(Instant::now());
            }
        }
        drop(map);
        pool.wake.notify_waiters();
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.0.remove(true);
    }
}

pub struct ShareCall(Arc<Member>, CallDelivery);

impl ShareCall {
    pub(crate) fn delivery(&self) -> &CallDelivery {
        &self.1
    }

    pub fn lost_call_message(&self) -> &'static str {
        self.1.lost_message()
    }

    pub async fn cancelled(&self) {
        tokio::select! {
            _ = self.0.revoked.cancelled() => (),
            _ = self.0.pool.0.closing.cancelled() => (),
            _ = self.0.generation.broken.cancelled() => (),
            _ = self.0.generation.ended.cancelled() => (),
        }
    }

    pub(crate) async fn await_reply<T, E>(
        &self,
        request: impl Future<Output = Result<T, E>>,
        ended: impl FnOnce() -> E,
    ) -> Result<T, E> {
        tokio::select! {
            biased;
            result = request => result,
            _ = self.cancelled() => Err(ended()),
        }
    }

    async fn before_deadline<T, E>(
        deadline: Instant,
        request: impl Future<Output = Result<T, E>>,
        timeout_error: impl FnOnce() -> E,
    ) -> Result<T, E> {
        timeout_at(deadline, request)
            .await
            .map_err(|_| timeout_error())?
    }

    pub fn is_live(&self) -> bool {
        self.0.live()
    }

    pub(crate) fn can_send(&self, deadline: Instant) -> bool {
        let _map = self.0.pool.0.map.lock();
        self.is_live() && self.0.generation.retiring.get().is_none() && Instant::now() < deadline
    }

    /// The generation's client, for local bookkeeping only. Sends go through this call.
    pub fn client(&self) -> Option<Arc<McpClient>> {
        self.0.generation.client.get().cloned()
    }

    /// One tool call on the shared server, sent at most once. Needs no session lock.
    pub async fn call_tool(
        &self,
        tool: &str,
        arguments: serde_json::Value,
        deadline: Instant,
    ) -> Result<rmcp::model::CallToolResult, crate::servers::McpError> {
        use crate::servers::McpError;
        let client = self
            .client()
            .ok_or_else(|| McpError::ClientError(self.lost_call_message().into()))?;
        let request =
            client.call_legacy_tool(tool, arguments, Some((self, deadline)), self.delivery());
        let timeout_secs = deadline.saturating_duration_since(Instant::now()).as_secs();
        self.await_reply(
            Self::before_deadline(deadline, request, || McpError::Timeout {
                server: client.server_name().to_owned(),
                timeout_secs,
            }),
            || McpError::ClientError(self.lost_call_message().into()),
        )
        .await
    }

    /// One request other than a tool call or a listing (a resource list or read) within this counted call: refused
    /// once the generation drains, ended with it, bounded by `deadline`.
    /// Boxed: callers await it inline on the session thread (8 MB stack), and the request is a whole MCP round trip.
    pub fn request<'a, T: Send + 'a>(
        &'a self,
        deadline: Instant,
        request: impl std::future::Future<Output = Result<T, String>> + Send + 'a,
    ) -> futures::future::BoxFuture<'a, Result<T, String>> {
        Box::pin(async move {
            if !self.can_send(deadline) {
                return Err(ShareError::Closed.to_string());
            }
            self.await_reply(
                Self::before_deadline(deadline, request, || ShareError::Timeout.to_string()),
                || ShareError::Closed.to_string(),
            )
            .await
        })
    }

    /// A fresh, uncached `tools/list` walk for this caller. Refused once the generation drains.
    pub async fn list_tools(&self, deadline: Instant) -> Result<Vec<rmcp::model::Tool>, String> {
        let closed = || ShareError::Closed.to_string();
        if !self.can_send(deadline) {
            return Err(closed());
        }
        let client = self.client().ok_or_else(closed)?;
        let request = async {
            client
                .fetch_tools_with(Some((self, deadline)))
                .await
                .map_err(|e| e.safe_detail())
        };
        self.await_reply(
            Self::before_deadline(deadline, request, || ShareError::Timeout.to_string()),
            closed,
        )
        .await
    }
}

impl Drop for ShareCall {
    fn drop(&mut self) {
        {
            let _map = self.0.pool.0.map.lock();
            self.0.generation.calls.fetch_sub(1, Relaxed);
        }
        self.0.pool.0.wake.notify_waiters();
    }
}
impl ShareHost {
    pub fn new(runtime: Handle) -> Self {
        Self(SharePool(Arc::new(Pool {
            runtime,
            salt: rand::random(),
            map: Mutex::default(),
            wake: Notify::new(),
            closing: CancellationToken::new(),
            #[cfg(test)]
            test_start: None,
        })))
    }

    pub fn pool(&self) -> SharePool {
        self.0.clone()
    }

    pub async fn close(&self) -> Result<(), ShareError> {
        let pool = &self.0.0;
        pool.closing.cancel();
        let result = timeout(STDIO_SHUTDOWN_GRACE, async {
            loop {
                let changed = pool.wake.notified();
                {
                    let map = pool.map.lock();
                    if map.sources.is_empty() {
                        return Ok(());
                    }
                    if map
                        .sources
                        .values()
                        .all(|entry| entry.error.get() == Some(&ShareError::Reap))
                    {
                        return Err(ShareError::Reap);
                    }
                }
                changed.await;
            }
        })
        .await
        .unwrap_or(Err(ShareError::Reap));
        if result.is_err() {
            self.force_close();
        }
        result
    }

    fn force_close(&self) {
        self.0.0.closing.cancel();
        let scopes: Vec<_> = self
            .0
            .0
            .map
            .lock()
            .sources
            .values()
            .map(|entry| entry.scope.clone())
            .collect();
        for scope in scopes {
            scope.kill_all();
        }
    }
}

impl Drop for ShareHost {
    fn drop(&mut self) {
        self.force_close();
    }
}

impl SharePool {
    pub(crate) fn salt(&self) -> &[u8; 32] {
        &self.0.salt
    }

    /// The host-wide revision of a source as observed by preparations: a key not seen before for this source is a
    /// newer launch and advances it; a key seen earlier keeps its old, lower revision, so it can neither join nor
    /// retire the current generation and that session runs privately. A launch that returns to an earlier key (A, B,
    /// A) therefore stays private in this host until it restarts, and `/mcps` says "Launch changed" (the guide says
    /// so); sharing it again would let an old launch retire a newer one.
    pub(crate) fn revise(&self, source: ShareKey, key: ShareKey) -> SourceRevision {
        let mut map = self.0.map.lock();
        match map.revisions.get_mut(&source) {
            None => {
                map.revisions
                    .insert(source, (SourceRevision(1), key, Vec::new()));
                SourceRevision(1)
            }
            Some((revision, current, _)) if *current == key => *revision,
            Some((revision, current, seen)) => match seen.iter().position(|old| *old == key) {
                Some(index) => SourceRevision(index as u64 + 1),
                None => {
                    seen.push(*current);
                    *current = key;
                    revision.0 += 1;
                    *revision
                }
            },
        }
    }

    pub(crate) fn track(&self, prepared: &Prepared) {
        let mut map = self.0.map.lock();
        map.pending
            .retain(|(_, _, _, valid)| valid.strong_count() != 0);
        if let Some(g) = map.sources.get(&prepared.source).cloned()
            && (g.broken.is_cancelled() || g.retiring.get().is_some())
        {
            g.cutoff.get_or_init(|| map.prepared);
        }
        map.prepared += 1;
        let seq = map.prepared;
        map.pending.push((
            prepared.source,
            prepared.revision,
            seq,
            Arc::downgrade(&prepared.valid),
        ));
    }

    /// The endpoint is only a liveness signal. Nothing asks another session for credentials. `restart` is the
    /// attaching session's `mcp_auto_restart`: a generation it starts that fails is retried with backoff only if on.
    pub async fn attach(
        &self,
        prepared: Prepared,
        session: SessionIncarnation,
        endpoint: mpsc::Sender<()>,
        budget: Duration,
        restart: bool,
    ) -> Result<Reservation, ShareError> {
        self.reserve(prepared, session, endpoint, budget, restart, false)
            .await
    }

    /// True once the host has closed: nothing new is admitted and sessions run privately.
    pub fn is_closed(&self) -> bool {
        self.0.closing.is_cancelled()
    }

    pub fn reconnect(&self, prepared: &Prepared) {
        let mut map = self.0.map.lock();
        if !map.sources.contains_key(&prepared.source)
            && let Some(failure) = map.failures.get_mut(&prepared.key)
            && failure.revision == prepared.revision
            && failure.attempts > RETRY_BACKOFF_SECS.len()
            && let Some(retry) = failure.retry.as_mut()
        {
            *retry = Instant::now();
            self.0.wake.notify_waiters();
        }
    }

    pub async fn reserve(
        &self,
        mut prepared: Prepared,
        _session: SessionIncarnation,
        endpoint: mpsc::Sender<()>,
        budget: Duration,
        restart: bool,
        renew: bool,
    ) -> Result<Reservation, ShareError> {
        let deadline = Instant::now() + budget;
        let pool = &self.0;
        loop {
            let validate = tokio::task::spawn_blocking(move || {
                if (prepared.start_check)(&prepared.name).is_some()
                    || !(prepared.env_check)(&prepared.command)
                {
                    return Err(ShareError::Stale);
                }
                Ok(prepared)
            });
            prepared = tokio::select! {
                _ = pool.closing.cancelled() => return Err(ShareError::Closed),
                _ = endpoint.closed() => return Err(ShareError::Closed),
                result = timeout_at(deadline, validate) => result.map_err(|_| ShareError::Timeout)?.map_err(|_| ShareError::Start)??,
            };
            let wake = pool.wake.notified();
            let source = prepared.source;
            let key = prepared.key;
            let revision = prepared.revision;
            let mut start = false;
            let mut retired = None;
            let mut retry = None;
            let member = {
                let mut map = pool.map.lock();
                if pool.closing.is_cancelled() || endpoint.is_closed() {
                    return Err(ShareError::Closed);
                }
                if Instant::now() >= deadline {
                    return Err(ShareError::Timeout);
                }
                if !prepared.valid.load(Relaxed)
                    || prepared.denylist
                        != fuigo_secrets::child_env::credential_denylist_generation()
                {
                    return Err(ShareError::Stale);
                }
                map.next_id += 1;
                let id = map.next_id;
                let generation = if let Some(g) = map.sources.get(&source).cloned() {
                    if g.error.get() == Some(&ShareError::Reap) {
                        return Err(ShareError::Reap);
                    }
                    if revision < g.revision || (revision == g.revision && key != g.key) {
                        return Err(ShareError::Stale);
                    }
                    if revision > g.revision {
                        if g.retiring.get().is_none() {
                            g.retire(&mut map);
                            retired = Some(g);
                        }
                        None
                    } else if g.retiring.get().is_some()
                        || g.broken.is_cancelled()
                        || !g.approved.load(Relaxed)
                    {
                        None
                    } else {
                        Some(g)
                    }
                } else {
                    if let Some(failure) = map.failures.get(&key) {
                        if revision < failure.revision {
                            return Err(ShareError::Stale);
                        }
                        if revision == failure.revision {
                            let due = failure.retry.ok_or(ShareError::Unavailable)?;
                            if failure.attempts > RETRY_BACKOFF_SECS.len() {
                                if due > Instant::now() && !(restart && renew) {
                                    return Err(ShareError::Unavailable);
                                }
                            } else {
                                retry = Some(due);
                            }
                        } else {
                            map.failures.remove(&key);
                        }
                    }
                    if retry.is_some_and(|time| time > Instant::now()) {
                        None
                    } else {
                        start = true;
                        let g = Arc::new(Generation {
                            id,
                            source,
                            key,
                            revision,
                            restart,
                            scope: ProcessScope::new(),
                            publishing: AtomicBool::default(),
                            approved: AtomicBool::default(),
                            changes: watch::channel(ShareChange {
                                status: ShareStatus::Starting,
                                generation: id,
                                tools_revision: 0,
                                resources_revision: 0,
                            })
                            .0,
                            tools: AtomicU64::default(),
                            resources: AtomicU64::default(),
                            members: AtomicUsize::default(),
                            calls: AtomicUsize::default(),
                            client: OnceLock::new(),
                            retiring: OnceLock::new(),
                            cutoff: OnceLock::new(),
                            error: OnceLock::new(),
                            broken: CancellationToken::new(),
                            ended: CancellationToken::new(),
                        });
                        map.sources.insert(source, g.clone());
                        Some(g)
                    }
                };
                generation.map(|generation| {
                    generation.members.fetch_add(1, Relaxed);
                    Arc::new(Member {
                        pool: self.clone(),
                        generation,
                        id: MembershipId(id),
                        revoked: CancellationToken::new(),
                        detached: AtomicBool::new(false),
                        endpoint: endpoint.clone(),
                    })
                })
            };
            let Some(member) = member else {
                if let Some(g) = retired {
                    g.publish(&pool.runtime);
                    pool.wake.notify_waiters();
                }
                tokio::select! {
                    _ = pool.closing.cancelled() => return Err(ShareError::Closed),
                    _ = endpoint.closed() => return Err(ShareError::Closed),
                    _ = wake => (),
                    _ = sleep_until(retry.unwrap_or(deadline).min(deadline)) => if Instant::now() >= deadline { return Err(ShareError::Timeout); },
                }
                continue;
            };
            let reservation = Reservation {
                lease: Lease(member.clone()),
                deadline,
                check: prepared.start_check.clone(),
                name: prepared.name.clone(),
                denylist: prepared.denylist,
            };
            if start {
                let worker = Worker {
                    pool: self.clone(),
                    generation: member.generation.clone(),
                    outcome: ShareError::Closed,
                    failed: false,
                };
                pool.runtime.spawn(worker.run(prepared));
            }
            pool.runtime.spawn(async move {
                tokio::select! {
                    _ = member.generation.ended.cancelled() => (),
                    _ = member.revoked.cancelled() => (),
                    _ = member.pool.0.closing.cancelled() => (),
                    _ = member.endpoint.closed() => member.remove(true),
                }
            });
            return Ok(reservation);
        }
    }
}

struct Worker {
    pool: SharePool,
    generation: Arc<Generation>,
    outcome: ShareError,
    failed: bool,
}

impl Worker {
    async fn run(mut self, mut prepared: Prepared) {
        let pool = &self.pool.0;
        let g = &self.generation;
        let startup = prepared.startup;
        let check = prepared.start_check;
        let current = g.clone();
        let host = self.pool.clone();
        prepared.start_check = Arc::new(move |name| {
            let refusal = check(name);
            let _map = host.0.map.lock();
            if host.0.closing.is_cancelled() || current.retiring.get().is_some() {
                return Some("Launch changed".into());
            }
            // No other session joins until the starter's own consent has passed.
            if refusal.is_some() {
                let _ = current.retiring.set(Instant::now());
            } else {
                current.approved.store(true, Relaxed);
            }
            drop(_map);
            host.0.wake.notify_waiters();
            refusal
        });
        let (events, mut rx) = mpsc::unbounded_channel();
        let (reaped, reap) = oneshot::channel();
        self.outcome = ShareError::Reap;
        let launch = async {
            #[cfg(test)]
            if let Some(start) = pool.test_start {
                g.approved.store(true, Relaxed);
                pool.wake.notify_waiters();
                return tokio::task::spawn_blocking(move || start(reaped))
                    .await
                    .unwrap_or(Err(ShareError::Start));
            }
            start_pooled_stdio(
                prepared,
                g.scope.clone(),
                fuigo_tty_utils::global_process_scope().clone(),
                events,
                reaped,
                g.broken.clone(),
            )
            .await
        };
        let result = launch.await;
        let mut outcome = ShareError::Start;
        if let Ok(client) = &result {
            let ready = tokio::select! {
                _ = pool.closing.cancelled() => false,
                _ = self.retiring() => false,
                result = timeout(startup, async {
                    client.ensure_initialized().await.is_ok() && client.arm_liveness_watcher(crate::liveness::DEFAULT_POLL_INTERVAL).await
                }) => matches!(result, Ok(true)),
            };
            if ready {
                {
                    let _map = pool.map.lock();
                    if g.retiring.get().is_none() && !pool.closing.is_cancelled() {
                        let _ = g.client.set(client.clone());
                    }
                }
                g.publish(&pool.runtime);
                pool.wake.notify_waiters();
                self.drive(&mut rx).await;
                if client.healthy_run_at_close() {
                    pool.map.lock().failures.remove(&g.key);
                }
            }
        } else if let Err(error) = &result {
            outcome = *error;
        }
        {
            let mut map = pool.map.lock();
            self.failed = outcome == ShareError::Start
                && g.retiring.get().is_none()
                && !pool.closing.is_cancelled();
            if !self.failed && outcome == ShareError::Start {
                outcome = ShareError::Stale;
            }
            g.retire(&mut map);
        }
        g.ended.cancel();
        g.publish(&pool.runtime);
        if let Ok(client) = result {
            let _ = timeout(STDIO_SHUTDOWN_GRACE, client.close_pooled()).await;
        }
        let mut reap = reap;
        match timeout(STDIO_SHUTDOWN_GRACE + Duration::from_secs(1), &mut reap).await {
            Ok(Ok(true)) => self.outcome = outcome,
            Ok(_) => (),
            Err(_) => {
                // Until the child is confirmed gone the source stays unavailable and callers run
                // privately. Once it is, the entry leaves the map and sharing can start again.
                {
                    let _map = pool.map.lock();
                    let _ = g.error.set(ShareError::Reap);
                }
                pool.wake.notify_waiters();
                if matches!(reap.await, Ok(true)) {
                    self.outcome = outcome;
                }
            }
        }
    }

    async fn retiring(&self) {
        loop {
            let wake = self.pool.0.wake.notified();
            if self.generation.retiring.get().is_some() {
                return;
            }
            wake.await;
        }
    }

    async fn drive(&self, rx: &mut mpsc::UnboundedReceiver<McpClientEvent>) {
        let pool = &self.pool.0;
        let g = &self.generation;
        loop {
            let wake = pool.wake.notified();
            if let Some(&deadline) = g.retiring.get() {
                if g.calls.load(Relaxed) == 0 {
                    return;
                }
                tokio::select! {
                    _ = pool.closing.cancelled() => return,
                    _ = g.broken.cancelled() => return,
                    _ = sleep_until(deadline) => { g.scope.kill_all(); return; },
                    _ = wake => continue,
                }
            }
            tokio::select! {
                _ = pool.closing.cancelled() => return,
                _ = g.broken.cancelled() => return,
                _ = wake => continue,
                event = rx.recv() => match event {
                    Some(McpClientEvent::TransportClosed { .. }) | None => return,
                    Some(McpClientEvent::ToolsChanged { .. }) => { g.tools.fetch_add(1, Relaxed); }
                    Some(McpClientEvent::ResourcesChanged { .. }) => { g.resources.fetch_add(1, Relaxed); }
                    _ => continue,
                },
            }
            g.publish(&pool.runtime);
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let pool = &self.pool.0;
        let g = &self.generation;
        g.scope.kill_all();
        let mut map = pool.map.lock();
        g.retire(&mut map);
        let _ = g.error.set(self.outcome);
        if self.outcome != ShareError::Reap
            && map
                .sources
                .get(&g.source)
                .is_some_and(|current| Arc::ptr_eq(current, g))
        {
            map.sources.remove(&g.source);
            if self.failed {
                let failure = map.failures.entry(g.key).or_insert(Backoff {
                    revision: g.revision,
                    attempts: 0,
                    retry: None,
                });
                failure.retry = g.restart.then(|| {
                    Instant::now()
                        + RETRY_BACKOFF_SECS
                            .get(failure.attempts)
                            .map_or(RETRY_COOLDOWN, |&seconds| Duration::from_secs(seconds))
                });
                failure.attempts += 1;
            }
        }
        drop(map);
        g.ended.cancel();
        g.publish(&pool.runtime);
        pool.wake.notify_waiters();
    }
}

impl Reservation {
    pub fn changes(&self) -> watch::Receiver<ShareChange> {
        self.lease.changes()
    }

    pub async fn ready(&self) -> Result<ShareView, ShareError> {
        let pool = &self.lease.0.pool.0;
        let result = timeout_at(self.deadline, async {
            loop {
                let wake = pool.wake.notified();
                let g = &self.lease.0.generation;
                if let Some(&error) = g.error.get() {
                    return Err(error);
                }
                if g.retiring.get().is_none() && g.client.get().is_some() {
                    return self.lease.current();
                }
                tokio::select! {
                    _ = pool.closing.cancelled() => return Err(ShareError::Closed),
                    _ = self.lease.0.revoked.cancelled() => return Err(ShareError::Closed),
                    _ = wake => (),
                }
            }
        })
        .await
        .unwrap_or(Err(ShareError::Timeout));
        // The start check reads the trust and config stores: on the blocking pool, before the session takes its own
        // lock to publish (REVIEW-1 note 6).
        let result = match result {
            Ok(view) => {
                let (check, name) = (self.check.clone(), self.name.clone());
                match tokio::task::spawn_blocking(move || check(&name)).await {
                    Ok(None) => Ok(view),
                    _ => Err(ShareError::Stale),
                }
            }
            failed => failed,
        };
        if result.is_err() {
            self.lease.0.remove(true);
        }
        result
    }

    pub fn publish(self, view: &ShareView) -> Result<Lease, ShareError> {
        self.publish_with(view, |lease| lease)
    }

    pub(crate) fn publish_with<T>(
        self,
        view: &ShareView,
        install: impl FnOnce(Lease) -> T,
    ) -> Result<T, ShareError> {
        let pool = self.lease.0.pool.clone();
        let _map = pool.0.map.lock();
        if Instant::now() >= self.deadline {
            return Err(ShareError::Timeout);
        }
        if self.denylist != fuigo_secrets::child_env::credential_denylist_generation()
            || self.name != view.name
            || !self.lease.0.live()
            || !Generation::same(&self.lease.0.generation.change(), &view.change)
        {
            return Err(ShareError::Stale);
        }
        Ok(install(self.lease))
    }
}

impl Lease {
    pub fn id(&self) -> MembershipId {
        self.0.id
    }

    pub fn changes(&self) -> watch::Receiver<ShareChange> {
        self.0.generation.changes.subscribe()
    }

    pub fn current(&self) -> Result<ShareView, ShareError> {
        self.0.current()
    }

    /// The generation's client, for local bookkeeping (tool timeouts, registrations) only. Sends need a [`ShareCall`].
    pub fn client(&self) -> Option<Arc<McpClient>> {
        self.0.generation.client.get().cloned()
    }

    pub fn begin_call(&self, view: &ShareView, deadline: Instant) -> Result<ShareCall, ShareError> {
        self.0.begin_call(view, deadline)
    }

    /// Count one call against the current Ready generation. The session takes this under its
    /// own state lock, drops the lock, then sends through the returned call.
    pub fn start_call(&self, deadline: Instant) -> Result<ShareCall, ShareError> {
        let view = self.current()?;
        self.begin_call(&view, deadline)
    }

    /// A subagent's link to this membership (design 2). It never keeps the membership alive.
    pub fn inherit(&self) -> InheritedLease {
        InheritedLease(Arc::downgrade(&self.0))
    }
}

/// F2-SHARE design 2: a subagent's view of its parent's membership. No key check, launch or vote of its own: once
/// the parent releases the membership or the generation retires, nothing more is sent through it.
#[derive(Clone)]
pub struct InheritedLease(std::sync::Weak<Member>);

impl InheritedLease {
    pub fn id(&self) -> Option<MembershipId> {
        Some(self.0.upgrade()?.id)
    }

    pub fn client(&self) -> Option<Arc<McpClient>> {
        self.0.upgrade()?.generation.client.get().cloned()
    }

    pub fn changes(&self) -> Option<watch::Receiver<ShareChange>> {
        Some(self.0.upgrade()?.generation.changes.subscribe())
    }

    /// Count one call against the parent's current Ready generation; refused once the parent let go of it.
    pub fn start_call(&self, deadline: Instant) -> Result<ShareCall, ShareError> {
        let member = self.0.upgrade().ok_or(ShareError::Closed)?;
        let view = member.current()?;
        member.begin_call(&view, deadline)
    }
}

impl Member {
    fn current(&self) -> Result<ShareView, ShareError> {
        let _map = self.pool.0.map.lock();
        let g = &self.generation;
        let change = g.change();
        if !self.live() || change.status != ShareStatus::Ready {
            return Err(ShareError::Closed);
        }
        let client = g.client.get().ok_or(ShareError::Waiting)?;
        Ok(ShareView {
            change,
            name: client.server_name().to_owned(),
        })
    }

    fn begin_call(
        self: &Arc<Self>,
        view: &ShareView,
        deadline: Instant,
    ) -> Result<ShareCall, ShareError> {
        let _map = self.pool.0.map.lock();
        let g = &self.generation;
        if Instant::now() >= deadline {
            return Err(ShareError::Timeout);
        }
        if !self.live()
            || view.change.status != ShareStatus::Ready
            || !Generation::same(&g.change(), &view.change)
        {
            return Err(ShareError::Stale);
        }
        g.calls.fetch_add(1, Relaxed);
        Ok(ShareCall(self.clone(), CallDelivery::default()))
    }
}

impl Lease {
    pub async fn call_tool(
        &self,
        tool: &str,
        arguments: serde_json::Value,
        deadline: Instant,
    ) -> Result<rmcp::model::CallToolResult, crate::servers::McpError> {
        let call = self
            .start_call(deadline)
            .map_err(|reason| crate::servers::McpError::ClientError(reason.to_string()))?;
        call.call_tool(tool, arguments, deadline).await
    }

    /// A host-wide launch or trust change retires the source. Session-local removal just drops the lease.
    pub fn retire(&self) {
        let g = &self.0.generation;
        let pool = &self.0.pool.0;
        {
            let mut map = pool.map.lock();
            if !self.0.live() {
                return;
            }
            g.retire(&mut map);
        }
        g.publish(&pool.runtime);
        pool.wake.notify_waiters();
    }

    pub(crate) fn detach(self) {
        self.0.remove(false);
    }

    pub fn release(self) {}
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::process::Command;

    fn prepared() -> Prepared {
        Prepared {
            command: Command::new("/usr/bin/python3"),
            valid: Arc::new(AtomicBool::new(true)),
            denylist: fuigo_secrets::child_env::credential_denylist_generation(),
            key: ShareKey([1; 32]),
            source: ShareKey([2; 32]),
            revision: SourceRevision(1),
            name: "synthetic".into(),
            startup: Duration::from_secs(5),
            client: Default::default(),
            start_check: Arc::new(|_| None),
            env_check: Box::new(|_| true),
            sent_credential: None,
        }
    }

    #[tokio::test]
    async fn a_panicking_spawner_publishes_one_failure_to_every_reservation() {
        let mut host = ShareHost::new(Handle::current());
        Arc::get_mut(&mut host.0.0).expect("host alone").test_start = Some(|reap| {
            let _ = reap.send(true);
            std::thread::sleep(Duration::from_millis(100));
            panic!("synthetic start panic after cleanup");
        });
        let pool = host.pool();
        let wait = Duration::from_secs(5);
        let (tx, _rx) = mpsc::channel(1);
        let a = pool
            .reserve(
                prepared(),
                SessionIncarnation(1),
                tx.clone(),
                wait,
                false,
                false,
            )
            .await
            .unwrap();
        let b = pool
            .reserve(prepared(), SessionIncarnation(2), tx, wait, false, false)
            .await
            .unwrap();
        assert!(matches!(a.ready().await, Err(ShareError::Start)));
        assert!(matches!(b.ready().await, Err(ShareError::Start)));
        host.close().await.expect("confirmed cleanup");
    }

    #[tokio::test]
    #[allow(clippy::disallowed_methods, reason = "test-owned fixture directory")]
    async fn one_watcher_and_no_enqueue_after_admission_expires() {
        let host = ShareHost::new(Handle::current());
        let pool = host.pool();
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("server.py");
        std::fs::write(&script, include_str!("../tests/fixtures/share_stdio.py")).unwrap();
        let mut launch = prepared();
        launch
            .command
            .arg(script)
            .arg(dir.path())
            .kill_on_drop(true);
        fuigo_tools::util::detach_command(&mut launch.command);
        let (endpoint, _rx) = mpsc::channel(1);
        let r = pool
            .attach(
                launch,
                SessionIncarnation(1),
                endpoint,
                Duration::from_secs(5),
                true,
            )
            .await
            .unwrap();
        let view = r.ready().await.unwrap();
        let lease = r.publish(&view).unwrap();
        let client = lease.0.generation.client.get().unwrap();
        assert!(!client.arm_liveness_watcher(Duration::from_secs(1)).await);
        let call = lease
            .begin_call(&view, Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert!(
            client
                .call_legacy_tool(
                    "echo",
                    serde_json::json!({}),
                    Some((&call, Instant::now())),
                    call.delivery(),
                )
                .await
                .is_err()
        );
        drop(call);
        host.close().await.unwrap();
        assert!(
            !std::fs::read_to_string(dir.path().join("trace.jsonl"))
                .unwrap()
                .contains("tools/call")
        );
        assert!(!client.is_healthy().await);
    }

    fn fixture(dir: &std::path::Path) -> Prepared {
        let script = dir.join("server.py");
        std::fs::write(&script, include_str!("../tests/fixtures/share_stdio.py")).unwrap();
        let mut launch = prepared();
        launch.command.arg(script).arg(dir).kill_on_drop(true);
        fuigo_tools::util::detach_command(&mut launch.command);
        launch
    }

    // REVIEW-1 note 6: the start check reads stores; it runs when the generation is ready, on the blocking pool, never
    // under the lock the session holds while it publishes.
    #[tokio::test]
    #[allow(clippy::disallowed_methods, reason = "test-owned fixture directory")]
    async fn the_publish_check_runs_before_the_session_takes_its_lock() {
        let host = ShareHost::new(Handle::current());
        let dir = tempfile::tempdir().unwrap();
        let session_lock = Arc::new(tokio::sync::Mutex::new(()));
        let under_lock = Arc::new(AtomicBool::new(false));
        let mut launch = fixture(dir.path());
        launch.start_check = {
            let (lock, under) = (session_lock.clone(), under_lock.clone());
            Arc::new(move |_| {
                if lock.try_lock().is_err() {
                    under.store(true, Relaxed);
                }
                None
            })
        };
        let (endpoint, _rx) = mpsc::channel(1);
        let r = host
            .pool()
            .attach(
                launch,
                SessionIncarnation(1),
                endpoint,
                Duration::from_secs(10),
                true,
            )
            .await
            .unwrap();
        let view = r.ready().await.unwrap();
        let guard = session_lock.lock().await;
        let lease = r.publish(&view).unwrap();
        drop(guard);
        assert!(
            !under_lock.load(Relaxed),
            "a check ran under the session's lock"
        );
        drop(lease);
        host.close().await.unwrap();
    }

    fn requests(dir: &std::path::Path, method: &str) -> usize {
        std::fs::read_to_string(dir.join("trace.jsonl"))
            .unwrap()
            .lines()
            .filter(|line| line.contains(&format!("\"method\": \"{method}\"")))
            .count()
    }

    #[allow(clippy::disallowed_methods, reason = "test-owned fixture directory")]
    async fn reply_after_exit<T>(
        request: impl Future<Output = T>,
        sent: impl Future<Output = ()>,
        closed: impl Future<Output = ()>,
        gate: &std::path::Path,
        deadline: Instant,
    ) -> T {
        tokio::pin!(request);
        tokio::select! {
            biased;
            _ = &mut request => panic!("request settled before the reply"),
            sent = timeout_at(deadline, sent) => sent.expect("request reached the server"),
        }
        std::fs::remove_file(gate).unwrap();
        timeout_at(deadline, closed)
            .await
            .expect("transport ended with the caller parked");
        request.await
    }

    #[tokio::test]
    #[allow(clippy::disallowed_methods, reason = "test-owned fixture directory")]
    async fn final_shared_reply_survives_transport_exit() {
        use std::path::PathBuf;

        use crate::progress::{CURRENT_PROGRESS, McpProgressSink, ProgressBinding};
        use crate::servers::{McpState, McpTool};
        use agent_client_protocol as acp;
        use fuigo_tool_runtime::{Tool as _, ToolCallContext};
        use fuigo_tools::types::output::{MCPOutputDetails, ToolOutput};
        use serde_json::json;

        for path in ["list", "direct", "model"] {
            let host = ShareHost::new(Handle::current());
            let dir = tempfile::tempdir().unwrap();
            let config = acp::McpServerStdio::new("synthetic", PathBuf::from("/usr/bin/python3"));
            let mut state = McpState::new(vec![acp::McpServer::Stdio(config)]);
            let r = host
                .pool()
                .attach(
                    fixture(dir.path()),
                    SessionIncarnation(1),
                    state.share_endpoint(),
                    Duration::from_secs(10),
                    true,
                )
                .await
                .unwrap();
            let view = r.ready().await.unwrap();
            state
                .publish_shared(
                    state.server_id("synthetic").unwrap(),
                    "synthetic".into(),
                    r,
                    &view,
                    Arc::new(|_| None),
                )
                .unwrap();
            let lease = state.shared_lease("synthetic").unwrap();
            let mut changes = lease.changes();
            let deadline = Instant::now() + Duration::from_secs(10);
            let call = lease.start_call(deadline).unwrap();
            let watch = lease.changes();
            let state = Arc::new(tokio::sync::Mutex::new(state));
            let closed = async {
                let mut watch = watch;
                watch
                    .wait_for(|view| view.status != ShareStatus::Ready)
                    .await
                    .unwrap();
                state.lock().await.detach_closed_shared("synthetic");
                call.0.generation.ended.cancelled().await;
            };
            let gate = dir.path().join("hold-reply");
            std::fs::write(&gate, []).unwrap();
            std::fs::write(dir.path().join("exit-after-reply"), []).unwrap();
            std::fs::write(dir.path().join("progress"), []).unwrap();

            let sent = Arc::new(Notify::new());
            let sink: McpProgressSink = {
                let sent = Arc::clone(&sent);
                Arc::new(move |_| sent.notify_one())
            };
            let method = match path {
                "list" => {
                    let listed = reply_after_exit(
                        call.list_tools(deadline),
                        async {
                            changes.wait_for(|c| c.tools_revision == 1).await.unwrap();
                        },
                        closed,
                        &gate,
                        deadline,
                    )
                    .await
                    .expect("final list reply");
                    assert!(matches!(listed.as_slice(), [tool] if tool.name.as_ref() == "echo"));
                    "tools/list"
                }
                "direct" => {
                    let binding = ProgressBinding {
                        registry: Arc::clone(call.client().unwrap().progress_registry()),
                        sink,
                        server: "synthetic".into(),
                        tool_call_id: "direct".into(),
                    };
                    let reply = reply_after_exit(
                        CURRENT_PROGRESS.scope(
                            binding,
                            call.call_tool("echo", json!({"label": "final reply"}), deadline),
                        ),
                        sent.notified(),
                        closed,
                        &gate,
                        deadline,
                    )
                    .await
                    .expect("final direct reply");
                    assert!(matches!(
                        reply.content.as_slice(),
                        [rmcp::model::ContentBlock::Text(text)] if text.text == "final reply"
                    ));
                    "tools/call"
                }
                "model" => {
                    state.lock().await.set_progress_sink(Some(sink));
                    let tool = McpTool::new(
                        "echo".into(),
                        String::new(),
                        "synthetic".into(),
                        state.clone(),
                        json!({"type": "object"}),
                        None,
                    )
                    .into_registration()
                    .unwrap()
                    .tool;
                    let reply = reply_after_exit(
                        tool.run(ToolCallContext::default(), json!({"label": "final reply"})),
                        sent.notified(),
                        closed,
                        &gate,
                        deadline,
                    )
                    .await
                    .expect("final model reply");
                    let ToolOutput::MCP(reply) = reply else {
                        panic!("expected MCP output");
                    };
                    assert!(matches!(
                        reply.output(),
                        MCPOutputDetails::OkayOutput(text) if text == "final reply"
                    ));
                    "tools/call"
                }
                _ => unreachable!(),
            };
            drop(call);
            host.close().await.unwrap();
            assert_eq!(requests(dir.path(), method), 1, "{path}");
        }
    }

    // Share-b NOTE 1 and NOTE 3: a call runs without the session's lease or lock, a tool-list change elsewhere does
    // not fail it, and a draining generation refuses to list.
    #[tokio::test]
    #[allow(clippy::disallowed_methods, reason = "test-owned fixture directory")]
    async fn a_share_call_sends_without_the_lease_and_stops_listing_once_draining() {
        let host = ShareHost::new(Handle::current());
        let dir = tempfile::tempdir().unwrap();
        let (endpoint, _rx) = mpsc::channel(1);
        let r = host
            .pool()
            .attach(
                fixture(dir.path()),
                SessionIncarnation(1),
                endpoint,
                Duration::from_secs(10),
                true,
            )
            .await
            .unwrap();
        let view = r.ready().await.unwrap();
        let lease = r.publish(&view).unwrap();
        lease.0.generation.tools.fetch_add(1, Relaxed);
        let deadline = Instant::now() + Duration::from_secs(10);
        let call = lease
            .begin_call(&view, deadline)
            .expect("a tool-list change keeps the view");
        let tools = call.list_tools(deadline).await.unwrap();
        assert_eq!(tools.len(), 1);
        let reply = call
            .call_tool("echo", serde_json::json!({}), deadline)
            .await
            .unwrap();
        assert_eq!(reply.content.len(), 1);
        let listed = requests(dir.path(), "tools/list");
        lease.retire();
        assert!(call.list_tools(deadline).await.is_err());
        assert_eq!(requests(dir.path(), "tools/list"), listed);
        drop(call);
        drop(lease);
        host.close().await.unwrap();
    }

    // REVIEW-1 item 10: a listing that is paging when its generation starts draining sends no further page.
    #[tokio::test]
    #[allow(clippy::disallowed_methods, reason = "test-owned fixture directory")]
    async fn a_listing_sends_no_page_once_the_generation_drains() {
        let host = ShareHost::new(Handle::current());
        let dir = tempfile::tempdir().unwrap();
        let (endpoint, _rx) = mpsc::channel(1);
        let r = host
            .pool()
            .attach(
                fixture(dir.path()),
                SessionIncarnation(1),
                endpoint,
                Duration::from_secs(10),
                true,
            )
            .await
            .unwrap();
        let view = r.ready().await.unwrap();
        let lease = r.publish(&view).unwrap();
        std::fs::write(dir.path().join("page-2"), "").unwrap();
        std::fs::write(dir.path().join("hold-tools-list"), "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let call = lease.begin_call(&view, deadline).unwrap();
        let before = requests(dir.path(), "tools/list");
        let (listed, ()) = tokio::join!(call.list_tools(deadline), async {
            while requests(dir.path(), "tools/list") == before {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            lease.retire();
            std::fs::remove_file(dir.path().join("hold-tools-list")).unwrap();
        });
        assert!(listed.is_err(), "a listing cut short by the drain fails");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            requests(dir.path(), "tools/list"),
            before + 1,
            "no page after the drain began"
        );
        drop(call);
        drop(lease);
        host.close().await.unwrap();
    }

    fn bare(pool: &SharePool, source: ShareKey) -> Arc<Generation> {
        let g = Arc::new(Generation {
            id: 1,
            source,
            key: source,
            revision: SourceRevision(1),
            restart: false,
            scope: ProcessScope::new(),
            publishing: AtomicBool::default(),
            approved: AtomicBool::new(true),
            changes: watch::channel(ShareChange {
                status: ShareStatus::Starting,
                generation: 1,
                tools_revision: 0,
                resources_revision: 0,
            })
            .0,
            tools: AtomicU64::default(),
            resources: AtomicU64::default(),
            members: AtomicUsize::default(),
            calls: AtomicUsize::default(),
            client: OnceLock::new(),
            retiring: OnceLock::new(),
            cutoff: OnceLock::new(),
            error: OnceLock::new(),
            broken: CancellationToken::new(),
            ended: CancellationToken::new(),
        });
        pool.0.map.lock().sources.insert(source, g.clone());
        g
    }

    // Share-b NOTE 4: retiring a crashed generation invalidates only preparations made before the crash was seen.
    #[tokio::test]
    async fn a_crash_keeps_a_preparation_made_after_it() {
        let host = ShareHost::new(Handle::current());
        let pool = host.pool();
        let older = prepared();
        let g = bare(&pool, older.source);
        pool.track(&older);
        g.broken.cancel();
        let fresh = prepared();
        pool.track(&fresh);
        g.retire(&mut pool.0.map.lock());
        assert!(!older.valid.load(Relaxed), "an older preparation is stale");
        assert!(
            fresh.valid.load(Relaxed),
            "a preparation after the crash stays"
        );
        pool.0.map.lock().sources.clear();
    }

    static LATE_REAP: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

    // Item e: a child whose exit is confirmed only after the reap window first refuses sharing (callers run
    // privately), then frees the source so sharing can start again.
    #[tokio::test]
    async fn a_late_reap_refuses_then_frees_the_source() {
        let mut host = ShareHost::new(Handle::current());
        Arc::get_mut(&mut host.0.0).expect("host alone").test_start = Some(|reap| {
            let first = {
                let mut starts = LATE_REAP.lock().unwrap();
                *starts += 1;
                *starts == 1
            };
            if first {
                std::thread::spawn(move || {
                    std::thread::sleep(STDIO_SHUTDOWN_GRACE + Duration::from_secs(3));
                    let _ = reap.send(true);
                });
            } else {
                let _ = reap.send(true);
            }
            Err(ShareError::Start)
        });
        let pool = host.pool();
        let wait = Duration::from_secs(30);
        let (tx, _rx) = mpsc::channel(1);
        let first = pool
            .reserve(
                prepared(),
                SessionIncarnation(1),
                tx.clone(),
                wait,
                false,
                false,
            )
            .await
            .unwrap();
        assert!(matches!(first.ready().await, Err(ShareError::Reap)));
        assert!(matches!(
            pool.reserve(
                prepared(),
                SessionIncarnation(2),
                tx.clone(),
                wait,
                false,
                false
            )
            .await,
            Err(ShareError::Reap)
        ));
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let wake = pool.0.wake.notified();
                if pool.0.map.lock().sources.is_empty() {
                    break;
                }
                wake.await;
            }
        })
        .await
        .expect("the confirmed reap frees the source");
        pool.0.map.lock().failures.clear();
        let again = pool
            .reserve(prepared(), SessionIncarnation(3), tx, wait, false, false)
            .await
            .expect("sharing can start again");
        assert!(matches!(again.ready().await, Err(ShareError::Start)));
        assert_eq!(*LATE_REAP.lock().unwrap(), 2);
        host.close().await.expect("confirmed cleanup");
    }

    #[tokio::test]
    async fn failed_global_registration_reaps_before_returning() {
        let mut launch = prepared();
        launch
            .command
            .args(["-c", "import time; time.sleep(20)"])
            .kill_on_drop(true);
        fuigo_tools::util::detach_command(&mut launch.command);
        let owner = ProcessScope::new();
        let test_global = ProcessScope::new();
        test_global.kill_all();
        let (events, _rx) = mpsc::unbounded_channel();
        let (reaped, reap) = oneshot::channel();
        let result = start_pooled_stdio(
            launch,
            owner.clone(),
            test_global,
            events,
            reaped,
            CancellationToken::new(),
        )
        .await;
        assert!(matches!(result, Err(ShareError::Start)));
        assert!(matches!(reap.await, Ok(true)));
        assert_eq!(owner.live_count(), 0);
    }
}
