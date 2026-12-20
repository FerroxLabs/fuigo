//! XP/X3 (R-463, R-466 (1)): the pager's machine surfaces through real links and the recording relay fixture, and
//! machine messaging as a release build has it.
//!
//! - Each pager here is a real `AppView` whose Remote starts the real link (`Link` with the fixture destination);
//!   pairing, revoke, re-pair, the delivery choice and both resets go through the pager's own screens and commands.
//! - `fuigo-shell` is a dependency of this test binary, so it is built without `cfg(test)`: the machine adapter is the
//!   shipped constant. A wiring that does not override `Wiring::machines` sees exactly what a release build sees.
//! - The UG 28/30 machine sections are held on a separate branch until the switch flips; nothing here ships them.
#![allow(
    clippy::disallowed_methods,
    reason = "fixtures in isolated temporary homes and the crate's own docs folder"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use base64::Engine as _;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use fuigo_peer::host::PeerHostError;
use fuigo_peer::{DeliveryOutcome, HoldReason, NoticeKind};
use fuigo_shell::leader::protocol::test_support as machine;
use fuigo_shell::phone::auth::{AuthError, RelayAccess, Session};
use fuigo_shell::phone::devices::{
    CounterObservation, Device, DeviceStore, PairingCounters, PeerCounters, PeerPin, PeerStore,
};
use fuigo_shell::phone::keys::{StaticKey, key_id, session_hash};
use fuigo_shell::phone::link::{Access, Destination, Dial, Handle, Link};
use fuigo_shell::phone::offer::Offer;
use fuigo_shell::phone::peer_pairing::PASTE_PREFIX;
use fuigo_shell::phone::relay_server::{self as fixture, Identity, PEER_COUNTER, WSS};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use super::remote::{
    Account, TEST_WIRING, Wiring, command, key, machines_written, next, on_wake, render,
    write_machines,
};
use crate::app::actions::Effect;
use crate::app::app_view::AppView;
use crate::app::app_view::tests::test_app_with_agent;

const SECRET: &str = "c3ludGhldGljLWhvc3Q";
const PHONE_SECRET: &str = "cGhvbmU";
const SUB: uuid::Uuid = uuid::Uuid::from_u128(42);
const SESSION_ID: uuid::Uuid = uuid::Uuid::from_u128(43);
const WAIT: Duration = Duration::from_secs(20);

/// The fixture's synthetic credential, always signed in.
struct Synthetic;

