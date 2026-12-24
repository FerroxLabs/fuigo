//! Host wiring for the peer inbox (packet 8e): ONE inbox per host process, started lazily, never fatal.
//!
//! A host entry point ([`arm`]) records the Fuigo home, nothing more. The inbox starts when the first main session of
//! that host registers ([`session_started`]): there is no production opt-in yet (`configure_peer_admission` has no
//! production caller), so the first registration with `features.peer_messaging` on is the trigger. A failed start is
//! stored as a typed [`Disabled`] reason. Only a full locator ([`Disabled::LocatorFull`]) or a busy lock may be retried,
//! by a later session registration and at most once per [`RETRY_GAP`]; every other reason is final. With both
//! `features.peer_messaging` and `features.dashboard_registry` off nothing here creates a directory, file, socket, task or
//! thread: every entry point returns first. The registry alone runs the host for same-user dashboards (`roster`, `stop`);
//! sending, notices, the model tools and admission stay behind `features.peer_messaging`.
//! A process with no terminal behind it (ACP stdio, `agent serve`, headless) serves the registry only when the key was set
//! to true by name ([`registry_serves`]). Otherwise it opens nothing until a client opts a session in for messages.
//! Non-unix: `PeerInbox::start` reports `UnsupportedPlatform`, so the status is `Unavailable` and nothing else happens.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use fuigo_config_types::{ConfigSource, Resolved};
use fuigo_peer::HostId;

use super::{Disabled, PeerInbox};
use crate::session::message_delivery::MessageDeliveryHandle;
use crate::session::peer_message::peer_messaging_enabled;

/// What `/peers` and `list_agents` show later (packets 9 and 12).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PeerInboxStatus {
    /// No session has registered yet (or the host shut down): nothing was attempted.
    NotStarted,
    Available {
        host_id: HostId,
    },
    Unavailable {
        reason: Disabled,
    },
}

/// The fixed display name offered for a main session. Titles are not offered until packet 9.
const SESSION_NAME: &str = "session";

/// The least time between two start attempts after a retryable failure.
pub(crate) const RETRY_GAP: std::time::Duration = std::time::Duration::from_secs(60);
/// How long `shutdown` and an opt-in wait for a start that is still running.
const START_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

fn retryable(reason: Disabled) -> bool {
    matches!(reason, Disabled::LocatorFull | Disabled::LockBusy)
}

struct Desired {
    handle: MessageDeliveryHandle,
    name: &'static str,
}

enum Phase {
    NotStarted,
    Starting,
    Running(Arc<PeerInbox>),
    /// The reason, and when the attempt ended.
    Failed(Disabled, std::time::Instant),
    Closed,
}

struct State {
    home: Option<PathBuf>,
    phase: Phase,
    /// The agent's registry pump (F1 lane A), handed to the inbox's directory when it runs.
    registry: Option<RegistryPort>,
    /// Main sessions that want to be offered; registered as soon as the inbox runs.
    desired: HashMap<String, Desired>,
}

struct StartPanicGuard {
    host: Arc<PeerHost>,
    done: bool,
}

impl Drop for StartPanicGuard {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let mut g = self.host.lock();
        if matches!(g.phase, Phase::Starting) {
            g.phase = Phase::Failed(Disabled::StartPanicked, std::time::Instant::now());
        }
        drop(g);
        self.host.start_done.notify_one();
    }
}

/// One per host process ([`global`]); tests make their own.
pub(crate) struct PeerHost {
    state: Mutex<State>,
    /// Told when a start that finished after `shutdown` has cleaned up.
    start_done: tokio::sync::Notify,
    retry_gap: std::time::Duration,
    #[cfg(all(test, any(unix, windows)))]
    force: Option<super::StartOptions>,
}

