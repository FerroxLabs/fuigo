//! This process's end of remote control (W-REMOTE 3.2, 3.4, section 4 "Opt-in is pairing"): the relay link, the host
//! tunnels and the endpoint, wired into the event loop only while Remote runs for this process, and `/remote`.
//!
//! **Off means absent.** With no compiled relay, the feature off, `auto_connect` off or no paired device, nothing here
//! exists: [`Slot`] holds `None`, [`next`] never wakes and registers no waker, and no file, socket, task or timer is
//! made. Only `/remote` (an explicit offer, for its lifetime) or a paired device at start creates the link.
//!
//! The link never loses a frame of a live tunnel (the wire forbids it): frames wait in a bounded backlog, new messages
//! are taken only while it is empty, and when it is full the tunnel with the most frames in it ends. Frames for a
//! device the gate refuses now, for a tunnel a newer one of the same device replaced, and for tunnels a dropped link
//! ended are dropped, not sent. Device-store writes (a typed code, a revoke) run off
//! the UI thread: they can wait 10 s on a lock.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use crossterm::event::KeyEvent;
use fuigo_shell::leader::PairRef;
use fuigo_shell::phone::devices::{
    DAMAGED_PEERS_MESSAGE, DeviceStore, PairingCounters, PeerCounters, PeerPin, PeerStore,
};
use fuigo_shell::phone::keys::{StaticKey, key_id};
use fuigo_shell::phone::link::{
    AttemptEvent, Event, Handle, MachineControl, Outgoing, PairCommand, Status,
};
use fuigo_shell::phone::offer::Offer;
use fuigo_shell::phone::peer_pairing::PairingEvent;
use fuigo_shell::phone::tunnel::{Host, Keys, KnownDevice, Output};
use fuigo_shell::phone::wire::Endpoint as Peer;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::Widget as _;
use tokio::sync::{mpsc, oneshot};

use super::endpoint::{DeviceId, Endpoint, Gate, StoreGate};
use super::pairing_view::{
    MachineLive, MachinePairingKey, MachinePairingView, MachineStage, MachinesKey, MachinesView,
    PairingKey, PairingView, machine_choice,
};
use super::push::{DONE_MAX, Done, Op, Pushes, Settings};
use crate::app::actions::Effect;
use crate::app::app_view::{ActiveView, AppView};

/// Frames waiting for room in the link; a tunnel whose frames find it full ends.
const BACKLOG: usize = 1024;
/// While a phone is connected or an offer runs: the endpoint's mirror, the offer clock and reassembly deadlines.
const TICK: Duration = Duration::from_millis(200);
/// While Remote runs: interactions whose push was held back or failed are checked again (W-REMOTE 3.5).
const PUSH_TICK: Duration = Duration::from_secs(5);
const USAGE: &str = "Usage: /remote [pair | devices | revoke <id|all> | on | off]";
/// With the machine switch on (W-XPEER §2.1); off, nothing names machines (R-452 (a), R-453 (3)).
const USAGE_MACHINES: &str = "Usage: /remote [pair | pair --peer | devices | machines | revoke <id|all> | revoke --peer <ref|all> | on | off]";
const SIGNED_OUT: &str = "Signed out of Murage Remote. Run fuigo remote login to sign in.";
const CHANGED: &str = "This pairing changed; open Machines again";
/// A link started before the machine switch was on has no machine control.
const MACHINES_RESTART: &str =
    "Machine pairing needs Remote to start again here: run /remote off, then /remote on.";

/// The signed-in Murage account, asked again for every message.
pub(crate) trait Account: Send + Sync {
    fn signed_in(&self) -> Option<uuid::Uuid>;
    /// Remote on in the feature registry and `sub` still the saved login.
    fn live(&self, sub: uuid::Uuid) -> bool;
    /// The signed-in account and its login generation: push registrations belong to one generation.
    fn login(&self) -> Option<(uuid::Uuid, u64)> {
        self.signed_in().map(|sub| (sub, 0))
    }
}

impl Account for fuigo_shell::phone::auth::Sessions {
    fn signed_in(&self) -> Option<uuid::Uuid> {
        self.state().map(|session| session.sub)
    }

    fn live(&self, sub: uuid::Uuid) -> bool {
        fuigo_shell::phone::enabled() && self.signed_in() == Some(sub)
    }

    fn login(&self) -> Option<(uuid::Uuid, u64)> {
        self.state()
            .map(|session| (session.sub, session.login_generation))
    }
}

/// Where Remote meets the build, the configuration and the relay. The release wiring is the only one outside tests.
pub(crate) trait Wiring: Send + Sync {
    /// Why Remote cannot run here, checked cheapest first: no compiled relay, then the feature registry.
    fn unavailable(&self) -> Option<&'static str>;
    fn auto_connect(&self) -> bool;
    fn home(&self) -> PathBuf;
    fn label(&self) -> String;
    fn account(&self, home: &Path) -> Arc<dyn Account>;
    /// `offer` is set while an offer is live: only then may the link run with no qualifying pairing.
    fn link(&self, home: &Path, label: &str, offer: Arc<AtomicBool>) -> Handle;
    fn offer_link(&self, offer: &Offer) -> Option<String>;
    /// The machine switch with every gate (`features.machine_peers`, W-XPEER §2.1): off in production until X3, and off
    /// it reads no file. Tests pass it in, as the link's `with_machines` does.
    fn machines(&self) -> bool {
        fuigo_shell::phone::machines_enabled()
    }
    /// `remote.push`, `remote.push_preview` and the way pushes leave.
    fn push(&self) -> Settings {
        Settings::release()
    }
    /// `remote.push` and `remote.push_preview` as the config says now; `None` when it cannot be read or parsed.
    fn push_config(&self) -> Option<(fuigo_shell::phone::PushMode, bool)> {
        push_settings_from(fuigo_config::load_from_disk())
    }
}

/// The push settings in one read of the user's config, or `None` when the read or the `[remote]` table fails: the
/// caller then keeps what it had, so a broken or half-written file never turns push (or previews) back on.
pub(crate) fn push_settings_from(
    user: std::io::Result<toml::Value>,
) -> Option<(fuigo_shell::phone::PushMode, bool)> {
    let mut user = user.ok()?;
    let config: fuigo_shell::phone::RemoteConfig = match user.as_table_mut()?.remove("remote") {
        Some(table) => table.try_into().ok()?,
        None => Default::default(),
    };
    Some((config.push, config.push_preview))
}

struct Release;

impl Wiring for Release {
    fn unavailable(&self) -> Option<&'static str> {
        if fuigo_shell::phone::link::Destination::release().is_none() {
            Some("Remote control is not available in this build.")
        } else if !fuigo_shell::phone::enabled() {
            Some(
                "Remote control is off. Set features.remote_control = true in your config to use it.",
            )
        } else {
            None
        }
    }

    fn auto_connect(&self) -> bool {
        fuigo_shell::phone::RemoteConfig::load().auto_connect
    }

    fn home(&self) -> PathBuf {
        fuigo_config::fuigo_home()
    }

    fn label(&self) -> String {
        fuigo_shell::phone::RemoteConfig::load()
            .machine_label
            .unwrap_or_default()
    }

    fn account(&self, home: &Path) -> Arc<dyn Account> {
        Arc::new(fuigo_shell::phone::auth::Sessions::new(home))
    }

    fn link(&self, home: &Path, label: &str, offer: Arc<AtomicBool>) -> Handle {
        let sessions = Arc::new(fuigo_shell::phone::auth::Sessions::new(home));
        fuigo_shell::phone::link::Link::new(sessions, home, label)
            .with_offer(offer)
            .spawn()
    }

    fn offer_link(&self, offer: &Offer) -> Option<String> {
        offer.link(&fuigo_shell::phone::RemoteConfig::load()).ok()
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_WIRING: std::cell::RefCell<Option<Arc<dyn Wiring>>> =
        const { std::cell::RefCell::new(None) };
}