fn session() -> Session {
    Session {
        sub: SUB,
        session_id: SESSION_ID,
        expiry: unix_now() + 3_600,
        login_generation: 1,
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

impl Access for Synthetic {
    fn access(
        &self,
        _expired: Option<Session>,
    ) -> impl Future<Output = Result<RelayAccess, AuthError>> + Send {
        std::future::ready(Ok(RelayAccess::synthetic(session(), SECRET)))
    }

    fn signed_in(&self, _: &Session) -> bool {
        true
    }
}

struct Login;

impl Account for Login {
    fn signed_in(&self) -> Option<uuid::Uuid> {
        Some(SUB)
    }

    fn live(&self, sub: uuid::Uuid) -> bool {
        sub == SUB
    }
}

/// The release wiring with the fixture relay in place of the pinned one. `machines: None` keeps `Wiring::machines` as
/// shipped (the adapter decides); `Some(on)` passes the switch in, as the link's `with_machines` does.
struct Relayed {
    home: PathBuf,
    label: &'static str,
    dial: Dial,
    machines: Option<bool>,
    /// The terminal's own peer directory, for the message tests (R-467 (1)).
    directory: Option<machine::MachineDirectory>,
}

impl Wiring for Relayed {
    fn unavailable(&self) -> Option<&'static str> {
        None
    }

    fn auto_connect(&self) -> bool {
        false
    }

    fn home(&self) -> PathBuf {
        self.home.clone()
    }

    fn label(&self) -> String {
        self.label.to_owned()
    }

    fn account(&self, _: &Path) -> Arc<dyn Account> {
        Arc::new(Login)
    }

    fn link(&self, home: &Path, label: &str, offer: Arc<AtomicBool>) -> Handle {
        let mut link = Link::new(Arc::new(Synthetic), home, label)
            .with_offer(offer)
            .with_destination(Destination::fixture(WSS, self.dial.clone()), true);
        if let Some(dir) = &self.directory {
            link = machine::with_directory(link, dir);
        }
        match self.machines {
            Some(on) => link.with_machines(Arc::new(move || on)).spawn(),
            None => link.spawn(),
        }
    }

    fn offer_link(&self, offer: &Offer) -> Option<String> {
        Some(format!("{}/#{}", fixture::PAGE, offer.expires))
    }

    fn machines(&self) -> bool {
        self.machines
            .unwrap_or_else(fuigo_shell::phone::machines_enabled)
    }
}

/// One pager process: its own home, wiring and screen. Every step installs its wiring first, since the router reads
/// it per call.
struct Pager {
    app: AppView,
    wiring: Arc<dyn Wiring>,
    home: tempfile::TempDir,
    label: &'static str,
}

impl Pager {
    fn new(relay: &fixture::Relay, label: &'static str, machines: Option<bool>) -> Self {
        Self::build(relay, label, machines, None)
    }

    /// A pager with the switch on whose machine routes go to its own directory (`host` is its machine's host ID).
    fn with_directory(
        relay: &fixture::Relay,
        label: &'static str,
        host: &str,
    ) -> (Self, machine::MachineDirectory) {
        let dir = machine::MachineDirectory::new(host).expect("host id");
        (
            Self::build(relay, label, Some(true), Some(dir.clone())),
            dir,
        )
    }

    fn build(
        relay: &fixture::Relay,
        label: &'static str,
        machines: Option<bool>,
        directory: Option<machine::MachineDirectory>,
    ) -> Self {
        let home = tempfile::tempdir().expect("home");
        let wiring: Arc<dyn Wiring> = Arc::new(Relayed {
            home: home.path().to_owned(),
            label,
            dial: relay.dial(),
            machines,
            directory,
        });
        Self {
            app: test_app_with_agent(),
            wiring,
            home,
            label,
        }
    }

    fn install(&self) {
        TEST_WIRING.with(|slot| *slot.borrow_mut() = Some(self.wiring.clone()));
    }

    fn remote(&mut self, args: &str) -> Vec<Effect> {
        self.install();
        command(&mut self.app, args)
    }

    fn press(&mut self, code: KeyCode) {
        self.install();
        key(&mut self.app, KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.press(KeyCode::Char(c));
        }
    }

    /// Run the machine store writes as the effect task does, then hand the answer back as the event loop does.
    fn run(&mut self, effects: Vec<Effect>) {
        self.install();
        for effect in effects {
            let Effect::PhoneMachines { home, write } = effect else {
                panic!("expected a machine store write, got {effect:?}");
            };
            machines_written(&mut self.app, write_machines(&home, write));
        }
    }

    /// Run the event loop's Remote arm until it has been quiet for a moment.
    async fn settle(&mut self) {
        self.install();
        while let Ok(wake) =
            tokio::time::timeout(Duration::from_millis(100), next(&mut self.app.phone)).await
        {
            on_wake(&mut self.app, wake);
        }
    }

    /// What the pager draws over the frame now, one row per line.
    fn screen(&self) -> String {
        let area = Rect::new(0, 0, 1024, 40);
        let mut buf = Buffer::empty(area);
        render(&self.app.phone, area, &mut buf);
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn until(&mut self, what: &str, want: impl Fn(&str) -> bool) -> String {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            self.settle().await;
            let shown = self.screen();
            if want(&shown) {
                return shown;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{}: {what}; the screen:\n{shown}",
                self.label
            );
        }
    }

    fn notes(&self) -> Vec<String> {
        let agent = &self.app.agents[&crate::app::agent::AgentId(0)];
        (0..agent.scrollback.len())
            .filter_map(|i| agent.scrollback.get(i))
            .filter_map(|entry| match &entry.block {
                crate::scrollback::block::RenderBlock::System(block) => Some(block.text.clone()),
                _ => None,
            })
            .collect()
    }

    fn last(&self) -> String {
        self.notes().last().cloned().unwrap_or_default()
    }

    fn status(&mut self) -> String {
        self.remote("");
        self.last()
    }

    fn key(&self) -> StaticKey {
        StaticKey::read(self.home.path()).expect("host key")
    }

    /// Every machine row of the account with whether it qualifies, as the store has it.
    fn rows(&self) -> Vec<(PeerPin, bool)> {
        let key = self.key();
        let mut store = PeerStore::new(self.home.path());
        let counters = PeerCounters::load(&mut store, &key);
        store.rows(SUB, &counters, &key)
    }

    fn qualifying(&self) -> Vec<PeerPin> {
        self.rows()
            .into_iter()
            .filter_map(|(pin, qualifies)| qualifies.then_some(pin))
            .collect()
    }

    fn pin_of(&self, other: &Pager) -> PeerPin {
        let id = key_id(&other.key().public());
        self.qualifying()
            .into_iter()
            .find(|pin| pin.machine_id == id)
            .unwrap_or_else(|| panic!("{} pins {}", self.label, other.label))
    }
}

fn relay_identity() -> Identity {
    Identity {
        sub: SUB,
        session: session_hash(SESSION_ID),
    }
}

async fn relay() -> fixture::Relay {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, relay_identity());
    relay
}