impl PeerHost {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(State {
                home: None,
                phase: Phase::NotStarted,
                registry: None,
                desired: HashMap::new(),
            }),
            start_done: tokio::sync::Notify::new(),
            retry_gap: RETRY_GAP,
            #[cfg(all(test, any(unix, windows)))]
            force: None,
        }
    }

    #[cfg(all(test, any(unix, windows)))]
    pub(crate) fn with_options(opts: super::StartOptions) -> Self {
        let mut h = Self::new();
        h.force = Some(opts);
        h
    }

    #[cfg(test)]
    pub(crate) fn with_retry_gap(mut self, gap: std::time::Duration) -> Self {
        self.retry_gap = gap;
        self
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `/peers` and `list_agents` describe messaging: with only the registry on they say the feature is off.
    fn messaging_enabled(&self) -> bool {
        #[cfg(all(test, any(unix, windows)))]
        if let Some(o) = &self.force {
            return o.enabled;
        }
        peer_messaging_enabled()
    }

    fn enabled(&self) -> bool {
        #[cfg(all(test, any(unix, windows)))]
        if let Some(o) = &self.force {
            return o.enabled;
        }
        host_runs()
    }

    /// The agent's registry pump; the running directory (now or later) serves `roster` and `stop` through it.
    pub(crate) fn set_registry(&self, port: RegistryPort) {
        let mut g = self.lock();
        if let Phase::Running(inbox) = &g.phase {
            inbox.directory().set_registry(port.clone());
        }
        g.registry = Some(port);
    }

    /// A host entry point calls this once at start. Records the home only; with the flag off it does nothing at all.
    pub(crate) fn arm(&self, home: PathBuf) {
        if !self.enabled() {
            return;
        }
        let mut g = self.lock();
        if g.home.is_none() {
            g.home = Some(home);
        }
    }

    /// A main session registered (insert_resident). Subagents never come here.
    pub(crate) fn session_started(
        self: &Arc<Self>,
        session_id: &str,
        handle: MessageDeliveryHandle,
    ) {
        if !self.enabled() {
            return;
        }
        let mut g = self.lock();
        let Some(home) = g.home.clone() else { return };
        g.desired.insert(
            session_id.to_owned(),
            Desired {
                handle: handle.clone(),
                name: SESSION_NAME,
            },
        );
        match &g.phase {
            // Registering again raises the incarnation: an address of the replaced session is stale.
            Phase::Running(inbox) => {
                let _ = inbox
                    .directory()
                    .register(session_id, handle, SESSION_NAME, session_id);
            }
            Phase::NotStarted => {
                let Ok(rt) = tokio::runtime::Handle::try_current() else {
                    return;
                };
                g.phase = Phase::Starting;
                let me = self.clone();
                drop(g);
                drop(rt.spawn(async move { me.run_start(home).await }));
            }
            // A full locator (or a busy lock) may clear: one new attempt per retry gap, never a loop.
            Phase::Failed(reason, at) if retryable(*reason) && at.elapsed() >= self.retry_gap => {
                let Ok(rt) = tokio::runtime::Handle::try_current() else {
                    return;
                };
                g.phase = Phase::Starting;
                let me = self.clone();
                drop(g);
                drop(rt.spawn(async move { me.run_start(home).await }));
            }
            Phase::Starting | Phase::Failed(..) | Phase::Closed => {}
        }
    }

    async fn run_start(self: Arc<Self>, home: PathBuf) {
        // A panic below leaves no stuck `Starting`: the guard stores a fixed reason while unwinding.
        let mut panic_guard = StartPanicGuard {
            host: self.clone(),
            done: false,
        };
        #[cfg(all(test, any(unix, windows)))]
        let started = match &self.force {
            Some(o) => PeerInbox::start_with(&home, o.clone()).await,
            None => PeerInbox::start(&home).await,
        };
        #[cfg(not(all(test, any(unix, windows))))]
        let started = PeerInbox::start(&home).await;
        let closed_meanwhile;
        let late = {
            let mut g = self.lock();
            closed_meanwhile = matches!(g.phase, Phase::Closed);
            match started {
                Ok(inbox) if matches!(g.phase, Phase::Closed) => Some(inbox),
                Ok(inbox) => {
                    let inbox = Arc::new(inbox);
                    if let Some(port) = &g.registry {
                        inbox.directory().set_registry(port.clone());
                    }
                    for (id, d) in &g.desired {
                        let _ = inbox.directory().register(id, d.handle.clone(), d.name, id);
                    }
                    g.phase = Phase::Running(inbox);
                    None
                }
                Err(reason) => {
                    if !matches!(g.phase, Phase::Closed) {
                        g.phase = Phase::Failed(reason, std::time::Instant::now());
                    }
                    None
                }
            }
        };
        // The host shut down while we were starting: undo at once.
        if let Some(inbox) = late {
            inbox.shutdown().await;
        }
        panic_guard.done = true;
        if closed_meanwhile {
            self.start_done.notify_one();
        }
    }

    /// A main session ended (take_session): replaced, closed, unloaded or crashed.
    pub(crate) fn session_ended(&self, session_id: &str) {
        let mut g = self.lock();
        if g.desired.remove(session_id).is_none() {
            return;
        }
        if let Phase::Running(inbox) = &g.phase {
            inbox.directory().unregister(session_id);
        }
    }

    /// Host exit: bounded shutdown (socket and row removed).
    pub(crate) async fn shutdown(&self) {
        let (inbox, was_starting) = {
            let mut g = self.lock();
            g.desired.clear();
            match std::mem::replace(&mut g.phase, Phase::Closed) {
                Phase::Running(i) => (Some(i), false),
                Phase::Starting => (None, true),
                _ => (None, false),
            }
        };
        if let Some(i) = inbox {
            i.shutdown().await;
        }
        // A start that is still running sees `Closed` when it finishes and undoes itself; give it a bounded moment.
        // If it is cut off instead (the runtime drops it), its socket guard unlinks the socket.
        if was_starting {
            let _ = tokio::time::timeout(START_WAIT, self.start_done.notified()).await;
        }
    }

    /// Waits, bounded, until no start is running.
    async fn start_settled(&self) {
        let _ = tokio::time::timeout(START_WAIT, async {
            while matches!(self.lock().phase, Phase::Starting) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
    }

    pub(crate) fn status(&self) -> PeerInboxStatus {
        if !self.messaging_enabled() {
            return PeerInboxStatus::Unavailable {
                reason: Disabled::FeatureOff,
            };
        }
        match &self.lock().phase {
            Phase::Running(i) => PeerInboxStatus::Available {
                host_id: i.host_id().clone(),
            },
            Phase::Failed(reason, _) => PeerInboxStatus::Unavailable { reason: *reason },
            Phase::NotStarted | Phase::Starting | Phase::Closed => PeerInboxStatus::NotStarted,
        }
    }

    /// [`reason_message_for`] with the home this host was armed with (every `Failed` phase was started from it).
    /// When no home is recorded the generic text is used.
    pub(crate) fn reason_message(&self, reason: Disabled) -> String {
        let home = match reason {
            Disabled::HomeWritableByOthers => self.lock().home.clone(),
            _ => None,
        };
        reason_message_for(reason, home.as_deref())
    }

    pub(crate) fn has_session(&self, session_id: &str) -> bool {
        self.lock().desired.contains_key(session_id)
    }

    /// The running inbox's directory, for the outstanding-id book (packet 9 records sends here).
    pub(crate) fn inbox(&self) -> Option<Arc<PeerInbox>> {
        match &self.lock().phase {
            Phase::Running(i) => Some(i.clone()),
            _ => None,
        }
    }
}

static GLOBAL: std::sync::OnceLock<Arc<PeerHost>> = std::sync::OnceLock::new();

pub(crate) fn global() -> &'static Arc<PeerHost> {
    GLOBAL.get_or_init(|| Arc::new(PeerHost::new()))
}

/// Used by `MvpAgent::insert_resident` / `take_session`. With both flags off (or an unarmed host)
/// the call returns before touching anything, and `global()` is not even created when both flags are off.
pub(crate) fn session_started(session_id: &str, handle: MessageDeliveryHandle) {
    if host_runs() {
        global().session_started(session_id, handle);
    }
}

/// A main session became resident in `cwd`: its registry row's repository is looked up now, never per request.
pub(crate) fn note_session_cwd(cwd: &str) {
    super::directory::note_session_cwd(cwd);
}

pub(crate) fn session_ended(session_id: &str) {
    if host_runs() {
        global().session_ended(session_id);
    }
}

/// Host entry points with no terminal behind them: `run_stdio_agent`, `agent serve`, headless runs. Armed at start only to
/// serve the registry; a client that opts a session in arms the host itself ([`ensure_session_registered`]).
pub fn arm_peer_host() {
    if dashboard_registry_enabled() {
        global().arm(crate::util::fuigo_home::fuigo_home());
    }
}

// ---- F1 lane A: the session registry ------------------------------------------------------------------------------------

#[cfg(test)]
thread_local! {
    static REGISTRY_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Test hook: force `features.dashboard_registry` on this thread; the guard restores it.
#[cfg(test)]
pub(crate) struct RegistryGuard(Option<bool>);

#[cfg(test)]
pub(crate) fn force_dashboard_registry_for_test(value: bool) -> RegistryGuard {
    RegistryGuard(REGISTRY_OVERRIDE.with(|c| c.replace(Some(value))))
}

#[cfg(test)]
impl Drop for RegistryGuard {
    fn drop(&mut self) {
        REGISTRY_OVERRIDE.with(|c| c.set(self.0));
    }
}

/// This process answers `roster` and `stop` (see [`registry_serves`]).
pub(crate) fn dashboard_registry_enabled() -> bool {
    registry_enabled_for(super::driver::terminal_armed())
}

/// `features.dashboard_registry`: a requirements pin, then the environment, then the merged user and managed config (no
/// project tier), then the default (on). Read live: a settings refresh re-resolves it
/// ([`re_resolve_dashboard_registry`]); until then it is the value the process started with.
fn registry_enabled_for(terminal: bool) -> bool {
    #[cfg(test)]
    if let Some(forced) = REGISTRY_OVERRIDE.with(std::cell::Cell::get) {
        return forced;
    }
    match &*registry_re_resolved()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
    {
        Some(setting) => registry_serves(setting, terminal),
        None => registry_at_startup(terminal),
    }
}

/// The flag as the process started with it. The host starts once, so [`host_runs`] reads this: a later re-resolve moves
/// the registry's answers, never the host.
fn registry_at_startup(terminal: bool) -> bool {
    #[cfg(test)]
    if let Some(forced) = REGISTRY_OVERRIDE.with(std::cell::Cell::get) {
        return forced;
    }
    static STARTUP: std::sync::OnceLock<Resolved<bool>> = std::sync::OnceLock::new();
    let setting =
        STARTUP.get_or_init(|| resolve_dashboard_registry(crate::config::load_effective_config()));
    registry_serves(setting, terminal)
}

type ReResolved = std::sync::RwLock<Option<Resolved<bool>>>;

/// The setting of the last settings refresh, if there was one.
#[cfg(not(test))]
fn registry_re_resolved() -> &'static ReResolved {
    static RE_RESOLVED: ReResolved = ReResolved::new(None);
    &RE_RESOLVED
}

/// Per thread in tests: tests that refresh a config run in parallel and must not move each other's flag.
#[cfg(test)]
fn registry_re_resolved() -> &'static ReResolved {
    thread_local! {
        static RE_RESOLVED: &'static ReResolved = Box::leak(Box::new(ReResolved::new(None)));
    }
    RE_RESOLVED.with(|r| *r)
}