fn wiring() -> Arc<dyn Wiring> {
    #[cfg(test)]
    if let Some(wiring) = TEST_WIRING.with(|w| w.borrow().clone()) {
        return wiring;
    }
    Arc::new(Release)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// `remote.device_ttl_days`: unpair the phones not seen for that many days. The file is written only when one is due.
fn prune_stale_phones(home: &Path, now: u64, ttl_days: u32) {
    let ttl = u64::from(ttl_days) * 86_400;
    let mut store = DeviceStore::new(home);
    let due = store
        .devices()
        .iter()
        .any(|row| now.saturating_sub(row.last_seen_unix) >= ttl);
    if due && let Err(error) = store.prune(now, ttl_days) {
        tracing::warn!(%error, "Paired phones past remote.device_ttl_days could not be removed");
    }
}

/// The label the offer and the relay see; the link falls back the same way.
fn valid_label(label: String) -> String {
    if (1..=128).contains(&label.len()) && !label.chars().any(char::is_control) {
        label
    } else {
        "Fuigo".to_owned()
    }
}

/// Remote in this process: absent unless it runs.
#[derive(Default)]
pub(crate) struct Slot {
    remote: Option<Box<Remote>>,
    /// `/remote off`: nothing starts in this process until `/remote on`.
    off: bool,
    /// What the link said last, once it ended.
    last: Option<Status>,
    /// `/remote machines`, open over the frame; it needs no link.
    machines: Option<MachinesView>,
    /// `/remote pair --peer`, open over the frame; its link starts with Show offer or Enter offer.
    machine_pairing: Option<MachinePairingView>,
    /// An interaction may be waiting: check pushes at the next turn of the event loop.
    push_due: bool,
    /// Long turns that ended since the last push check.
    done: Vec<Done>,
    /// The login `done` was recorded under: another login (an account switch, a logout) clears it.
    done_login: Option<(uuid::Uuid, u64)>,
    turns: u64,
    /// Background tasks already pushed as done (their ids are never sent twice).
    tasks: std::collections::HashSet<String>,
}

impl Slot {
    /// The footer badge `rc`: a phone has an open tunnel to this process.
    pub(crate) fn badge(&self) -> bool {
        self.remote
            .as_ref()
            .is_some_and(|remote| !remote.open.is_empty())
    }

    /// An interaction was queued: check pushes soon. Nothing while Remote is absent.
    pub(crate) fn push_due(&mut self) {
        self.push_due |= self.remote.is_some();
    }

    /// A turn of `session` that ran [`super::push::LONG_TURN`] or longer ended.
    pub(crate) fn turn_done(&mut self, session: &str, title: Option<&str>) {
        self.turns += 1;
        let key = format!("turn/{session}/{}", self.turns);
        self.finished("TurnComplete", key, session, title);
    }

    /// A background task or monitor of `session` that ran [`super::push::LONG_TURN`] or longer ended: one push per
    /// task id.
    pub(crate) fn task_done(&mut self, session: &str, task_id: &str, title: Option<&str>) {
        let key = format!("task/{session}/{task_id}");
        if self.remote.is_some() && self.tasks.insert(key.clone()) {
            self.finished("TaskComplete", key, session, title);
        }
    }

    fn finished(&mut self, kind: &'static str, key: String, session: &str, title: Option<&str>) {
        let Some(remote) = self.remote.as_ref() else {
            return;
        };
        let login = remote.account.login();
        if self.done_login != login {
            self.done.clear();
            self.done_login = login;
        }
        if self.done.len() >= DONE_MAX {
            self.done.remove(0);
        }
        self.done.push(Done {
            kind,
            key,
            session: session.to_owned(),
            title: super::push::title(title),
        });
        self.push_due = true;
    }

    pub(crate) fn pairing_open(&self) -> bool {
        self.machines.is_some()
            || self.machine_pairing.is_some()
            || self
                .remote
                .as_ref()
                .is_some_and(|remote| remote.view.is_some())
    }

    /// What the running link says of each pairing now (R-456 (6)); no link: nothing online.
    pub(crate) fn machine_live(&self) -> MachineLive {
        self.remote
            .as_ref()
            .map_or_else(MachineLive::default, |remote| MachineLive {
                online: remote.link.online.borrow().clone(),
                incompatible: remote.link.incompatible.borrow().clone(),
            })
    }

    /// Completions waiting for a ready link.
    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        self.done.len()
    }

    #[cfg(test)]
    pub(crate) fn running(&self) -> bool {
        self.remote.is_some()
    }

    /// Frames waiting for room in the link.
    #[cfg(test)]
    pub(crate) fn backlog(&self) -> usize {
        self.remote
            .as_ref()
            .map_or(0, |remote| remote.backlog.len())
    }
}

/// One reason the event loop woke Remote.
pub(crate) enum Wake {
    Event(Option<Event>),
    Status,
    Room(Option<mpsc::OwnedPermit<Outgoing>>),
    Confirmed(Option<Checked>),
    Tick,
    /// The link's answer to Show offer (the attempt and its paste) or Enter offer (the attempt); `None` when the link
    /// dropped it.
    MachineAnswer(Option<Result<(u64, Option<String>), String>>),
    /// One event of a machine pairing attempt; `None` when the link's machine control ended.
    Machine(Option<AttemptEvent>),
    /// The 5 s push check: failed sends may be tried again.
    PushTick,
    /// A hook asked for a push check.
    PushDue,
    Pushed(Option<Pushed>),
}

/// A push send or a registration write finished off the event loop.
pub(crate) enum Pushed {
    Sent {
        registration: String,
        key: String,
        session: Option<String>,
        sent: fuigo_shell::phone::push::Sent,
    },
    Answer {
        from: Peer,
        reply: serde_json::Value,
    },
    /// The phone retired its own registration but the store could not be written (read-only): stop it in memory.
    Retired(String),
}

/// The answer a machine pairing command waits for.
enum MachineAnswer {
    Offer(oneshot::Receiver<Result<(u64, String), String>>),
    Enter(oneshot::Receiver<Result<u64, String>>),
}

impl MachineAnswer {
    async fn recv(&mut self) -> Option<Result<(u64, Option<String>), String>> {
        match self {
            Self::Offer(answer) => answer
                .await
                .ok()
                .map(|offered| offered.map(|(attempt, paste)| (attempt, Some(paste)))),
            Self::Enter(answer) => answer
                .await
                .ok()
                .map(|started| started.map(|attempt| (attempt, None))),
        }
    }
}

/// The host back from a typed-code check, with what the check produced.
type Checked = Box<(Host, Vec<Output>)>;

/// A device store with no answer: before the link is ready or while signed out.
struct Closed;

impl Keys for Closed {
    fn kk_key(&mut self, _: &DeviceId) -> KnownDevice {
        KnownDevice::Closed
    }
}

pub(crate) struct Remote {
    wiring: Arc<dyn Wiring>,
    link: Handle,
    /// Away while a typed code is checked off the UI thread; events wait in the link meanwhile.
    host: Option<Host>,
    confirming: Option<oneshot::Receiver<Checked>>,
    endpoint: Endpoint,
    home: PathBuf,
    label: String,
    account: Arc<dyn Account>,
    /// Built at every `Ready` for the account signed in then.
    gate: Option<StoreGate>,
    status: Status,
    open: HashMap<Peer, DeviceId>,
    backlog: VecDeque<Outgoing>,
    view: Option<PairingView>,
    /// `/remote` asked for an offer before the link was ready.
    want_offer: bool,
    /// Started for an offer with no device paired: the link closes when the offer ends unpaired.
    offer_only: bool,
    /// Shared with the link: an offer is wanted, pending or being confirmed.
    offer_live: Arc<AtomicBool>,
    /// Esc while a typed code was being checked: the offer is cancelled when the host comes back.
    cancelled: bool,
    tick: tokio::time::Interval,
    /// The link's machine pairing control: present only with the machine switch on when the link started.
    machines: Option<MachineControl>,
    /// Show offer or Enter offer sent, not yet answered: the link must not close for lack of work meanwhile.
    machine_answer: Option<MachineAnswer>,
    /// A machine pairing screen with a command sent is up.
    machine_active: bool,
    /// The attempt the screen shows, from the link's answer. Only its events reach the screen: a cancelled or replaced
    /// attempt's events (its "Pairing cancelled." included) carry another id and are dropped (R-456 (2)).
    machine_attempt: Option<u64>,
    /// This machine's id as phones know it (the host key's id, base64url): the `m=` of push links.
    machine: String,
    /// The phone session hash of each open tunnel, from the relay's KK1 envelope: registrations belong to it.
    sessions: HashMap<Peer, [u8; 32]>,
    pushes: Pushes,
    settings: Settings,
    push_tick: tokio::time::Interval,
    push_tx: mpsc::UnboundedSender<Pushed>,
    /// The login `pushes` holds completions for: another login (or none) clears them, apart from the slot's marker.
    pushes_login: Option<(uuid::Uuid, u64)>,
    push_rx: mpsc::UnboundedReceiver<Pushed>,
}