/// A phone paired at the relay's counter 1 under this pager's key, as the phone ceremony saves it.
fn pair_phone(pager: &Pager) {
    let host = StaticKey::load_or_create(pager.home.path()).expect("host key");
    let mut counters = PairingCounters::default();
    assert_eq!(counters.observe(SUB, 1), CounterObservation::Increased);
    let public = StaticKey::from_bytes([9; 32]).public();
    DeviceStore::new(pager.home.path())
        .pair_confirmed(
            Device {
                sub: SUB,
                device_id: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key_id(&public)),
                name: "Phone".into(),
                x25519_pub: public,
                pairing_counter: 1,
                paired_unix: 1,
                last_seen_unix: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
                push: None,
                confirmation: String::new(),
            },
            &counters,
            &host,
        )
        .expect("phone row");
}

/// `/remote pair --peer` on both pagers: `a` shows the offer, `b` enters it, consents and shows the code, `a` types
/// it. Returns the pair reference both screens report.
async fn pair(a: &mut Pager, b: &mut Pager) -> String {
    assert!(a.remote("pair --peer").is_empty());
    a.press(KeyCode::Enter);
    let shown = a
        .until("shows the offer", |s| s.contains(PASTE_PREFIX))
        .await;
    let paste = shown
        .split_whitespace()
        .find(|word| word.starts_with(PASTE_PREFIX))
        .expect("the paste")
        .to_owned();

    assert!(b.remote("pair --peer").is_empty());
    b.press(KeyCode::Down);
    b.press(KeyCode::Enter);
    b.type_text(&paste);
    assert!(!b.screen().contains(&paste), "the paste is never drawn");
    b.press(KeyCode::Enter);
    let other = format!("The other machine: \"{}\"", a.label);
    b.until("asks for consent", |s| {
        s.contains(&other) && s.contains("Enter pairs")
    })
    .await;
    b.press(KeyCode::Enter);
    let prefix = format!("Type this code on \"{}\": ", a.label);
    let shown = b.until("shows the code", |s| s.contains(&prefix)).await;
    let code = shown
        .lines()
        .find_map(|line| line.split_once(&prefix))
        .map(|(_, code)| code.trim().to_owned())
        .expect("the code");

    let other = format!("The other machine: \"{}\"", b.label);
    a.until("asks for the code", |s| {
        s.contains(&other) && s.contains("Type the code")
    })
    .await;
    a.type_text(&code);
    a.press(KeyCode::Enter);
    let paired = format!("Paired with \"{}\" (", b.label);
    let shown = a.until("paired", |s| s.contains(&paired)).await;
    let pair_ref = shown
        .split_once(&paired)
        .and_then(|(_, rest)| rest.split_once(')'))
        .map(|(pair, _)| pair.to_owned())
        .expect("the pair reference");
    let paired = format!("Paired with \"{}\" ({pair_ref})", a.label);
    b.until("paired", |s| s.contains(&paired)).await;
    a.press(KeyCode::Char('x'));
    b.press(KeyCode::Char('x'));
    assert!(!a.app.phone.pairing_open() && !b.app.phone.pairing_open());
    pair_ref
}

/// Open Machines on `on`, select `label`'s row and confirm "Deliver messages from this machine without asking" with
/// the key, as a person does; the save runs as the effect task does.
async fn deliver_without_asking(on: &mut Pager, label: &str) {
    on.remote("machines");
    for _ in 0..8 {
        let shown = on.screen();
        if shown
            .lines()
            .any(|line| line.trim_start().starts_with('>') && line.contains(label))
        {
            break;
        }
        on.press(KeyCode::Down);
    }
    on.press(KeyCode::Enter);
    let shown = on.screen();
    assert!(
        shown.contains(&format!("On this machine, for {label}:"))
            && shown.contains(crate::peer_ui::MACHINE_DELIVERY_WARNING),
        "{shown}"
    );
    on.press(KeyCode::Enter);
    let effects = std::mem::take(&mut on.app.pending_effects);
    assert_eq!(effects.len(), 1, "one save");
    on.run(effects);
    on.press(KeyCode::Esc);
    on.press(KeyCode::Esc);
    assert!(!on.app.phone.pairing_open());
}