/// Re-resolve `features.dashboard_registry` from the config a settings refresh just read (the same effective config
/// the first read takes, or the last good one when the fresh read failed).
pub(crate) fn re_resolve_dashboard_registry(config: &toml::Value) {
    let setting = resolve_dashboard_registry(Ok(config.clone()));
    *registry_re_resolved()
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(setting);
}

/// The default covers terminals (the pager, the leader) only. An application that drives Fuigo may run several unrelated
/// sessions in one home, so any other process serves the registry only when someone set the key to true.
pub(crate) fn registry_serves(setting: &Resolved<bool>, terminal: bool) -> bool {
    setting.value && (terminal || setting.source != ConfigSource::Default)
}

/// The setting over one config read. A config that cannot be read or parsed resolves the registry off, so a broken or
/// half-written file never turns it back on for this process.
pub(crate) fn resolve_dashboard_registry(config: std::io::Result<toml::Value>) -> Resolved<bool> {
    use fuigo_config_types::{Feature, FeatureSources};
    let feature = Feature::DashboardRegistry;
    let layer_value =
        |layer: Option<toml::Value>| layer?.get("features")?.get(feature.key())?.as_bool();
    let mut sources = FeatureSources::from_process_env(feature);
    sources.pin = layer_value(fuigo_config::load_merged_requirements());
    sources.config = match config {
        Ok(config) => layer_value(Some(config)),
        Err(_) => Some(false),
    };
    feature.resolve(sources)
}