impl Remote {
    fn start(
        wiring: Arc<dyn Wiring>,
        home: PathBuf,
        key: StaticKey,
        offer_only: bool,
        machine: bool,
    ) -> Box<Self> {
        let label = valid_label(wiring.label());
        let machine_id =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key_id(&key.public()));
        let mut settings = wiring.push();
        // No good read yet in this Remote: push and previews stay off until one (a broken config never turns them on).
        (settings.mode, settings.preview) = wiring
            .push_config()
            .unwrap_or((fuigo_shell::phone::PushMode::Off, false));
        let mut push_tick =
            tokio::time::interval_at(tokio::time::Instant::now() + PUSH_TICK, PUSH_TICK);
        push_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let (push_tx, push_rx) = mpsc::unbounded_channel();
        // Set before the link starts, so a link begun for a machine pairing never closes before its command is read.
        let offer_live = Arc::new(AtomicBool::new(offer_only || machine));
        let mut link = wiring.link(&home, &label, offer_live.clone());
        let machines = link.machines.take();
        let account = wiring.account(&home);
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Box::new(Self {
            wiring,
            link,
            host: Some(Host::new(key)),
            confirming: None,
            endpoint: Endpoint::default(),
            home,
            label,
            account,
            gate: None,
            status: Status::Connecting,
            open: HashMap::new(),
            backlog: VecDeque::new(),
            view: None,
            want_offer: offer_only && !machine,
            offer_only,
            offer_live,
            cancelled: false,
            tick,
            machines,
            machine_answer: None,
            machine_active: false,
            machine_attempt: None,
            machine: machine_id,
            sessions: HashMap::new(),
            pushes: Pushes::default(),
            settings,
            push_tick,
            push_tx,
            pushes_login: None,
            push_rx,
        })
    }

    fn ticking(&self) -> bool {
        !self.open.is_empty()
            || self.view.is_some()
            || self.machine_active
            || self.host.as_ref().is_some_and(Host::offer_pending)
    }

    async fn wait(&mut self) -> Wake {
        let ticking = self.ticking();
        let Self {
            link,
            host,
            confirming,
            backlog,
            tick,
            machines,
            machine_answer,
            push_tick,
            push_rx,
            ..
        } = self;
        let answer_wait = machine_answer.is_some();
        // Read whenever no answer is pending, screen or not, so the link's bounded, awaited event send never stalls it;
        // the id check drops other attempts' events. The link answers before it emits that attempt's events.
        let machine_wait = !answer_wait && machines.is_some();
        let room = (!backlog.is_empty()).then(|| link.send.clone());
        let events_open = host.is_some();
        let confirm_wait = confirming.is_some();
        let room_wait = room.is_some();
        tokio::select! {
            biased;
            done = async move {
                match confirming.as_mut() {
                    Some(confirming) => confirming.await,
                    None => std::future::pending().await,
                }
            }, if confirm_wait => {
                Wake::Confirmed(done.ok())
            }
            event = link.events.recv(), if events_open => Wake::Event(event),
            changed = link.status.changed() => match changed {
                Ok(()) => Wake::Status,
                // The link task ended; its events end too.
                Err(_) => Wake::Event(None),
            },
            permit = async move {
                match room {
                    Some(room) => room.reserve_owned().await,
                    None => std::future::pending().await,
                }
            }, if room_wait => {
                Wake::Room(permit.ok())
            }
            answer = async move {
                match machine_answer.as_mut() {
                    Some(answer) => answer.recv().await,
                    None => std::future::pending().await,
                }
            }, if answer_wait => Wake::MachineAnswer(answer),
            event = async move {
                match machines.as_mut() {
                    Some(control) => control.events.recv().await,
                    None => std::future::pending().await,
                }
            }, if machine_wait => Wake::Machine(event),
            _ = tick.tick(), if ticking => Wake::Tick,
            done = push_rx.recv() => Wake::Pushed(done),
            _ = push_tick.tick() => Wake::PushTick,
        }
    }

    fn sync_offer(&self) {
        let live = self.want_offer
            || self.machine_answer.is_some()
            || self.confirming.is_some()
            || self.host.as_ref().is_some_and(Host::offer_pending);
        self.offer_live.store(live, Ordering::SeqCst);
    }

    /// Whether Remote goes on running after this step.
    fn keep(&self) -> bool {
        !(self.offer_only
            && !self.want_offer
            && self.view.is_none()
            && self.confirming.is_none()
            && self.open.is_empty()
            && !self.machine_active
            && self.machine_answer.is_none()
            && !self.host.as_ref().is_some_and(Host::offer_pending))
    }

    fn on_wake(&mut self, app: &mut AppView, wake: Wake) -> bool {
        match wake {
            Wake::Event(None) | Wake::Confirmed(None) => {
                self.end(app);
                return false;
            }
            Wake::Event(Some(event)) => self.event(app, event),
            Wake::Status => {
                self.status = *self.link.status.borrow_and_update();
            }
            // The room is used by `pump`, after the gate: a frame for a device refused since it was sealed never goes.
            // The permit is given back first, or it would hold the very slot `pump` flushes into, and the room would
            // wake the loop again at once, forever.
            Wake::Room(permit) => drop(permit),
            Wake::Tick => {}
            Wake::MachineAnswer(answer) => {
                self.machine_answer = None;
                self.machine_attempt = match &answer {
                    Some(Ok((attempt, _))) => Some(*attempt),
                    _ => None,
                };
                if let Some(view) = app.phone.machine_pairing.as_mut() {
                    match answer {
                        Some(Ok((_, Some(paste)))) => view.offered(Ok(paste), unix_now()),
                        Some(Ok((_, None))) => view.entered(Ok(())),
                        Some(Err(why)) => view.entered(Err(why)),
                        None => {
                            view.entered(Err(fuigo_shell::phone::peer_pairing::FAILED.to_owned()))
                        }
                    }
                }
            }
            Wake::Machine(event) => {
                // R-464 (1): a paired machine keeps Remote up, as a paired phone does (`Output::Paired`), so its
                // route comes up without `/remote on`. A failed or cancelled attempt still closes it.
                if let Some(AttemptEvent {
                    event: PairingEvent::Paired { .. },
                    ..
                }) = &event
                {
                    self.offer_only = false;
                }
                match (event, app.phone.machine_pairing.as_mut()) {
                    (Some(AttemptEvent { attempt, event }), Some(view))
                        if self.machine_attempt == Some(attempt) =>
                    {
                        if matches!(
                            event,
                            PairingEvent::Paired { .. }
                                | PairingEvent::Incomplete
                                | PairingEvent::Failed(_)
                        ) {
                            self.machine_attempt = None;
                        }
                        view.apply(event);
                    }
                    (Some(_), _) => {}
                    (None, view) => {
                        self.machines = None;
                        self.machine_active = false;
                        self.machine_attempt = None;
                        if let Some(view) = view.filter(|view| view.attempting()) {
                            view.entered(Err(fuigo_shell::phone::peer_pairing::FAILED.to_owned()));
                        }
                    }
                }
            }
            Wake::PushTick => self.push(app, true),
            Wake::PushDue => self.push(app, false),
            Wake::Pushed(Some(done)) => self.pushed(app, done),
            Wake::Pushed(None) => {}
            Wake::Confirmed(Some(done)) => {
                let (host, outputs) = *done;
                self.confirming = None;
                self.host = Some(host);
                self.apply(app, outputs);
                if std::mem::take(&mut self.cancelled)
                    && let Some(host) = self.host.as_mut()
                {
                    let out = host.cancel_offer();
                    self.apply(app, out);
                }
            }
        }
        self.pump(app);
        self.keep()
    }

    /// The link ended: every tunnel ends with it; the offer screen shows why if it is still up.
    fn end(&mut self, app: &mut AppView) {
        self.status = *self.link.status.borrow();
        let open: Vec<DeviceId> = self.open.drain().map(|(_, device)| device).collect();
        for device in open {
            self.endpoint.lost(app, &device);
        }
        if self.want_offer || self.view.is_some() {
            app.show_toast(self.status.message());
        }
    }

    fn event(&mut self, app: &mut AppView, event: Event) {
        let Some(host) = self.host.as_mut() else {
            return;
        };
        let out = match event {
            Event::Ready(me) => {
                // Every tunnel of the earlier connection ends here: its frames are not sent on this one.
                self.backlog.clear();
                let mut out = host.down();
                out.extend(host.ready(me));
                // Before the gate exists, so an expired phone cannot connect (and be marked as seen) first.
                prune_stale_phones(
                    &self.home,
                    unix_now(),
                    fuigo_shell::phone::RemoteConfig::load().device_ttl_days,
                );
                self.gate = self.new_gate();
                self.apply(app, out);
                if std::mem::take(&mut self.want_offer) {
                    self.offer(app);
                }
                // Registrations outlive the link: what waited while it was down goes out now.
                self.push(app, false);
                return;
            }
            Event::Peer {
                kind,
                from,
                payload,
            } => {
                let mut closed = Closed;
                let keys: &mut dyn Keys = match self.gate.as_mut() {
                    Some(gate) => gate,
                    None => &mut closed,
                };
                host.peer(unix_now(), Instant::now(), kind, from, &payload, keys)
            }
            Event::Lost(departed) => {
                self.backlog.retain(|frame| frame.to != departed);
                host.lost(departed)
            }
            Event::Down => {
                self.gate = None;
                self.backlog.clear();
                host.down()
            }
            // The link emits machine events only with the machine switch on, which stays off until X3.
            Event::Machine(_) => return,
        };
        self.apply(app, out);
    }

    /// The pairing counter the link observed for `sub`; none for another account or before the link saw one.
    fn observed(&self, sub: uuid::Uuid) -> Option<u64> {
        let seen = *self.link.observed.borrow();
        seen.filter(|(seen, _)| *seen == sub).map(|(_, mark)| mark)
    }

    fn new_gate(&self) -> Option<StoreGate> {
        let sub = self.account.signed_in()?;
        let counter = self.observed(sub)?;
        StoreGate::production(&self.home, sub, counter, self.account.clone()).ok()
    }

    /// Tunnel outputs: frames to the backlog, messages through the gate to the endpoint, pairing steps to the screen.
    fn apply(&mut self, app: &mut AppView, outputs: Vec<Output>) {
        let mut queue = VecDeque::from(outputs);
        while let Some(output) = queue.pop_front() {
            let Some(host) = self.host.as_mut() else {
                return;
            };
            match output {
                Output::Frame { kind, to, payload } => {
                    if self.backlog.len() >= BACKLOG {
                        // The tunnel with the most frames waiting ends, not whichever phone's frame came next.
                        let fullest = fullest(&self.backlog, to);
                        if fullest == to {
                            queue.extend(host.end(to));
                            continue;
                        }
                        self.backlog.retain(|frame| frame.to != fullest);
                        queue.extend(host.end(fullest));
                    }
                    self.backlog.push_back(Outgoing { kind, to, payload });
                }
                Output::Opened {
                    device,
                    from,
                    session,
                } => {
                    self.sessions.insert(from, session);
                    self.pushes.beat(device, None);
                    let home = self.home.clone();
                    tokio::task::spawn_blocking(move || {
                        let _ = DeviceStore::new(&home).touch(&device, unix_now());
                    });
                    // One tunnel per device: a newer one replaces the older (the phone connected again before the
                    // relay reported the old endpoint gone), so mirror output never goes to a dead tunnel.
                    let older: Vec<Peer> = self
                        .open
                        .iter()
                        .filter(|(_, other)| **other == device)
                        .map(|(peer, _)| *peer)
                        .collect();
                    self.open.insert(from, device);
                    if !older.is_empty() {
                        self.endpoint.lost(app, &device);
                    }
                    for peer in older {
                        self.backlog.retain(|frame| frame.to != peer);
                        queue.extend(host.end(peer));
                    }
                }
                Output::Closed { device, from } => {
                    self.open.remove(&from);
                    self.sessions.remove(&from);
                    self.pushes.beat(device, None);
                    if !self.open.values().any(|other| *other == device) {
                        self.endpoint.lost(app, &device);
                    }
                }
                Output::Message {
                    device,
                    from,
                    bytes,
                } => {
                    // A phone session the relay removed is refused even when the link no longer maps it to this tunnel.
                    let removed = self
                        .sessions
                        .get(&from)
                        .is_some_and(|session| self.link.blocked.borrow().contains(session));
                    let allowed =
                        !removed && self.gate.as_mut().is_some_and(|gate| gate.allows(&device));
                    let (true, Some(gate)) = (allowed, self.gate.as_mut()) else {
                        self.backlog.retain(|frame| frame.to != from);
                        let denied = serde_json::json!({ "op": "err", "code": "denied" });
                        queue.extend(host.send(from, denied.to_string().as_bytes()));
                        queue.extend(host.end(from));
                        continue;
                    };
                    if let Some(op) = super::push::op(&bytes) {
                        let reply = push_op(
                            PushOp {
                                pushes: &mut self.pushes,
                                session: self.sessions.get(&from).copied(),
                                login: self.account.login(),
                                sub: gate.sub(),
                                home: &self.home,
                                done: &self.push_tx,
                            },
                            device,
                            from,
                            op,
                        );
                        if let Some(reply) = reply {
                            queue.extend(host.send(from, reply.to_string().as_bytes()));
                        }
                        continue;
                    }
                    let handled = self.endpoint.handle(app, &device, gate, &bytes);
                    app.pending_effects.extend(handled.effects);
                    for reply in handled.replies {
                        queue.extend(host.send(from, reply.to_string().as_bytes()));
                    }
                }
                other => {
                    if matches!(other, Output::Paired { .. }) {
                        self.offer_only = false;
                    }
                    match (self.view.as_mut(), &other) {
                        (Some(view), _) => view.apply(&other),
                        // Esc closed the screen while a right code was being checked: the phone is paired all the same.
                        (None, Output::Paired { device_name }) => {
                            app.show_toast(&format!("Paired with \"{device_name}\""));
                        }
                        (None, _) => {}
                    }
                }
            }
        }
    }

    /// The gate first (a refused device's tunnel ends and its waiting frames are dropped), then frames out, the offer
    /// clock, and what changed for each connected phone while the backlog is empty.
    fn pump(&mut self, app: &mut AppView) {
        let Some(host) = self.host.as_mut() else {
            self.flush();
            return;
        };
        let tunnels: Vec<(Peer, DeviceId)> = self.open.iter().map(|(p, d)| (*p, *d)).collect();
        let mut allowed = Vec::new();
        let mut out = Vec::new();
        let blocked = self.link.blocked.borrow().clone();
        for (from, device) in tunnels {
            let removed = self
                .sessions
                .get(&from)
                .is_some_and(|session| blocked.contains(session));
            if !removed && self.gate.as_mut().is_some_and(|gate| gate.allows(&device)) {
                allowed.push((from, device));
            } else {
                self.backlog.retain(|frame| frame.to != from);
                out.extend(host.end(from));
            }
        }
        self.apply(app, out);
        self.flush();
        let Some(host) = self.host.as_mut() else {
            return;
        };
        let out = host.tick(unix_now(), Instant::now());
        self.apply(app, out);
        for (from, device) in allowed {
            if !self.backlog.is_empty() {
                break;
            }
            if !self.open.contains_key(&from) {
                continue;
            }
            let (Some(host), Some(gate)) = (self.host.as_mut(), self.gate.as_mut()) else {
                return;
            };
            let room = self.link.send.capacity();
            let mut out = Vec::new();
            for message in self.endpoint.outgoing(app, &device, gate, room) {
                out.extend(host.send(from, message.to_string().as_bytes()));
            }
            self.apply(app, out);
            self.flush();
        }
    }

    fn flush(&mut self) {
        while let Some(frame) = self.backlog.pop_front() {
            match self.link.send.try_send(frame) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(frame)) => {
                    self.backlog.push_front(frame);
                    return;
                }
                // The link ended; its end arrives as an event.
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.backlog.clear();
                    return;
                }
            }
        }
    }

    /// Check what to push now, only while the link is ready (the gate exists only then); start the sends.
    fn push(&mut self, app: &mut AppView, retry: bool) {
        let Some(gate) = self.gate.as_mut() else {
            return;
        };
        let login = self.account.login();
        if login.is_none() || login != app.phone.done_login {
            // Completions of another login (or none) never reach this one's phones.
            app.phone.done.clear();
            app.phone.done_login = login;
        }
        if login != self.pushes_login {
            self.pushes.forget_completions();
            self.pushes_login = login;
        }
        let Some((sub, generation)) = login else {
            return;
        };
        if sub != gate.sub() {
            return;
        }
        // Completions wait in the slot until a ready link takes them (W-REMOTE 3.5 "Continuity").
        let done = std::mem::take(&mut app.phone.done);
        // One config read per check: a changed `remote.push` or `push_preview` needs no restart. A failed read keeps the
        // last good settings.
        if let Some((mode, preview)) = self.wiring.push_config() {
            (self.settings.mode, self.settings.preview) = (mode, preview);
        }
        let blocked = self.link.blocked.borrow().clone();
        let targets = gate.push_targets(generation, &blocked);
        let open: std::collections::HashSet<DeviceId> = self.open.values().copied().collect();
        let cx = super::push::Context {
            machine: &self.machine,
            label: &self.label,
            settings: &self.settings,
            now: unix_now(),
            typed: app.notification_service.last_key_unix(),
            open: &open,
        };
        for job in self.pushes.check(app, done, &targets, &cx, retry) {
            let (done, transport) = (self.push_tx.clone(), self.settings.transport.clone());
            let (home, account) = (self.home.clone(), self.account.clone());
            let (observed, blocked, push) = (
                self.link.observed.clone(),
                self.link.blocked.clone(),
                job.push.clone(),
            );
            tokio::spawn(async move {
                let due = tokio::task::spawn_blocking(move || {
                    let observed = *observed.borrow();
                    let blocked = blocked.borrow().clone();
                    still_due(&home, account, sub, observed, &blocked, &push)
                })
                .await
                .unwrap_or(false);
                let sent = if due {
                    transport(job.push, job.payload).await
                } else {
                    fuigo_shell::phone::push::Sent::Failed
                };
                let _ = done.send(Pushed::Sent {
                    registration: job.registration,
                    key: job.key,
                    session: job.session,
                    sent,
                });
            });
        }
    }

    fn pushed(&mut self, app: &mut AppView, done: Pushed) {
        match done {
            Pushed::Sent {
                registration,
                key,
                session,
                sent,
            } => {
                if let Some(gone) = self.pushes.finished(registration, key, session, sent) {
                    let home = self.home.clone();
                    tokio::task::spawn_blocking(move || {
                        if DeviceStore::new(&home).drop_push(&gone).is_err() {
                            tracing::warn!(
                                "A push registration the push service ended could not be removed"
                            );
                        }
                    });
                }
            }
            Pushed::Retired(registration) => self.pushes.drop_registration(&registration),
            Pushed::Answer { from, reply } => {
                if self.open.contains_key(&from)
                    && let Some(host) = self.host.as_mut()
                {
                    let out = host.send(from, reply.to_string().as_bytes());
                    self.apply(app, out);
                }
            }
        }
    }

    /// A one-time offer for this ready endpoint, drawn by the pairing screen.
    fn offer(&mut self, app: &mut AppView) {
        let (true, Some(sub)) = (self.host.is_some(), self.account.signed_in()) else {
            app.show_toast(Status::SignedOut.message());
            return;
        };
        let Some(counter) = self.observed(sub) else {
            app.show_toast("The connection to Murage Remote changed. Run /remote again.");
            return;
        };
        let Some(host) = self.host.as_mut() else {
            return;
        };
        let view = match host.offer(unix_now(), sub, counter, self.label.clone()) {
            Ok(offer) => self
                .wiring
                .offer_link(offer)
                .and_then(|link| PairingView::new(link, offer.expires))
                .ok_or("Pairing is not available in this build."),
            Err(_) => Err("The connection to Murage Remote changed. Run /remote again."),
        };
        match view {
            Ok(view) => self.view = Some(view),
            Err(why) => {
                let _ = host.cancel_offer();
                app.show_toast(why);
            }
        }
    }

    fn key(&mut self, app: &mut AppView, key: KeyEvent) {
        let Some(view) = self.view.as_mut() else {
            return;
        };
        match view.key(key) {
            PairingKey::None => {}
            PairingKey::Close => self.view = None,
            PairingKey::Cancel => {
                self.view = None;
                match self.host.as_mut() {
                    Some(host) => {
                        let out = host.cancel_offer();
                        self.apply(app, out);
                    }
                    // The code is being checked off the UI thread: Esc closes the screen now.
                    None => self.cancelled = true,
                }
            }
            PairingKey::Submit(typed) => self.submit(typed),
        }
        self.flush();
    }

    /// The typed code goes to the device store under its lock, off the UI thread, with the host moved there.
    fn submit(&mut self, typed: Vec<u8>) {
        let Some(mut host) = self.host.take() else {
            return;
        };
        let home = self.home.clone();
        let (done, confirming) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let mut store = DeviceStore::new(&home);
            let counters = PairingCounters::load(&mut store);
            let out = host.confirm(unix_now(), &typed, &store, &counters);
            let _ = done.send(Box::new((host, out)));
        });
        self.confirming = Some(confirming);
    }

    /// End the open tunnels of these devices now; their records go in a blocking task.
    fn end_devices(&mut self, app: &mut AppView, devices: &[DeviceId]) {
        let Some(host) = self.host.as_mut() else {
            return;
        };
        let gone: Vec<Peer> = self
            .open
            .iter()
            .filter(|(_, device)| devices.contains(device))
            .map(|(from, _)| *from)
            .collect();
        let mut out = Vec::new();
        for from in gone {
            self.backlog.retain(|frame| frame.to != from);
            out.extend(host.end(from));
        }
        self.apply(app, out);
        self.flush();
    }
}