/// R-463 (1): two pagers pair through their own screens and the relay, either one starting; each store pins the
/// other once, both relay roles are ready, and the new pin waits by default on both ends.
#[tokio::test]
async fn two_pagers_pair_through_their_screens_whichever_starts() {
    let relay = relay().await;
    let mut desk = Pager::new(&relay, "Desk", Some(true));
    let mut laptop = Pager::new(&relay, "Laptop", Some(true));
    let mut studio = Pager::new(&relay, "Studio", Some(true));

    let first = pair(&mut desk, &mut laptop).await;
    // The other direction: the machine that entered an offer now shows one.
    let second = pair(&mut studio, &mut desk).await;
    assert_ne!(first, second);

    let (on_desk, on_laptop) = (desk.pin_of(&laptop), laptop.pin_of(&desk));
    assert_eq!(on_desk.pair_ref, on_laptop.pair_ref);
    assert_eq!(
        fuigo_shell::leader::PairRef(on_desk.pair_ref).to_string(),
        first
    );
    assert_eq!(
        (on_desk.label.as_str(), on_laptop.label.as_str()),
        ("Laptop", "Desk")
    );
    assert_eq!(on_desk.counter, PEER_COUNTER);
    assert_eq!(desk.pin_of(&studio).pair_ref, studio.pin_of(&desk).pair_ref);
    assert_eq!(desk.qualifying().len(), 2);
    for pager in [&desk, &laptop, &studio] {
        assert!(
            pager
                .qualifying()
                .iter()
                .all(|pin| !pin.deliver_without_asking),
            "{} waits by default",
            pager.label
        );
    }
    assert!(
        fixture::eventually(WAIT, || relay.shared.machine_ready(SUB).len() == 3).await,
        "three peer roles ready"
    );
    // No phone here, so bare `/remote` would open phone pairing: Machines lists both.
    desk.remote("machines");
    let shown = desk.screen();
    assert!(shown.contains(&first) && shown.contains(&second), "{shown}");
    desk.press(KeyCode::Esc);
}

/// R-463 (1): two machines and a phone at once. A pager with a paired phone pairs two machines; its phone stays
/// paired and reachable at the relay, and `/remote` lists all three.
#[tokio::test]
async fn two_machines_and_a_phone_at_once() {
    let relay = relay().await;
    relay.shared.admit(
        PHONE_SECRET,
        Identity {
            sub: SUB,
            session: session_hash(uuid::Uuid::from_u128(44)),
        },
    );
    let mut desk = Pager::new(&relay, "Desk", Some(true));
    pair_phone(&desk);
    let mut laptop = Pager::new(&relay, "Laptop", Some(true));
    let mut studio = Pager::new(&relay, "Studio", Some(true));
    let mut phone = relay.phone(PHONE_SECRET).await;
    assert!(
        fixture::next(&mut phone).await.is_some(),
        "the phone is admitted"
    );

    pair(&mut desk, &mut laptop).await;
    pair(&mut desk, &mut studio).await;

    assert!(
        fixture::eventually(WAIT, || relay.shared.host_ready(SUB).is_some()).await,
        "the host role serves the phone"
    );
    assert!(
        fixture::eventually(WAIT, || relay.shared.machine_ready(SUB).len() == 3).await,
        "three peer roles ready"
    );
    assert_eq!(
        relay
            .shared
            .endpoints(fuigo_shell::phone::wire::Role::Phone)
            .len(),
        1,
        "the phone is still connected beside both machine pairings"
    );
    let status = desk.status();
    assert!(
        status.contains("Paired devices: 1") && status.contains("Paired machines: 2"),
        "{status}"
    );
    desk.remote("devices");
    assert!(desk.last().contains("Phone"), "{}", desk.last());
    desk.remote("machines");
    let shown = desk.screen();
    assert!(
        shown.contains("Laptop") && shown.contains("Studio"),
        "{shown}"
    );
    desk.press(KeyCode::Esc);
}