/// The peer host runs (socket, locator row, session directory) when either flag is on.
pub(crate) fn host_runs() -> bool {
    registry_at_startup(super::driver::terminal_armed()) || peer_messaging_enabled()
}

/// [`host_runs`] for a process about to arm as a terminal.
pub(super) fn host_runs_for_terminal() -> bool {
    registry_at_startup(true) || peer_messaging_enabled()
}

/// What a dashboard connection asks the agent that owns this process's sessions.
pub(crate) enum RegistryRequest {
    /// Every resident main session, as rows (any order).
    Rows(tokio::sync::oneshot::Sender<Vec<RegistryEntry>>),
    /// Cancel the session's current turn and its foreground children (the Esc path); answers whether it is resident here.
    Stop(String, tokio::sync::oneshot::Sender<bool>),
}

/// One resident main session as the agent sees it. `pending` is the open request's question or permission title (else
/// its kind), capped and escaped.
#[derive(Debug, Clone)]
pub(crate) struct RegistryEntry {
    pub(crate) entry: crate::agent::roster::RosterEntry,
    pub(crate) pending: Option<String>,
}

/// The `Send` end of the agent's registry pump (the agent itself lives on one thread).
#[derive(Clone)]
pub(crate) struct RegistryPort(pub(crate) tokio::sync::mpsc::UnboundedSender<RegistryRequest>);