/// What a push op of one tunnel may use: Remote's fields, borrowed apart from the host that seals the reply.
struct PushOp<'a> {
    pushes: &'a mut Pushes,
    /// The tunnel's phone session hash from the relay's KK1 envelope.
    session: Option<[u8; 32]>,
    login: Option<(uuid::Uuid, u64)>,
    /// The account the gate admitted the device for.
    sub: uuid::Uuid,
    home: &'a Path,
    done: &'a mpsc::UnboundedSender<Pushed>,
}

/// The `push_targets` checks again, off the event loop, right before a send leaves (W-REMOTE 3.5): a logout, new
/// login, Unpair or removed phone session after the check stops it.
fn still_due(
    home: &Path,
    account: Arc<dyn Account>,
    sub: uuid::Uuid,
    observed: Option<(uuid::Uuid, u64)>,
    blocked: &[[u8; 32]],
    push: &fuigo_shell::phone::devices::PushSub,
) -> bool {
    let (Some((login, generation)), Some((seen, counter))) = (account.login(), observed) else {
        return false;
    };
    login == sub
        && seen == sub
        && StoreGate::production(home, sub, counter, account).is_ok_and(|mut gate| {
            gate.push_targets(generation, blocked)
                .iter()
                .any(|target| target.push == *push)
        })
}