/// R-463 (1): revoke, then re-pair. `/remote revoke --peer <ref>` ends the pairing here and leaves the phone alone;
/// a fresh ceremony makes a new pairing, never the old one back.
#[tokio::test]
async fn revoke_then_re_pair_through_the_screens() {
    let relay = relay().await;
    let mut desk = Pager::new(&relay, "Desk", Some(true));
    pair_phone(&desk);
    let mut laptop = Pager::new(&relay, "Laptop", Some(true));
    let old = pair(&mut desk, &mut laptop).await;

    let effects = desk.remote(&format!("revoke --peer {old}"));
    desk.run(effects);
    assert!(
        desk.last().contains("Removed the pairing"),
        "{}",
        desk.last()
    );
    assert!(desk.rows().is_empty(), "no row left here");
    let status = desk.status();
    assert!(
        status.contains("Paired devices: 1") && status.contains("Paired machines: 0"),
        "{status}"
    );

    let new = pair(&mut desk, &mut laptop).await;
    assert_ne!(new, old, "a new pairing, never the old one back");
    let on_desk = desk.pin_of(&laptop);
    assert_eq!(
        fuigo_shell::leader::PairRef(on_desk.pair_ref).to_string(),
        new
    );
    assert_eq!(laptop.pin_of(&desk).pair_ref, on_desk.pair_ref);
    assert_eq!(desk.qualifying().len(), 1);
    assert!(
        !on_desk.deliver_without_asking && !laptop.pin_of(&desk).deliver_without_asking,
        "the new pairing waits"
    );
}

/// R-463 (1): both resets, as the relay applies them. Unpair all machines (a new K) ends every machine pairing and
/// leaves the phone; Unpair all phones (a new phone counter) ends the phone and leaves the machines.
#[tokio::test]
async fn each_reset_ends_only_its_own_pairings() {
    let relay = relay().await;
    let mut desk = Pager::new(&relay, "Desk", Some(true));
    pair_phone(&desk);
    let mut laptop = Pager::new(&relay, "Laptop", Some(true));
    pair(&mut desk, &mut laptop).await;
    let status = desk.status();
    assert!(
        status.contains("Paired devices: 1") && status.contains("Paired machines: 1"),
        "{status}"
    );

    relay.shared.set_peer_counter(SUB, PEER_COUNTER + 1);
    let deadline = tokio::time::Instant::now() + WAIT;
    while !(desk.qualifying().is_empty() && laptop.qualifying().is_empty()) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the machine reset reached both"
        );
        desk.settle().await;
        laptop.settle().await;
    }
    let status = desk.status();
    assert!(
        status.contains("Paired devices: 1") && status.contains("Paired machines: 0"),
        "machines only: {status}"
    );

    // Pair again under the new K, then reset the phones only.
    pair(&mut desk, &mut laptop).await;
    assert_eq!(desk.pin_of(&laptop).counter, PEER_COUNTER + 1);
    relay.shared.set_counter(SUB, 2);
    relay.shared.close_all(SUB, 4002);
    // With no phone left, bare `/remote` opens phone pairing, so read `/remote devices` and Machines instead.
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        desk.remote("devices");
        if desk.last() == "No paired devices." {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the phone reset: {}",
            desk.last()
        );
        desk.settle().await;
    }
    desk.remote("machines");
    let shown = desk.screen();
    assert!(
        shown.contains("Laptop") && !shown.contains("Pairing incomplete"),
        "phones only: {shown}"
    );
    desk.press(KeyCode::Esc);
    assert_eq!(desk.pin_of(&laptop).pair_ref, laptop.pin_of(&desk).pair_ref);
}

/// §8.2 A2 with real pager code and real stores: "Deliver messages from this machine without asking" confirmed on
/// Laptop for Desk sets that one row on Laptop only. Desk's row for Laptop, Laptop's row for Studio and every row a
/// re-pair makes stay off: nothing copies the choice.
#[tokio::test]
async fn the_delivery_choice_stays_on_the_one_row_it_was_made_for() {
    let relay = relay().await;
    let mut desk = Pager::new(&relay, "Desk", Some(true));
    let mut laptop = Pager::new(&relay, "Laptop", Some(true));
    let mut studio = Pager::new(&relay, "Studio", Some(true));
    pair(&mut desk, &mut laptop).await;
    pair(&mut studio, &mut laptop).await;

    deliver_without_asking(&mut laptop, "Desk").await;
    assert!(
        laptop.pin_of(&desk).deliver_without_asking,
        "set where confirmed"
    );
    assert!(
        !laptop.pin_of(&studio).deliver_without_asking,
        "not account-wide"
    );
    assert!(
        !desk.pin_of(&laptop).deliver_without_asking,
        "not symmetric"
    );
    assert!(!studio.pin_of(&laptop).deliver_without_asking);

    // Laptop revokes Desk and they pair again: the new rows on both ends wait, whatever the old one said.
    let old = fuigo_shell::leader::PairRef(desk.pin_of(&laptop).pair_ref).to_string();
    let effects = laptop.remote(&format!("revoke --peer {old}"));
    laptop.run(effects);
    pair(&mut desk, &mut laptop).await;
    assert!(
        !laptop.pin_of(&desk).deliver_without_asking,
        "no copied choice"
    );
    assert!(!desk.pin_of(&laptop).deliver_without_asking);
}