impl RegistryPort {
    pub(crate) async fn rows(&self) -> Vec<RegistryEntry> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.0.send(RegistryRequest::Rows(tx)).is_err() {
            return Vec::new();
        }
        rx.await.unwrap_or_default()
    }

    pub(crate) async fn stop(&self, session_id: &str) -> bool {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self
            .0
            .send(RegistryRequest::Stop(session_id.to_owned(), tx))
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }
}

/// Called by the agent that hosts this process's sessions. `None` when the host never runs (both flags off): nothing is
/// created. A later agent of the same process replaces the earlier one's port.
pub(crate) fn registry_port() -> Option<tokio::sync::mpsc::UnboundedReceiver<RegistryRequest>> {
    if !host_runs() {
        return None;
    }
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    global().set_registry(RegistryPort(tx));
    Some(rx)
}

/// Test hook: the registry pump the last `serve_session_registry` installed.
#[cfg(test)]
pub(crate) fn registry_port_for_test() -> Option<RegistryPort> {
    global().lock().registry.clone()
}

/// Packet 13: an ACP or headless client opted this session in. Arms the host if no entry point did (headless), and registers
/// the session if the host was not armed when it started. A session already registered keeps its address (no re-register).
/// Returns once the inbox has started or failed, so the client's next call finds the session's address.
pub(crate) async fn ensure_session_registered(session_id: &str, handle: MessageDeliveryHandle) {
    if !peer_messaging_enabled() {
        return;
    }
    let host = global();
    host.arm(crate::util::fuigo_home::fuigo_home());
    if !host.has_session(session_id) {
        host.session_started(session_id, handle);
    }
    host.start_settled().await;
}

/// Bounded shutdown at host exit.
pub async fn shutdown_peer_host() {
    if host_runs() {
        global().shutdown().await;
    }
}

/// The user-facing text for a failed start: [`Disabled::reason_text`], and for a home that other users can write to the
/// real home path and the one command that fixes it. The path is escaped and capped like any displayed reason.
pub(crate) fn reason_message(reason: Disabled) -> String {
    global().reason_message(reason)
}

/// True when `home` can be pasted into a shell word unquoted and unchanged: only `[A-Za-z0-9_./~+@:-]`, not starting with `-`.
fn shell_safe_path(home: &str) -> bool {
    !home.is_empty()
        && !home.starts_with('-')
        && home
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./~+@:-".contains(c))
}

pub(crate) fn reason_message_for(reason: Disabled, home: Option<&std::path::Path>) -> String {
    match (reason, home) {
        (Disabled::HomeWritableByOthers, Some(home)) if !home.as_os_str().is_empty() => {
            let raw = home.to_string_lossy();
            let shown = fuigo_peer::host::display_escape(&raw, 160);
            // A command is printed only when the path is safe to paste unquoted (and not truncated).
            if cfg!(unix) && shell_safe_path(&raw) && shown == *raw {
                format!(
                    "peer messaging is unavailable: the Fuigo home is not private to this user (run: chmod go-w {shown})"
                )
            } else {
                format!(
                    "peer messaging is unavailable: remove write access for group and others from the Fuigo home: {shown}"
                )
            }
        }
        _ => reason.reason_text().to_owned(),
    }
}

/// `Available { host_id }` or `Unavailable { reason }` for `/peers` and `list_agents` (packets 9 and 12).
pub(crate) fn peer_inbox_status() -> PeerInboxStatus {
    // With the flag off the process global is never created.
    if !peer_messaging_enabled() {
        return PeerInboxStatus::Unavailable {
            reason: Disabled::FeatureOff,
        };
    }
    if super::driver::remote_attached() {
        return PeerInboxStatus::Unavailable {
            reason: Disabled::RemoteClientAttached,
        };
    }
    global().status()
}