/// `presence`, `push_register` and `push_unregister` of a device the gate allowed. Registration ownership comes from
/// the tunnel (account, device, phone session) and this login's generation, never from the message. Store writes run
/// off the event loop and answer later; a reply now is an error or nothing.
fn push_op(
    op: PushOp,
    device: DeviceId,
    from: Peer,
    parsed: Result<Op, &'static str>,
) -> Option<serde_json::Value> {
    use fuigo_shell::phone::devices::PushSub;
    let err = |code: &str| Some(serde_json::json!({ "op": "err", "code": code }));
    let ack = |id: &str, action: &str| serde_json::json!({ "op": "ack", "registration_id": id, "action": action });
    let answer = move |done: mpsc::UnboundedSender<Pushed>, reply| {
        let _ = done.send(Pushed::Answer { from, reply });
    };
    let (home, done) = (op.home.to_owned(), op.done.clone());
    match parsed {
        Err(code) => err(code),
        Ok(Op::Presence(foreground)) => {
            op.pushes.beat(device, foreground.then(unix_now));
            // A registration of an earlier login gets no push (W-REMOTE 3.5): the beat tells the phone, which then
            // shows push off and needs a fresh opt-in. Its own unregister clears the row and ends the notice.
            if let Some((sub, generation)) = op.login.filter(|(sub, _)| *sub == op.sub) {
                tokio::task::spawn_blocking(move || {
                    let mut store = DeviceStore::new(&home);
                    let retired = store
                        .devices()
                        .iter()
                        .find(|row| row.sub == sub && key_id(&row.x25519_pub) == device)
                        .and_then(|row| row.push.as_ref())
                        .filter(|push| push.login_generation != generation)
                        .map(|push| push.registration_id.clone());
                    if let Some(id) = retired {
                        answer(done, ack(&id, "push_unregister"));
                    }
                });
            }
            None
        }
        Ok(Op::Unregister(id)) => {
            let sub = op.sub;
            tokio::task::spawn_blocking(move || {
                let mut store = DeviceStore::new(&home);
                let reply = match store.unregister_push(sub, &device, &id) {
                    Ok(()) => ack(&id, "push_unregister"),
                    Err(_) => {
                        // Read-only: this device's own registration stops here all the same.
                        let own = store.devices().iter().any(|row| {
                            key_id(&row.x25519_pub) == device
                                && row
                                    .push
                                    .as_ref()
                                    .is_some_and(|push| push.registration_id == id)
                        });
                        if own {
                            let _ = done.send(Pushed::Retired(id.clone()));
                        }
                        serde_json::json!({ "op": "err", "code": "denied" })
                    }
                };
                answer(done, reply);
            });
            None
        }
        Ok(Op::Register(registration)) => {
            let (Some(session), Some((sub, generation))) = (op.session, op.login) else {
                return err("denied");
            };
            if sub != op.sub {
                return err("denied");
            }
            let push = PushSub {
                endpoint: registration.endpoint,
                p256dh: registration.p256dh,
                auth: registration.auth,
                vapid_private_key: registration.vapid_private,
                sub,
                session_hash: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(session),
                registration_id: registration.registration_id,
                login_generation: generation,
            };
            op.pushes.registered(&push.registration_id);
            tokio::task::spawn_blocking(move || {
                let mut store = DeviceStore::new(&home);
                let id = push.registration_id.clone();
                // A read-only store can still confirm the registration it already holds.
                let saved = store.register_push(&device, push.clone()).is_ok()
                    || store.devices().iter().any(|row| {
                        key_id(&row.x25519_pub) == device && row.push.as_ref() == Some(&push)
                    });
                let reply = if saved {
                    ack(&id, "push_register")
                } else {
                    serde_json::json!({ "op": "err", "code": "denied" })
                };
                answer(done, reply);
            });
            None
        }
    }
}