// --- Machine messages (R-463 (1), R-467 (1)): each terminal has its own peer directory ---

const HOST_DESK: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HOST_LAPTOP: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HOST_STUDIO: &str = "cccccccccccccccccccccccccccccccc";

/// Run `work` while every pager's Remote arm keeps draining its link's events, as the event loop does.
async fn pumping<T>(pagers: &mut [&mut Pager], work: impl Future<Output = T>) -> T {
    let mut work = std::pin::pin!(work);
    loop {
        tokio::select! {
            out = &mut work => return out,
            () = async {
                for pager in pagers.iter_mut() {
                    pager.settle().await;
                }
            } => {}
        }
    }
}

/// Pump until every directory has `want` live routes (the tunnels are up and discovery pinned each inbox).
async fn routes_up(pagers: &mut [&mut Pager], want: &[(&machine::MachineDirectory, usize)]) {
    let up = || want.iter().all(|(dir, n)| dir.route_count() == *n);
    let deadline = tokio::time::Instant::now() + WAIT;
    while !up() {
        assert!(tokio::time::Instant::now() < deadline, "routes up");
        for pager in pagers.iter_mut() {
            pager.settle().await;
        }
    }
}

fn is_held(outcome: &Result<DeliveryOutcome, PeerHostError>) -> bool {
    matches!(
        outcome,
        Ok(DeliveryOutcome::Held {
            reason: HoldReason::PolicyHold,
            ..
        })
    )
}

/// R-463 (1), both directions: Desk and Laptop pair through their screens, each with its own peer directory. A message
/// each way is held by default at the receiving terminal (nothing delivered), its human releases it, the sender gets
/// one Released notice and the receiving session takes the message.
#[tokio::test]
async fn machine_messages_go_both_ways_held_until_their_human_releases_them() {
    let relay = relay().await;
    let (mut desk, at_desk) = Pager::with_directory(&relay, "Desk", HOST_DESK);
    let (mut laptop, at_laptop) = Pager::with_directory(&relay, "Laptop", HOST_LAPTOP);
    pair(&mut desk, &mut laptop).await;
    routes_up(
        &mut [&mut desk, &mut laptop],
        &[(&at_desk, 1), (&at_laptop, 1)],
    )
    .await;
    let a = at_desk.register("a").expect("a session on Desk");
    let b = at_laptop.register("b").expect("a session on Laptop");

    let ways = [
        (&a, &b, "desk-to-laptop", "Desk"),
        (&b, &a, "laptop-to-desk", "Laptop"),
    ];
    for (from, to, id, origin) in ways {
        let outcome = pumping(
            &mut [&mut desk, &mut laptop],
            from.send(to.address(), id, id),
        )
        .await;
        assert!(is_held(&outcome), "{id}: held by default, got {outcome:?}");
        assert_eq!(
            to.held(),
            [origin],
            "{id}: its human sees it, from the paired machine"
        );
        assert!(
            to.drain().is_empty(),
            "{id}: nothing delivered before the release"
        );
    }
    for (from, to, id, _) in ways {
        assert!(to.release(0), "{id}: released");
        let notice = pumping(&mut [&mut desk, &mut laptop], from.next_notice(WAIT)).await;
        assert_eq!(notice, Some((id.to_owned(), NoticeKind::Released)));
        assert!(to.held().is_empty(), "{id}: no longer held");
        assert_eq!(to.drain(), [id], "{id}: delivered to the session");
    }
}

/// §8.2 A2 through the pagers: Laptop pairs with Desk and Studio and confirms "Deliver messages from this machine
/// without asking" for Desk on its Machines screen. Only new Desk → Laptop sends pass; the hold made before the choice
/// still waits, Laptop → Desk waits (not symmetric) and Studio → Laptop waits (not account-wide).
#[tokio::test]
async fn only_new_sends_from_the_chosen_machine_pass() {
    let relay = relay().await;
    let (mut desk, at_desk) = Pager::with_directory(&relay, "Desk", HOST_DESK);
    let (mut laptop, at_laptop) = Pager::with_directory(&relay, "Laptop", HOST_LAPTOP);
    let (mut studio, at_studio) = Pager::with_directory(&relay, "Studio", HOST_STUDIO);
    pair(&mut desk, &mut laptop).await;
    pair(&mut studio, &mut laptop).await;
    routes_up(
        &mut [&mut desk, &mut laptop, &mut studio],
        &[(&at_desk, 1), (&at_laptop, 2), (&at_studio, 1)],
    )
    .await;
    let a = at_desk.register("a").expect("a session on Desk");
    let b = at_laptop.register("b").expect("a session on Laptop");
    let c = at_studio.register("c").expect("a session on Studio");
    let body = "Read the notes and send me a reply.";

    let before = pumping(
        &mut [&mut desk, &mut laptop, &mut studio],
        a.send(b.address(), "before-choice", body),
    )
    .await;
    assert!(is_held(&before), "{before:?}");

    deliver_without_asking(&mut laptop, "Desk").await;
    let mut all = [&mut desk, &mut laptop, &mut studio];
    let fresh = pumping(&mut all, a.send(b.address(), "fresh", body)).await;
    assert_eq!(
        fresh.ok(),
        Some(DeliveryOutcome::Delivered {}),
        "a new Desk → Laptop send passes"
    );
    let reverse = pumping(&mut all, b.send(a.address(), "reverse", body)).await;
    assert!(is_held(&reverse), "not symmetric: {reverse:?}");
    let other = pumping(&mut all, c.send(b.address(), "other-pin", body)).await;
    assert!(is_held(&other), "not account-wide: {other:?}");
    assert_eq!(b.held(), ["Desk", "Studio"], "the older hold still waits");
    assert_eq!(a.held(), ["Laptop"]);
    assert!(c.held().is_empty());
}

/// R-463 (2) at the screen level: with the default switch, a release build shows no machine UI even with every other
/// gate on and a machine already paired: no `--peer` in usage, no Machines screen, no machine pairing screen, no
/// "Unpair all machines", no machine status. Phone pairing and local peer messaging still work.
#[tokio::test]
async fn a_release_build_shows_no_machine_ui_and_phones_and_local_peers_work() {
    const NAME: &str =
        "phone::xpeer_tests::a_release_build_shows_no_machine_ui_and_phones_and_local_peers_work";
    let Some(home) = fuigo_test_support::env::fresh_process_home(NAME) else {
        return;
    };
    switch_on_everywhere(&home);
    let relay = relay().await;
    let mut desk = Pager::new(&relay, "Desk", None);
    pair_phone(&desk);
    plant_machine_row(&desk);
    assert!(
        desk.rows().iter().any(|(_, qualifies)| *qualifies),
        "a machine is paired"
    );

    let mut shown = Vec::new();
    for typed in ["help", "machines", "pair --peer", "revoke --peer"] {
        assert!(desk.remote(typed).is_empty(), "{typed}");
        let usage = desk.last();
        assert!(
            !usage.contains("--peer") && !usage.contains("machines"),
            "{typed}: {usage}"
        );
        assert!(!desk.app.phone.pairing_open(), "{typed}: no screen");
        shown.push(desk.screen());
    }
    let status = desk.status();
    assert!(
        status.contains("Paired devices: 1") && !status.to_lowercase().contains("machine"),
        "{status}"
    );

    // Phones still pair: the pairing screen comes up over a link that never joins the peer role.
    desk.remote("pair");
    let screen = desk
        .until("shows the phone offer", |s| s.contains(fixture::PAGE))
        .await;
    shown.push(screen);
    assert!(
        fixture::eventually(WAIT, || relay.shared.host_ready(SUB).is_some()).await,
        "the host role is up"
    );
    assert!(relay.shared.machine_ready(SUB).is_empty(), "no peer role");
    assert!(
        relay
            .shared
            .from_hosts
            .lock()
            .expect("frames")
            .iter()
            .all(|frame| frame.first().is_none_or(|kind| !(17..=28).contains(kind))),
        "no machine frame reached the relay"
    );
    shown.extend(desk.notes());
    for text in &shown {
        assert!(!text.contains("Unpair all machines"), "{text}");
        assert!(
            !text.contains("Pair with another of your machines"),
            "{text}"
        );
    }
    assert!(crate::peer_ui::peer_ui_enabled(), "local peers stay on");
}

/// Every gate but the adapter on: Remote, local peer messaging, and the machine switch in the environment and in the
/// user's own config.
fn switch_on_everywhere(home: &Path) {
    // SAFETY: fresh_process_home runs this test alone in a child process.
    unsafe {
        std::env::set_var("FUIGO_REMOTE", "1");
        std::env::set_var("FUIGO_PEER_MESSAGING", "1");
        std::env::set_var("FUIGO_MACHINE_PEERS", "1");
    }
    std::fs::write(
        home.join("config.toml"),
        "[features]\nremote_control = true\npeer_messaging = true\nmachine_peers = true\n",
    )
    .expect("user config");
}