/// The peer with the most frames in a full backlog/// The peer with the most frames in a full backlog; `to`, the peer of the frame that did not fit, wins a tie.
fn fullest(backlog: &VecDeque<Outgoing>, to: Peer) -> Peer {
    let mut counts: HashMap<Peer, usize> = HashMap::new();
    for frame in backlog {
        *counts.entry(frame.to).or_default() += 1;
    }
    let mine = counts.get(&to).copied().unwrap_or(0);
    counts
        .into_iter()
        .filter(|(peer, count)| *count > mine && *peer != to)
        .max_by_key(|(_, count)| *count)
        .map_or(to, |(peer, _)| peer)
}

/// The event loop's Remote arm: a future that never completes and registers no waker while Remote is absent.
pub(crate) async fn next(slot: &mut Slot) -> Wake {
    if slot.remote.is_some() && std::mem::take(&mut slot.push_due) {
        return Wake::PushDue;
    }
    match slot.remote.as_deref_mut() {
        Some(remote) => remote.wait().await,
        None => std::future::pending().await,
    }
}

/// Run one step of Remote with the whole view at hand; Remote ends (and its link closes) when the step says so.
fn with(app: &mut AppView, step: impl FnOnce(&mut Remote, &mut AppView) -> bool) {
    let Some(mut remote) = app.phone.remote.take() else {
        return;
    };
    let go_on = step(&mut remote, app) && remote.keep();
    remote.sync_offer();
    if go_on {
        app.phone.remote = Some(remote);
    } else {
        app.phone.last = Some(remote.status);
        if let Some(view) = app
            .phone
            .machine_pairing
            .as_mut()
            .filter(|view| view.attempting())
        {
            view.entered(Err(remote.status.message().to_owned()));
        }
    }
}

pub(crate) fn on_wake(app: &mut AppView, wake: Wake) {
    with(app, |remote, app| remote.on_wake(app, wake));
}

/// A key while the pairing screen is up; the screen takes every key.
pub(crate) fn key(app: &mut AppView, key: KeyEvent) {
    if let Some(view) = app.phone.machines.as_mut() {
        match view.key(key) {
            MachinesKey::None => {}
            MachinesKey::Close => app.phone.machines = None,
            MachinesKey::Confirm(key) => confirm_choice(app, key),
            MachinesKey::Remove(pair) => {
                view.saving = true;
                app.pending_effects.push(Effect::PhoneMachines {
                    home: wiring().home(),
                    write: MachineWrite::Revoke(pair),
                });
            }
        }
        return;
    }
    if app.phone.machine_pairing.is_some() {
        return machine_pairing_key(app, key);
    }
    with(app, |remote, app| {
        remote.key(app, key);
        true
    });
}

/// A terminal paste while a pairing screen is up: only the machine screen's hidden Enter-offer input takes it.
pub(crate) fn paste(app: &mut AppView, text: &str) {
    if app.phone.machines.is_none()
        && let Some(view) = app.phone.machine_pairing.as_mut()
    {
        view.paste(text);
    }
}

/// The pairing screen over the whole frame.
pub(crate) fn render(slot: &Slot, area: Rect, buf: &mut Buffer) {
    let inner = Rect {
        x: area.x.saturating_add(1),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    if let Some(machines) = slot.machines.as_ref() {
        ratatui::widgets::Clear.render(area, buf);
        return machines.render(inner, buf, &slot.machine_live());
    }
    if let Some(pairing) = slot.machine_pairing.as_ref() {
        ratatui::widgets::Clear.render(area, buf);
        return pairing.render(inner, buf, unix_now());
    }
    let Some(view) = slot.remote.as_ref().and_then(|remote| remote.view.as_ref()) else {
        return;
    };
    ratatui::widgets::Clear.render(area, buf);
    view.render(inner, buf, unix_now());
}

/// A paired device as `/remote` shows it: never a key or push data.
struct Row {
    sub: uuid::Uuid,
    /// The id the key gives (`devices.json` may say otherwise; the key wins, as in `paired_key`).
    id: String,
    device: DeviceId,
    name: String,
    paired_unix: u64,
}

/// The rows `key` confirmed on this machine.
fn rows(home: &Path, key: &StaticKey) -> Vec<Row> {
    DeviceStore::new(home)
        .confirmed_devices(Some(key))
        .into_iter()
        .map(|device| {
            let id = key_id(&device.x25519_pub);
            Row {
                sub: device.sub,
                id: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(id),
                device: id,
                name: device.name.chars().filter(|c| !c.is_control()).collect(),
                paired_unix: device.paired_unix,
            }
        })
        .collect()
}

/// The paired rows; the key is read, never created, and without it there are none.
fn paired(home: &Path) -> Vec<Row> {
    StaticKey::read(home).map_or_else(|_| Vec::new(), |key| rows(home, &key))
}

/// At pager start: the link opens only with Remote available, `auto_connect` and a paired device (design 4). Anything
/// else returns before any file is read; with no device, one read of the key file and nothing more.
pub(crate) fn at_start(app: &mut AppView) {
    let wiring = wiring();
    if app.phone.off || wiring.unavailable().is_some() || !wiring.auto_connect() {
        return;
    }
    connect(app, wiring);
}

/// Start the link for the paired devices of this machine, if there are any. With the machine switch on, a qualifying
/// machine pairing alone is enough (R-462 (d)): the link runs for machine grants with no phone. A machine pairing
/// attempt starts its own link (`machine_begin`).
fn connect(app: &mut AppView, wiring: Arc<dyn Wiring>) -> bool {
    let home = wiring.home();
    let Ok(key) = StaticKey::read(&home) else {
        return false;
    };
    if rows(&home, &key).is_empty() && !(wiring.machines() && machine_paired(&home, &*wiring)) {
        return false;
    }
    app.phone.remote = Some(Remote::start(wiring, home, key, false, false));
    true
}

/// `/remote` and `/rc`.
pub(crate) fn command(app: &mut AppView, args: &str) -> Vec<Effect> {
    let wiring = wiring();
    let (verb, rest) = args
        .trim()
        .split_once(char::is_whitespace)
        .map_or((args.trim(), ""), |(verb, rest)| (verb, rest.trim()));
    match verb {
        "" if wiring.unavailable().is_none() && paired(&wiring.home()).is_empty() => {
            pair(app, wiring);
        }
        "" => {
            let text = status(app, &*wiring);
            say(app, text);
        }
        "pair" if rest.is_empty() => pair(app, wiring),
        "pair" if rest == "--peer" && wiring.machines() => pair_machine(app, &*wiring),
        "devices" if rest.is_empty() => {
            let text = devices(app, &*wiring);
            say(app, text);
        }
        // Typed, it works with the machine switch off too and is never advertised then (W-XPEER §2.1, R-453 (3)).
        "revoke" if rest == "--peer" || rest.starts_with("--peer ") => {
            return revoke_machines(app, &*wiring, rest["--peer".len()..].trim());
        }
        "machines" if rest.is_empty() && wiring.machines() => open_machines(app, &*wiring),
        "revoke" if !rest.is_empty() => return revoke(app, &*wiring, rest),
        "on" if rest.is_empty() => {
            app.phone.off = false;
            let text = if let Some(why) = wiring.unavailable() {
                why
            } else if app.phone.remote.is_some() {
                "Remote is on for this process."
            } else if connect(app, wiring) {
                "Remote is on for this process. Connecting to Murage Remote."
            } else {
                "Remote is on for this process. No phone is paired: run /remote pair."
            };
            say(app, text);
        }
        "off" if rest.is_empty() => {
            app.phone.off = true;
            app.phone.done.clear();
            if let Some(remote) = app.phone.remote.take() {
                app.phone.last = Some(remote.status);
            }
            say(app, "Remote is off for this process.");
        }
        _ => say(app, usage(&*wiring)),
    }
    Vec::new()
}

fn usage(wiring: &dyn Wiring) -> &'static str {
    if wiring.machines() {
        USAGE_MACHINES
    } else {
        USAGE
    }
}

fn say(app: &mut AppView, text: impl Into<String>) {
    let text = text.into();
    if let ActiveView::Agent(id) = app.active_view
        && let Some(agent) = app.agents.get_mut(&id)
    {
        agent
            .scrollback
            .push_block(crate::scrollback::block::RenderBlock::system(text));
    } else {
        app.show_toast(&text);
    }
}