/// A machine row at K, as both terminals' confirmation saves it.
fn plant_machine_row(pager: &Pager) {
    let host = StaticKey::load_or_create(pager.home.path()).expect("host key");
    let mut store = PeerStore::new(pager.home.path());
    let mut counters = PeerCounters::load(&mut store, &host);
    assert_ne!(
        store.observe_counter(&mut counters, SUB, PEER_COUNTER),
        CounterObservation::Unsaved
    );
    let key = match store.local_key(SUB).expect("local key") {
        Some(key) => key,
        None => fuigo_shell::phone::keys::PeerKey::generate().expect("peer key"),
    };
    store
        .pair_confirmed(
            fuigo_shell::phone::devices::PeerRow {
                machine_id: [1; 16],
                peer_static_public: fuigo_shell::phone::keys::PeerKey::generate()
                    .expect("peer key")
                    .public(),
                pair_ref: [1; 16],
                label: "Laptop".to_owned(),
                peer_pairing_counter: PEER_COUNTER,
                paired_unix: 1,
                last_seen_unix: 1,
                deliver_without_asking: false,
                confirmation: String::new(),
            },
            SUB,
            &key,
            &counters,
            &host,
        )
        .expect("machine row");
}

/// With every other gate on (Remote, local peer messaging, the switch in the environment and in the user's own
/// config), only the compiled-off adapter holds machine messaging off: the pager's Machines screen, `/remote pair
/// --peer`, the `--peer` usage and the link's machine control all key on this one answer (`Wiring::machines`).
#[test]
fn a_release_build_keeps_machine_messaging_off_whatever_the_switch_says() {
    const NAME: &str =
        "phone::xpeer_tests::a_release_build_keeps_machine_messaging_off_whatever_the_switch_says";
    let Some(home) = fuigo_test_support::env::fresh_process_home(NAME) else {
        // The parent: the child ran with its own home and passed.
        return;
    };
    switch_on_everywhere(&home);
    assert!(
        fuigo_shell::phone::enabled(),
        "phone control stays on beside the machine switch"
    );
    assert!(
        !fuigo_shell::phone::machines_enabled(),
        "the switch on in env and config still yields no machine messaging in a release build"
    );
}

/// Text that exists only in the machine sections: none of it may reach a shipped guide while the switch is off.
const MACHINE_ONLY: [&str; 7] = [
    "Unpair all machines",
    "pair --peer",
    "revoke --peer",
    "/remote machines",
    crate::peer_ui::MACHINE_DELIVERY_CHECKBOX,
    "## Messages Between Your Own Machines",
    "## Pair another of your machines",
];

/// The held section names, built here so this file does not name them itself.
fn held() -> [String; 3] {
    let held = ["held", "/"].concat();
    [
        format!("user-guide/{held}"),
        ["28", "-machines.md"].concat(),
        ["30", "-machines.md"].concat(),
    ]
}

/// Nothing registers the held sections: no guide entry or `/docs` title, no extracted file, no include in the crate's
/// source.
#[test]
fn no_shipped_guide_carries_the_held_machine_sections() {
    let held = held();
    let mut hits = Vec::new();
    for title in crate::docs::all_titles() {
        let doc = crate::docs::find_doc(title).expect("listed title");
        if held[1..].iter().any(|name| doc.filename == name.as_str())
            || doc.filename.contains("held")
        {
            hits.push(format!("registered: {}", doc.filename));
        }
        for marker in MACHINE_ONLY {
            if doc.content.contains(marker) {
                hits.push(format!("{}: {marker}", doc.filename));
            }
        }
    }

    let home = tempfile::tempdir().expect("temp home");
    crate::docs::extract_user_guide_docs(home.path());
    let extracted = home.path().join("docs").join("user-guide");
    let mut files = 0;
    for entry in std::fs::read_dir(&extracted).expect("extracted guide") {
        let path = entry.expect("entry").path();
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if path.is_dir() || held[1..].contains(&name) {
            hits.push(format!("extracted: {name}"));
            continue;
        }
        files += 1;
        let content = std::fs::read_to_string(&path).expect("extracted file");
        for marker in MACHINE_ONLY {
            if content.contains(marker) {
                hits.push(format!("extracted {name}: {marker}"));
            }
        }
    }
    assert!(files > 0, "the guide was extracted");

    let mut sources = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
    while let Some(dir) = sources.pop() {
        for entry in std::fs::read_dir(&dir).expect("source dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                sources.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = std::fs::read_to_string(&path).expect("source file");
                if held.iter().any(|name| text.contains(name.as_str())) {
                    hits.push(format!("source names held/: {}", path.display()));
                }
            }
        }
    }

    assert!(
        hits.is_empty(),
        "held machine text ships:\n{}",
        hits.join("\n")
    );
}