fn pair(app: &mut AppView, wiring: Arc<dyn Wiring>) {
    if let Some(why) = wiring.unavailable() {
        return say(app, why);
    }
    if app.phone.off {
        return say(app, "Remote is off for this process. Run /remote on first.");
    }
    if app.screen_mode.is_minimal() {
        return say(
            app,
            "Pairing needs the full screen. Run /fullscreen, then /remote pair.",
        );
    }
    let home = wiring.home();
    if wiring.account(&home).signed_in().is_none() {
        return say(
            app,
            "Signed out of Murage Remote. Run fuigo remote login to sign in.",
        );
    }
    if let Err(error) = DeviceStore::new(&home).check_writable() {
        return say(app, error.to_string());
    }
    if let Some(remote) = app.phone.remote.as_deref_mut() {
        if remote.gate.is_some() {
            return with(app, |remote, app| {
                remote.offer(app);
                true
            });
        }
        remote.want_offer = true;
        remote.sync_offer();
        return say(
            app,
            "Connecting to Murage Remote. The pairing code follows.",
        );
    }
    let key = match StaticKey::load_or_create(&home) {
        Ok(key) => key,
        Err(error) => return say(app, error.to_string()),
    };
    let offer_only = paired(&home).is_empty();
    let mut remote = Remote::start(wiring, home, key, offer_only, false);
    remote.want_offer = true;
    app.phone.remote = Some(remote);
    say(
        app,
        "Connecting to Murage Remote. The pairing code follows.",
    );
}

fn status(app: &AppView, wiring: &dyn Wiring) -> String {
    if let Some(why) = wiring.unavailable() {
        return why.to_owned();
    }
    let home = wiring.home();
    let mut lines = vec![format!(
        "Murage: {}",
        if wiring.account(&home).signed_in().is_some() {
            "signed in"
        } else {
            "signed out (run fuigo remote login)"
        }
    )];
    lines.push(format!("Paired devices: {}", paired(&home).len()));
    if wiring.machines() {
        match machine_pins(&home, &*wiring.account(&home)) {
            Ok(rows) => {
                let incomplete = rows.iter().filter(|(_, qualifies)| !qualifies).count();
                lines.push(format!(
                    "Paired machines: {}{} (/remote machines)",
                    rows.len() - incomplete,
                    if incomplete > 0 {
                        format!(", {incomplete} incomplete")
                    } else {
                        String::new()
                    }
                ));
                let live = app.phone.machine_live();
                for (pin, _) in rows.iter().filter(|(_, qualifies)| *qualifies) {
                    lines.push(format!(
                        "  {}  {}: {}",
                        crate::peer_ui::text_field(&pin.label, 40),
                        PairRef(pin.pair_ref),
                        live.state(&pin.pair_ref)
                    ));
                    lines.extend(live.guidance(&pin.pair_ref));
                }
            }
            Err(why) => lines.push(format!("Paired machines: none. {why}")),
        }
    }
    let this = match (&app.phone.remote, app.phone.off, app.phone.last) {
        (_, true, _) => "off for this process (/remote on)".to_owned(),
        (Some(remote), _, _) if !remote.open.is_empty() => {
            format!("{} phone(s) connected", remote.open.len())
        }
        (Some(remote), _, _) => remote.status.message().to_owned(),
        (None, _, Some(last)) => last.message().to_owned(),
        (None, _, None) => "not connected".to_owned(),
    };
    lines.push(format!("This process: {this}"));
    lines.join("\n")
}

fn devices(app: &AppView, wiring: &dyn Wiring) -> String {
    let list = paired(&wiring.home());
    if list.is_empty() {
        return "No paired devices.".to_owned();
    }
    let connected: Vec<DeviceId> = app
        .phone
        .remote
        .as_ref()
        .map(|remote| remote.open.values().copied().collect())
        .unwrap_or_default();
    list.iter()
        .map(|row| {
            format!(
                "{}  {}  paired {}{}",
                row.id,
                row.name,
                date(row.paired_unix),
                if connected.contains(&row.device) {
                    "  connected"
                } else {
                    ""
                }
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn date(seconds: u64) -> String {
    i64::try_from(seconds)
        .ok()
        .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
        .map_or_else(
            || "unknown".to_owned(),
            |timestamp| timestamp.format("%Y-%m-%d").to_string(),
        )
}

/// `/remote revoke <id|all>`: the device's tunnels end at once; its record goes under the device lock off the UI thread.
fn revoke(app: &mut AppView, wiring: &dyn Wiring, which: &str) -> Vec<Effect> {
    let home = wiring.home();
    if let Err(error) = DeviceStore::new(&home).check_writable() {
        say(app, error.to_string());
        return Vec::new();
    }
    let rows: Vec<Row> = paired(&home)
        .into_iter()
        .filter(|row| which == "all" || row.id == which)
        .collect();
    if rows.is_empty() {
        say(app, "No paired device has that id. Run /remote devices.");
        return Vec::new();
    }
    let ended: Vec<DeviceId> = rows.iter().map(|row| row.device).collect();
    with(app, |remote, app| {
        remote.end_devices(app, &ended);
        true
    });
    vec![Effect::PhoneRevoke {
        home,
        rows: rows.into_iter().map(|row| (row.sub, row.id)).collect(),
    }]
}

/// The revoke task's answer.
pub(crate) fn revoked(app: &mut AppView, result: Result<usize, String>) {
    match result {
        Ok(count) => say(
            app,
            format!(
                "Removed {count} device{}.",
                if count == 1 { "" } else { "s" }
            ),
        ),
        Err(error) => say(app, error),
    }
}

// --- Machines (W-XPEER §§2.2-2.4, REM/R3 extension): status, the typed revoke and the delivery choice on `PeerStore`.
// Nothing here starts, queues or cancels a turn (R-450, R-451). Writes go under the store lock off the UI thread.

/// Every machine row of the signed-in account with whether it qualifies, reread as at an authorization boundary (§2.4);
/// one that does not is shown as "Pairing incomplete" (§2.2). The host key is read, never made; a damaged store is
/// said, not guessed at (R-444 (2)).
fn machine_pins(home: &Path, account: &dyn Account) -> Result<Vec<(PeerPin, bool)>, &'static str> {
    let mut store = PeerStore::new(home);
    if store.damaged() {
        return Err(DAMAGED_PEERS_MESSAGE);
    }
    let (Some(sub), Ok(key)) = (account.signed_in(), StaticKey::read(home)) else {
        return Ok(Vec::new());
    };
    let counters = PeerCounters::load(&mut store, &key);
    Ok(store.rows(sub, &counters, &key))
}

/// A machine pairing of the signed-in account that qualifies now.
fn machine_paired(home: &Path, wiring: &dyn Wiring) -> bool {
    machine_pins(home, &*wiring.account(home))
        .is_ok_and(|rows| rows.iter().any(|(_, qualifies)| *qualifies))
}

/// `/remote machines`: only with the machine switch on.
fn open_machines(app: &mut AppView, wiring: &dyn Wiring) {
    if app.screen_mode.is_minimal() {
        return say(
            app,
            "Machines needs the full screen. Run /fullscreen, then /remote machines.",
        );
    }
    let home = wiring.home();
    let account = wiring.account(&home);
    if account.signed_in().is_none() {
        return say(app, SIGNED_OUT);
    }
    match machine_pins(&home, &*account) {
        Ok(pins) => app.phone.machines = Some(MachinesView::new(pins)),
        Err(why) => say(
            app,
            format!("{why} To do that here, run /remote revoke --peer all."),
        ),
    }
}

/// Enter on the shown choice (§2.2): the confirmation counts only while the screen still matches the store, then the
/// shown pin goes to [`PeerStore::set_choice`], which checks it again under the lock.
fn confirm_choice(app: &mut AppView, key: KeyEvent) {
    let wiring = wiring();
    let home = wiring.home();
    let account = wiring.account(&home);
    let Some(view) = app.phone.machines.as_mut() else {
        return;
    };
    let Some(shown) = view.shown_pin().cloned() else {
        return;
    };
    let pins = machine_pins(&home, &*account).unwrap_or_default();
    let set = pins
        .iter()
        .find(|(pin, qualifies)| *qualifies && pin.pair_ref == shown.pair_ref)
        .and_then(|(current, _)| {
            crate::peer_ui_state::machine_choice_key(
                &machine_choice(&shown),
                &machine_choice(current),
                &key,
            )
        });
    let (Some(sub), Some(set)) = (account.signed_in(), set) else {
        return view.reload(pins, Some(CHANGED.to_owned()));
    };
    view.saving = true;
    app.pending_effects.push(Effect::PhoneMachines {
        home,
        write: MachineWrite::Choice {
            sub,
            shown,
            enabled: set.enabled,
        },
    });
}

/// `/remote revoke --peer <ref|all>` (§2.4): remove one or all local machine grants, even offline and with the switch
/// off. The other machine can keep a row it can no longer use.
fn revoke_machines(app: &mut AppView, wiring: &dyn Wiring, which: &str) -> Vec<Effect> {
    let write = match which {
        "" => {
            say(app, usage(wiring));
            return Vec::new();
        }
        "all" => MachineWrite::RevokeAll(wiring.account(&wiring.home()).signed_in()),
        typed => match typed.parse::<PairRef>() {
            Ok(pair) => MachineWrite::Revoke(pair.0),
            Err(_) => {
                say(
                    app,
                    "No machine pairing has that reference: it is 32 lowercase hex digits, or all.",
                );
                return Vec::new();
            }
        },
    };
    let home = wiring.home();
    if let Err(error) = PeerStore::new(&home).check_writable() {
        say(app, error.to_string());
        return Vec::new();
    }
    vec![Effect::PhoneMachines { home, write }]
}

/// One write to the machine store, run by the effect task.
#[derive(Debug)]
pub enum MachineWrite {
    /// One pairing.
    Revoke([u8; 16]),
    /// Every pairing, with the account signed in when it was typed: a store of another account goes whole.
    RevokeAll(Option<uuid::Uuid>),
    /// The delivery choice of the pin that was on screen.
    Choice {
        sub: uuid::Uuid,
        shown: PeerPin,
        enabled: bool,
    },
}

/// The effect task's body: the write under the store lock; the answer names what was saved.
pub(crate) fn write_machines(home: &Path, write: MachineWrite) -> Result<MachineWrite, String> {
    let mut store = PeerStore::new(home);
    let saved = match &write {
        MachineWrite::Revoke(pair) => store.revoke(*pair),
        // Another account's store keeps its subject through `revoke_all`, and pairing as this account would end on
        // "clear local pairings first": it goes whole, its local key with it (R-456 (2)).
        MachineWrite::RevokeAll(signed_in) => match store.subject() {
            Ok(Some(sub)) if signed_in.is_some_and(|me| me != sub) => store.clear_subject(),
            _ => store.revoke_all(),
        },
        MachineWrite::Choice {
            sub,
            shown,
            enabled,
        } => {
            let host = StaticKey::read(home).map_err(|error| error.to_string())?;
            let counters = PeerCounters::load(&mut store, &host);
            store.set_choice(*sub, shown, &counters, &host, *enabled)
        }
    };
    saved.map(|()| write).map_err(|error| error.to_string())
}

/// The write task's answer. The choice is shown on only from here, after the durable save.
pub(crate) fn machines_written(app: &mut AppView, result: Result<MachineWrite, String>) {
    let label = |pin: &PeerPin| crate::peer_ui::text_field(&pin.label, 40);
    let text = match &result {
        Ok(MachineWrite::Revoke(pair)) => format!(
            "Removed the pairing {} on this machine. The other machine may keep a row it can no longer use.",
            PairRef(*pair)
        ),
        Ok(MachineWrite::RevokeAll(_)) => "Removed every machine pairing on this machine. The other machines may keep rows they can no longer use.".to_owned(),
        Ok(MachineWrite::Choice {
            shown,
            enabled: true,
            ..
        }) => format!(
            "Messages from {} are now delivered to eligible sessions here without asking.",
            label(shown)
        ),
        Ok(MachineWrite::Choice { shown, .. }) => {
            format!("Messages from {} wait for you again.", label(shown))
        }
        Err(error) => error.clone(),
    };
    if app.phone.machines.is_none() {
        return say(app, text);
    }
    let wiring = wiring();
    let home = wiring.home();
    let pins = machine_pins(&home, &*wiring.account(&home)).unwrap_or_default();
    if let Some(view) = app.phone.machines.as_mut() {
        view.saving = false;
        view.reload(pins, Some(text));
    }
}

// --- Machine pairing screens (W-XPEER §2.2, R-453 (2)): Show offer, Enter offer, consent and the typed code drive the
// link's machine control only; the engine checks the link, the counter, the subject and the store.

/// `/remote pair --peer`: only with the machine switch on, from this interactive pager.
fn pair_machine(app: &mut AppView, wiring: &dyn Wiring) {
    if let Some(why) = wiring.unavailable() {
        return say(app, why);
    }
    if app.phone.off {
        return say(app, "Remote is off for this process. Run /remote on first.");
    }
    if app.screen_mode.is_minimal() {
        return say(
            app,
            "Pairing needs the full screen. Run /fullscreen, then /remote pair --peer.",
        );
    }
    let home = wiring.home();
    if wiring.account(&home).signed_in().is_none() {
        return say(app, SIGNED_OUT);
    }
    let store = PeerStore::new(&home);
    if store.damaged() {
        return say(
            app,
            format!("{DAMAGED_PEERS_MESSAGE} To do that here, run /remote revoke --peer all."),
        );
    }
    if let Err(error) = store.check_writable() {
        return say(app, error.to_string());
    }
    app.phone.machine_pairing = Some(MachinePairingView::new());
}

fn machine_pairing_key(app: &mut AppView, key: KeyEvent) {
    let Some(view) = app.phone.machine_pairing.as_mut() else {
        return;
    };
    match view.key(key) {
        MachinePairingKey::None => {}
        MachinePairingKey::Close => {
            app.phone.machine_pairing = None;
            with(app, |remote, _| {
                remote.machine_active = false;
                remote.machine_attempt = None;
                true
            });
        }
        MachinePairingKey::Cancel => {
            app.phone.machine_pairing = None;
            with(app, |remote, _| {
                // The attempt's own events, its cancel's included, keep its id and reach no later screen.
                if let Some(control) = remote.machines.as_ref()
                    && let Err(tokio::sync::mpsc::error::TrySendError::Full(cancel)) =
                        control.commands.try_send(PairCommand::Cancel)
                {
                    // Review N2: a full queue must not leave the attempt running until it expires; the cancel waits
                    // its turn behind the commands already queued.
                    let commands = control.commands.clone();
                    tokio::spawn(async move {
                        let _ = commands.send(cancel).await;
                    });
                }
                remote.machine_attempt = None;
                remote.machine_active = false;
                remote.machine_answer = None;
                true
            });
        }
        MachinePairingKey::Offer => machine_begin(app, None),
        MachinePairingKey::Enter(paste) => machine_begin(app, Some(paste)),
        MachinePairingKey::Consent => machine_send(app, PairCommand::Consent),
        MachinePairingKey::Code(code) => machine_send(app, PairCommand::Code(code.into())),
    }
}

/// The attempt ended on this side: the screen says why.
fn machine_end(app: &mut AppView, why: &str) {
    if let Some(view) = app.phone.machine_pairing.as_mut() {
        view.stage = MachineStage::Ended(why.to_owned());
    }
}

/// Show offer or Enter offer: the link gets the command (Remote starts now if it does not run); its answer and the
/// pairing events come back as wakes.
fn machine_begin(app: &mut AppView, paste: Option<String>) {
    if app.phone.remote.is_none() {
        let wiring = wiring();
        let home = wiring.home();
        let key = match StaticKey::load_or_create(&home) {
            Ok(key) => key,
            Err(error) => return machine_end(app, &error.to_string()),
        };
        let offer_only = paired(&home).is_empty();
        app.phone.remote = Some(Remote::start(wiring, home, key, offer_only, true));
    }
    let mut failed = None;
    with(app, |remote, _| {
        let Some(control) = remote.machines.as_ref() else {
            failed = Some(MACHINES_RESTART);
            return true;
        };
        let (command, answer) = match paste {
            None => {
                let (answer, receiver) = oneshot::channel();
                (PairCommand::Offer(answer), MachineAnswer::Offer(receiver))
            }
            Some(paste) => {
                let (answer, receiver) = oneshot::channel();
                (
                    PairCommand::Enter(paste.into(), answer),
                    MachineAnswer::Enter(receiver),
                )
            }
        };
        if control.commands.try_send(command).is_err() {
            failed = Some(fuigo_shell::phone::peer_pairing::FAILED);
            return true;
        }
        remote.machine_answer = Some(answer);
        remote.machine_attempt = None;
        remote.machine_active = true;
        true
    });
    if let Some(why) = failed {
        machine_end(app, why);
    }
}

/// Consent or the typed code, for the attempt under way.
fn machine_send(app: &mut AppView, command: PairCommand) {
    let mut sent = false;
    with(app, |remote, _| {
        sent = remote
            .machines
            .as_ref()
            .is_some_and(|control| control.commands.try_send(command).is_ok());
        true
    });
    if !sent {
        machine_end(app, fuigo_shell::phone::peer_pairing::FAILED);
    }
}

#[cfg(test)]
#[path = "tests/pairing.rs"]
mod machine_tests;
