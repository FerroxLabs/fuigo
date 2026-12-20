//! REM/R3 extension (W-XPEER §§2.1, 2.2, 2.4, 8.2; R-452 (a), R-453): `/remote` machine status, the typed machine
//! revoke and the "Deliver messages from this machine without asking" choice on the machine store. The machine switch is
//! passed in through the wiring, as the link's `with_machines` does: production keeps it off until X3.

use super::*;
use crate::app::actions::Effect;
use crate::app::app_view::tests::test_app_with_agent;
use crossterm::event::{KeyCode, KeyModifiers};
use fuigo_shell::phone::devices::{
    CounterObservation, DAMAGED_PEERS_MESSAGE, Device, PeerCounters, PeerPin, PeerRow, PeerStore,
};
use fuigo_shell::phone::keys::PeerKey;

const SUB: uuid::Uuid = uuid::Uuid::from_u128(7);
const K: u64 = 5;

struct Login;

impl Account for Login {
    fn signed_in(&self) -> Option<uuid::Uuid> {
        Some(SUB)
    }

    fn live(&self, sub: uuid::Uuid) -> bool {
        sub == SUB
    }
}

struct Fake {
    home: PathBuf,
    machines: bool,
}

impl Wiring for Fake {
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
        "Desk".into()
    }

    fn account(&self, _: &Path) -> Arc<dyn Account> {
        Arc::new(Login)
    }

    fn link(&self, _: &Path, _: &str, _: Arc<AtomicBool>) -> Handle {
        panic!("nothing here opens a link");
    }

    fn offer_link(&self, _: &Offer) -> Option<String> {
        None
    }

    fn machines(&self) -> bool {
        self.machines
    }
}

struct Installed;

impl Drop for Installed {
    fn drop(&mut self) {
        TEST_WIRING.with(|wiring| *wiring.borrow_mut() = None);
    }
}

fn install(home: &Path, machines: bool) -> Installed {
    let fake: Arc<dyn Wiring> = Arc::new(Fake {
        home: home.to_owned(),
        machines,
    });
    TEST_WIRING.with(|wiring| *wiring.borrow_mut() = Some(fake));
    Installed
}

/// A phone paired at counter 1 under this machine's key.
fn pair_phone(home: &Path) {
    let host = StaticKey::load_or_create(home).unwrap();
    let mut counters = PairingCounters::default();
    assert_eq!(counters.observe(SUB, 1), CounterObservation::Increased);
    let public = StaticKey::from_bytes([9; 32]).public();
    let id = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key_id(&public));
    DeviceStore::new(home)
        .pair_confirmed(
            Device {
                sub: SUB,
                device_id: id,
                name: "Phone".into(),
                x25519_pub: public,
                pairing_counter: 1,
                paired_unix: 1,
                last_seen_unix: 1,
                push: None,
                confirmation: String::new(),
            },
            &counters,
            &host,
        )
        .unwrap();
}

/// A machine paired at K with pair reference `[n; 16]`, as both terminals' confirmation saves it.
fn pair_machine(home: &Path, n: u8, label: &str) {
    pair_machine_for(home, SUB, n, label);
}

fn pair_machine_for(home: &Path, sub: uuid::Uuid, n: u8, label: &str) {
    let host = StaticKey::load_or_create(home).unwrap();
    let mut store = PeerStore::new(home);
    let mut counters = PeerCounters::load(&mut store, &host);
    assert_ne!(
        store.observe_counter(&mut counters, sub, K),
        CounterObservation::Unsaved
    );
    let key = match store.local_key(sub).unwrap() {
        Some(key) => key,
        None => PeerKey::generate().unwrap(),
    };
    store
        .pair_confirmed(
            PeerRow {
                machine_id: [n; 16],
                peer_static_public: PeerKey::generate().unwrap().public(),
                pair_ref: [n; 16],
                label: label.to_owned(),
                peer_pairing_counter: K,
                paired_unix: 1,
                last_seen_unix: 1,
                deliver_without_asking: false,
                confirmation: String::new(),
            },
            sub,
            &key,
            &counters,
            &host,
        )
        .unwrap();
}

/// The machines that qualify now, as an authorization boundary reads them.
fn stored(home: &Path) -> Vec<PeerPin> {
    let host = StaticKey::read(home).unwrap();
    let mut store = PeerStore::new(home);
    let counters = PeerCounters::load(&mut store, &host);
    store.qualifying(SUB, &counters, &host)
}

fn phones(home: &Path) -> usize {
    let host = StaticKey::read(home).unwrap();
    DeviceStore::new(home).confirmed_devices(Some(&host)).len()
}

/// What the router does with `/remote`.
fn remote(app: &mut AppView, args: &str) -> Vec<Effect> {
    command(app, args)
}

/// Run the store writes as the effect task does, then hand the answer back as the event loop does.
fn run(app: &mut AppView, effects: Vec<Effect>) {
    for effect in effects {
        let Effect::PhoneMachines { home, write } = effect else {
            panic!("expected a machine store write, got {effect:?}");
        };
        machines_written(app, write_machines(&home, write));
    }
}

fn notes(app: &AppView) -> Vec<String> {
    let agent = &app.agents[&crate::app::agent::AgentId(0)];
    (0..agent.scrollback.len())
        .filter_map(|i| agent.scrollback.get(i))
        .filter_map(|entry| match &entry.block {
            crate::scrollback::block::RenderBlock::System(block) => Some(block.text.clone()),
            _ => None,
        })
        .collect()
}

fn last(app: &AppView) -> String {
    notes(app).last().cloned().unwrap_or_default()
}

fn press(app: &mut AppView, code: KeyCode) {
    key(app, KeyEvent::new(code, KeyModifiers::NONE));
}

fn screen(app: &AppView) -> String {
    app.phone
        .machines
        .as_ref()
        .map(|view| view.lines(&app.phone.machine_live()).join("\n"))
        .unwrap_or_default()
}

/// Every file under `root` with its length and modification time.
fn files(root: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
    let mut out = Vec::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            if meta.is_dir() {
                dirs.push(entry.path());
            }
            out.push((entry.path(), meta.len(), meta.modified().unwrap()));
        }
    }
    out.sort();
    out
}

fn hex(n: u8) -> String {
    fuigo_shell::leader::PairRef([n; 16]).to_string()
}

/// §8.2 "Default machine gate off before X3": with the switch off, `/remote` shows, advertises and writes nothing about
/// machines, even with machines paired and the store damaged; with it on, status and usage name them.
#[tokio::test]
async fn machine_ui_is_absent_with_the_switch_off() {
    let home = tempfile::tempdir().unwrap();
    pair_phone(home.path());
    pair_machine(home.path(), 1, "Laptop");
    let mut app = test_app_with_agent();

    let _off = install(home.path(), false);
    let before = files(home.path());
    remote(&mut app, "");
    let status = last(&app);
    assert!(status.contains("Paired devices: 1"), "{status}");
    assert!(!status.to_lowercase().contains("machine"), "{status}");
    assert!(
        ["online", "offline", "incompatible"]
            .iter()
            .all(|word| !status.contains(word)),
        "no live state read: {status}"
    );
    for typed in ["machines", "help", "revoke --peer"] {
        assert!(remote(&mut app, typed).is_empty());
        let usage = last(&app);
        assert_eq!(usage, USAGE, "{typed}");
        assert!(!usage.contains("--peer") && !usage.contains("machines"));
        assert!(!app.phone.pairing_open());
    }
    std::fs::write(
        home.path()
            .join(fuigo_config::REMOTE_PAIRING_DIR)
            .join("peers.json"),
        b"{",
    )
    .unwrap();
    let before_damage = files(home.path());
    remote(&mut app, "");
    assert!(!last(&app).contains(DAMAGED_PEERS_MESSAGE));
    assert_eq!(files(home.path()), before_damage, "nothing written");
    assert_ne!(before, before_damage);
    drop(_off);

    let _on = install(home.path(), true);
    remote(&mut app, "");
    assert!(last(&app).contains(DAMAGED_PEERS_MESSAGE), "{}", last(&app));
    remote(&mut app, "help");
    let usage = last(&app);
    assert!(
        usage.contains("machines") && usage.contains("revoke --peer <ref|all>"),
        "{usage}"
    );
    std::fs::remove_file(
        home.path()
            .join(fuigo_config::REMOTE_PAIRING_DIR)
            .join("peers.json"),
    )
    .unwrap();
    pair_machine(home.path(), 2, "Tower");
    remote(&mut app, "");
    assert!(last(&app).contains("Paired machines: 1"), "{}", last(&app));
}

/// §§2.1, 2.4, 8.2: a typed `/remote revoke --peer <ref|all>` removes local machine rows even with the switch off, off
/// the UI thread; phones stay paired, a damaged store goes with `all`, a malformed reference changes nothing.
#[tokio::test]
async fn typed_machine_revoke_works_with_the_switch_off_and_spares_phones() {
    let home = tempfile::tempdir().unwrap();
    pair_phone(home.path());
    pair_machine(home.path(), 1, "Laptop");
    pair_machine(home.path(), 2, "Tower");
    let mut app = test_app_with_agent();
    let _off = install(home.path(), false);

    for bad in [
        "--peer",
        "--peer xyz",
        "--peer 0123",
        &format!("--peer {}", hex(0xab).to_uppercase()),
    ] {
        assert!(
            remote(&mut app, &format!("revoke {bad}")).is_empty(),
            "{bad}"
        );
    }
    assert_eq!(stored(home.path()).len(), 2);

    let effects = remote(&mut app, &format!("revoke --peer {}", hex(1)));
    assert_eq!(effects.len(), 1);
    assert_eq!(
        stored(home.path()).len(),
        2,
        "nothing written on the UI thread"
    );
    run(&mut app, effects);
    assert_eq!(
        stored(home.path())
            .iter()
            .map(|pin| pin.pair_ref)
            .collect::<Vec<_>>(),
        vec![[2; 16]]
    );
    assert!(last(&app).contains(&hex(1)), "{}", last(&app));
    assert_eq!(phones(home.path()), 1);

    let effects = remote(&mut app, "revoke --peer all");
    run(&mut app, effects);
    assert!(stored(home.path()).is_empty());
    assert_eq!(phones(home.path()), 1, "phones keep working");

    let peers = home
        .path()
        .join(fuigo_config::REMOTE_PAIRING_DIR)
        .join("peers.json");
    std::fs::write(&peers, b"not json").unwrap();
    let effects = remote(&mut app, "revoke --peer all");
    run(&mut app, effects);
    assert!(!peers.exists(), "a damaged store is removed unread");
    assert_eq!(phones(home.path()), 1);
}

/// §§2.2, 2.3, R-444 (2): Machines lists label and full reference with the current choice; a damaged store says so and
/// points at Unpair all machines.
#[tokio::test]
async fn machines_screen_shows_each_pin_and_a_damaged_store() {
    let home = tempfile::tempdir().unwrap();
    pair_machine(home.path(), 1, "Laptop");
    let mut app = test_app_with_agent();
    let _on = install(home.path(), true);

    assert!(remote(&mut app, "machines").is_empty());
    assert!(app.phone.pairing_open());
    let shown = screen(&app);
    assert!(
        shown.contains("Laptop") && shown.contains(&hex(1)),
        "{shown}"
    );
    assert!(shown.contains("[ ]"), "{shown}");
    let area = Rect::new(0, 0, 120, 30);
    let mut buf = Buffer::empty(area);
    render(&app.phone, area, &mut buf);
    let drawn: String = buf.content().iter().map(|cell| cell.symbol()).collect();
    assert!(drawn.contains("Laptop"));
    press(&mut app, KeyCode::Esc);
    assert!(!app.phone.pairing_open());

    std::fs::write(
        home.path()
            .join(fuigo_config::REMOTE_PAIRING_DIR)
            .join("peers.json"),
        b"{",
    )
    .unwrap();
    remote(&mut app, "machines");
    assert!(!app.phone.pairing_open());
    let said = last(&app);
    assert!(
        said.contains(DAMAGED_PEERS_MESSAGE) && said.contains("/remote revoke --peer all"),
        "{said}"
    );
}

/// A2 with the real store (§§2.2, 8.2): the exact checkbox and warning are shown before the choice changes; only Enter
/// on that screen changes it; cancel and a stale screen change nothing; "on" is shown only after the durable save; a
/// failed save leaves it off.
#[tokio::test]
async fn delivery_choice_needs_the_shown_warning_and_a_key_confirmation() {
    let home = tempfile::tempdir().unwrap();
    pair_machine(home.path(), 1, "Laptop");
    let mut app = test_app_with_agent();
    let _on = install(home.path(), true);
    let choice = |enabled| crate::peer_ui::MachineChoice {
        pair: fuigo_shell::leader::PairRef([1; 16]),
        generation: K,
        enabled,
    };

    remote(&mut app, "machines");
    assert!(!screen(&app).contains(crate::peer_ui::MACHINE_DELIVERY_WARNING));
    // Typing or pasting text does nothing; Enter shows the choice and its warning; Esc goes back unchanged.
    press(&mut app, KeyCode::Char('y'));
    press(&mut app, KeyCode::Enter);
    let shown = screen(&app);
    assert!(shown.contains(&choice(false).checkbox()), "{shown}");
    assert!(
        shown.contains(crate::peer_ui::MACHINE_DELIVERY_WARNING),
        "{shown}"
    );
    assert!(app.pending_effects.is_empty());
    press(&mut app, KeyCode::Esc);
    assert!(app.phone.pairing_open());
    assert!(app.pending_effects.is_empty());
    assert!(!stored(home.path())[0].deliver_without_asking);

    // The key confirmation on the shown pin saves off the UI thread; the screen says on only after the save.
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Enter);
    let effects = std::mem::take(&mut app.pending_effects);
    assert_eq!(effects.len(), 1);
    assert!(screen(&app).contains(&choice(false).checkbox()));
    press(&mut app, KeyCode::Enter);
    assert!(app.pending_effects.is_empty(), "one save at a time");
    run(&mut app, effects);
    assert!(stored(home.path())[0].deliver_without_asking);
    assert!(
        screen(&app).contains(&choice(true).checkbox()),
        "{}",
        screen(&app)
    );

    // A screen that no longer matches the store (changed elsewhere) confirms nothing.
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Enter);
    {
        let host = StaticKey::read(home.path()).unwrap();
        let mut store = PeerStore::new(home.path());
        let counters = PeerCounters::load(&mut store, &host);
        let pin = store.qualifying(SUB, &counters, &host).remove(0);
        store
            .set_choice(SUB, &pin, &counters, &host, false)
            .unwrap();
    }
    press(&mut app, KeyCode::Enter);
    assert!(app.pending_effects.is_empty(), "stale confirmation");
    assert!(!stored(home.path())[0].deliver_without_asking);

    // A save that fails (the pairing went meanwhile) is reported and never shown as on.
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Esc);
    remote(&mut app, "machines");
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Enter);
    let effects = std::mem::take(&mut app.pending_effects);
    assert_eq!(effects.len(), 1);
    PeerStore::new(home.path()).revoke([1; 16]).unwrap();
    run(&mut app, effects);
    assert!(stored(home.path()).is_empty());
    assert!(!screen(&app).contains(&choice(true).checkbox()));
    assert!(screen(&app).contains("changed"), "{}", screen(&app));
}

// --- Machine pairing screens (W-XPEER §2.2, R-453 (2)) over the link's machine control, as X2b's link hands it out.

use fuigo_shell::phone::link::{AttemptEvent, MachineControl, PairCommand};
use fuigo_shell::phone::peer_pairing::{FAILED, PairingEvent, STOPPED};
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use tokio::sync::watch;

/// The test's end of the one link a pairing starts.
struct Ends {
    _status: watch::Sender<Status>,
    _events: mpsc::Sender<Event>,
    _sent: mpsc::Receiver<Outgoing>,
    _observed: watch::Sender<Option<(uuid::Uuid, u64)>>,
    commands: mpsc::Receiver<PairCommand>,
    pairing: mpsc::Sender<AttemptEvent>,
    online: watch::Sender<std::collections::BTreeSet<[u8; 16]>>,
    incompatible: watch::Sender<std::collections::BTreeSet<[u8; 16]>>,
}

/// Wiring whose link carries a machine control when `control` is set (the switch was on at its start).
struct Linking {
    home: PathBuf,
    control: bool,
    links: AtomicUsize,
    offer: Mutex<Option<Arc<AtomicBool>>>,
    ends: Mutex<Option<Ends>>,
}

impl Wiring for Linking {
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
        "Desk".into()
    }

    fn account(&self, _: &Path) -> Arc<dyn Account> {
        Arc::new(Login)
    }

    fn link(&self, _: &Path, _: &str, offer: Arc<AtomicBool>) -> Handle {
        self.links.fetch_add(1, Ordering::SeqCst);
        *self.offer.lock().unwrap() = Some(offer);
        let (status_tx, status) = watch::channel(Status::Connecting);
        let (events_tx, events) = mpsc::channel(8);
        let (send, sent) = mpsc::channel(8);
        let (observed_tx, observed) = watch::channel(None);
        let (commands_tx, commands) = mpsc::channel(8);
        let (pairing, pairing_rx) = mpsc::channel(8);
        let mut handle = Handle::detached(status, events, send, observed);
        let (online, online_rx) = watch::channel(Default::default());
        let (incompatible, incompatible_rx) = watch::channel(Default::default());
        handle.online = online_rx;
        handle.incompatible = incompatible_rx;
        if self.control {
            handle.machines = Some(MachineControl {
                commands: commands_tx,
                events: pairing_rx,
            });
        }
        *self.ends.lock().unwrap() = Some(Ends {
            _status: status_tx,
            _events: events_tx,
            _sent: sent,
            _observed: observed_tx,
            commands,
            pairing,
            online,
            incompatible,
        });
        handle
    }

    fn offer_link(&self, _: &Offer) -> Option<String> {
        None
    }

    fn machines(&self) -> bool {
        true
    }
}

impl Linking {
    fn links(&self) -> usize {
        self.links.load(Ordering::SeqCst)
    }

    fn offer_live(&self) -> bool {
        self.offer
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|live| live.load(Ordering::SeqCst))
    }

    fn command(&self) -> Option<PairCommand> {
        self.ends.lock().unwrap().as_mut()?.commands.try_recv().ok()
    }

    /// What the link says is online and incompatible now (R-461, R-460 (2)).
    fn set_live(&self, online: &[[u8; 16]], incompatible: &[[u8; 16]]) {
        let ends = self.ends.lock().unwrap();
        let ends = ends.as_ref().unwrap();
        ends.online.send_replace(online.iter().copied().collect());
        ends.incompatible
            .send_replace(incompatible.iter().copied().collect());
    }

    async fn event(&self, app: &mut AppView, attempt: u64, event: PairingEvent) {
        let pairing = self.ends.lock().unwrap().as_ref().unwrap().pairing.clone();
        pairing.send(AttemptEvent { attempt, event }).await.unwrap();
        settle(app).await;
    }
}

struct LinkingInstalled(Arc<Linking>);

impl Drop for LinkingInstalled {
    fn drop(&mut self) {
        TEST_WIRING.with(|wiring| *wiring.borrow_mut() = None);
    }
}

impl std::ops::Deref for LinkingInstalled {
    type Target = Linking;
    fn deref(&self) -> &Linking {
        &self.0
    }
}

fn install_linking(home: &Path, control: bool) -> LinkingInstalled {
    let fake = Arc::new(Linking {
        home: home.to_owned(),
        control,
        links: AtomicUsize::new(0),
        offer: Mutex::new(None),
        ends: Mutex::new(None),
    });
    let wiring: Arc<dyn Wiring> = fake.clone();
    TEST_WIRING.with(|slot| *slot.borrow_mut() = Some(wiring));
    LinkingInstalled(fake)
}

/// Run the event loop's Remote arm until it has been quiet for a moment.
async fn settle(app: &mut AppView) {
    while let Ok(wake) =
        tokio::time::timeout(Duration::from_millis(100), next(&mut app.phone)).await
    {
        on_wake(app, wake);
    }
}

fn pairing_screen(app: &AppView) -> String {
    app.phone
        .machine_pairing
        .as_ref()
        .map(|view| view.lines(unix_now()).join("\n"))
        .unwrap_or_default()
}

fn type_text(app: &mut AppView, text: &str) {
    for c in text.chars() {
        press(app, KeyCode::Char(c));
    }
}

/// §8.2: with the switch off `/remote pair --peer` is unknown: no screen, no link, no key.
#[tokio::test]
async fn machine_pairing_is_absent_with_the_switch_off() {
    let home = tempfile::tempdir().unwrap();
    let mut app = test_app_with_agent();
    let _off = install(home.path(), false);
    assert!(remote(&mut app, "pair --peer").is_empty());
    assert_eq!(last(&app), USAGE);
    assert!(!app.phone.pairing_open());
    assert!(!app.phone.running());
    assert!(!home.path().join(fuigo_config::REMOTE_PAIRING_DIR).exists());
}

/// A (§2.2 steps 1, 3, 5): Show offer starts the link and asks it for the offer; the paste is drawn; the warning, label
/// and fingerprint come before the typed code, which goes to the link exactly as typed; the engine's texts are shown.
#[tokio::test]
async fn show_offer_then_the_typed_code_drive_the_link_control() {
    let home = tempfile::tempdir().unwrap();
    let mut app = test_app_with_agent();
    let fake = install_linking(home.path(), true);

    remote(&mut app, "pair --peer");
    assert!(app.phone.pairing_open());
    assert!(pairing_screen(&app).contains("> Show offer"));
    assert_eq!(fake.links(), 0, "no link before a choice");
    press(&mut app, KeyCode::Enter);
    assert_eq!(fake.links(), 1);
    assert!(
        fake.offer_live(),
        "the link stays up until the link answers"
    );
    let Some(PairCommand::Offer(answer)) = fake.command() else {
        panic!("expected Offer");
    };
    answer
        .send(Ok((1, "fuigo-xpeer:OFFERBYTES".into())))
        .unwrap();
    settle(&mut app).await;
    let shown = pairing_screen(&app);
    assert!(
        shown.contains("fuigo-xpeer:OFFERBYTES") && shown.contains("expires in"),
        "{shown}"
    );

    fake.event(
        &mut app,
        1,
        PairingEvent::TypeCode {
            label: "Tower".into(),
            fingerprint: "ab12-cd34".into(),
        },
    )
    .await;
    let shown = pairing_screen(&app);
    assert!(
        shown.contains(super::super::pairing_view::MACHINE_PAIRING_WARNING),
        "{shown}"
    );
    assert!(
        shown.contains("Tower") && shown.contains("ab12-cd34"),
        "{shown}"
    );
    type_text(&mut app, "K7m2 x");
    press(&mut app, KeyCode::Enter);
    let Some(PairCommand::Code(code)) = fake.command() else {
        panic!("expected Code");
    };
    assert_eq!(&**code, b"K7m2 x");
    fake.event(&mut app, 1, PairingEvent::WrongCode { left: 2 })
        .await;
    assert!(pairing_screen(&app).contains("Wrong code. 2 tries left."));
    type_text(&mut app, "K7M2QX");
    press(&mut app, KeyCode::Enter);
    assert!(matches!(fake.command(), Some(PairCommand::Code(_))));
    fake.event(
        &mut app,
        1,
        PairingEvent::Paired {
            label: "Tower".into(),
            pair_ref: [3; 16],
        },
    )
    .await;
    let shown = pairing_screen(&app);
    assert!(
        shown.contains("Paired with \"Tower\"") && shown.contains(&hex(3)),
        "{shown}"
    );
    press(&mut app, KeyCode::Char('x'));
    assert!(!app.phone.pairing_open());
    settle(&mut app).await;
    assert!(
        app.phone.running(),
        "a paired machine keeps Remote up (R-464 (1))"
    );
}

/// R-464 (1): on a host with no phone, a failed machine pairing closes the Remote it started; a successful one keeps it
/// up (as a paired phone does), so the new machine's route comes up without `/remote on`. Esc is covered by
/// `esc_cancels_the_attempt_and_refusals_are_shown`.
#[tokio::test]
async fn a_machine_pairing_keeps_remote_up_only_when_it_succeeds() {
    let home = tempfile::tempdir().unwrap();
    let mut app = test_app_with_agent();
    let fake = install_linking(home.path(), true);
    let offer = |app: &mut AppView, attempt: u64| {
        remote(app, "pair --peer");
        press(app, KeyCode::Enter);
        let Some(PairCommand::Offer(answer)) = fake.command() else {
            panic!("expected Offer");
        };
        answer
            .send(Ok((attempt, "fuigo-xpeer:OFFER".into())))
            .unwrap();
    };

    offer(&mut app, 1);
    settle(&mut app).await;
    fake.event(&mut app, 1, PairingEvent::Failed(FAILED)).await;
    assert!(pairing_screen(&app).contains(FAILED));
    press(&mut app, KeyCode::Enter);
    assert!(!app.phone.pairing_open());
    settle(&mut app).await;
    assert!(!app.phone.running(), "a failed attempt closes Remote");

    offer(&mut app, 2);
    settle(&mut app).await;
    fake.event(
        &mut app,
        2,
        PairingEvent::Paired {
            label: "Tower".into(),
            pair_ref: [3; 16],
        },
    )
    .await;
    press(&mut app, KeyCode::Char('x'));
    assert!(!app.phone.pairing_open());
    settle(&mut app).await;
    assert!(app.phone.running(), "a paired machine keeps Remote up");
    assert_eq!(fake.links(), 2, "the link of the pairing stays");
}

/// B (§2.2 steps 1, 3, 5): Enter offer takes the paste as hidden input and sends nothing before Enter; consent is asked
/// after the warning; the code is shown for the other machine; an engine failure shows its fixed text.
#[tokio::test]
async fn enter_offer_is_hidden_then_consent_and_the_code_are_shown() {
    let home = tempfile::tempdir().unwrap();
    let mut app = test_app_with_agent();
    let fake = install_linking(home.path(), true);

    remote(&mut app, "pair --peer");
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter);
    type_text(&mut app, "fuigo-xpeer:SECRET");
    let shown = pairing_screen(&app);
    assert!(!shown.contains("SECRET"), "{shown}");
    assert!(shown.contains("Received: 18 characters"), "{shown}");
    assert_eq!(fake.links(), 0, "nothing sent before Enter");
    press(&mut app, KeyCode::Enter);
    let Some(PairCommand::Enter(paste, answer)) = fake.command() else {
        panic!("expected Enter");
    };
    assert_eq!(paste.as_str(), "fuigo-xpeer:SECRET");
    assert!(!pairing_screen(&app).contains("SECRET"));
    answer.send(Ok(1)).unwrap();
    settle(&mut app).await;

    fake.event(
        &mut app,
        1,
        PairingEvent::AskConsent {
            label: "Laptop".into(),
            fingerprint: "ef56".into(),
        },
    )
    .await;
    let shown = pairing_screen(&app);
    assert!(
        shown.contains(super::super::pairing_view::MACHINE_PAIRING_WARNING),
        "{shown}"
    );
    assert!(shown.contains("Laptop") && shown.contains("ef56"));
    assert!(fake.command().is_none(), "consent waits for the user");
    press(&mut app, KeyCode::Enter);
    assert!(matches!(fake.command(), Some(PairCommand::Consent)));
    fake.event(&mut app, 1, PairingEvent::ShowCode("K7M2QX".into()))
        .await;
    assert!(
        pairing_screen(&app).contains("Type this code on \"Laptop\": K7M2QX"),
        "{}",
        pairing_screen(&app)
    );
    fake.event(&mut app, 1, PairingEvent::Failed(STOPPED)).await;
    assert!(pairing_screen(&app).contains(STOPPED));
}

/// Esc during an attempt cancels it at the link; a refused offer shows the link's reason; a link started before the
/// switch was on has no control and says how to restart it.
#[tokio::test]
async fn esc_cancels_the_attempt_and_refusals_are_shown() {
    let home = tempfile::tempdir().unwrap();
    let mut app = test_app_with_agent();
    let fake = install_linking(home.path(), true);

    remote(&mut app, "pair --peer");
    press(&mut app, KeyCode::Enter);
    assert!(matches!(fake.command(), Some(PairCommand::Offer(_))));
    press(&mut app, KeyCode::Esc);
    assert!(matches!(fake.command(), Some(PairCommand::Cancel)));
    assert!(!app.phone.pairing_open());
    settle(&mut app).await;
    assert!(!app.phone.running());

    remote(&mut app, "pair --peer");
    press(&mut app, KeyCode::Enter);
    let Some(PairCommand::Offer(answer)) = fake.command() else {
        panic!("expected Offer");
    };
    answer.send(Err(DAMAGED_PEERS_MESSAGE.into())).unwrap();
    settle(&mut app).await;
    assert!(pairing_screen(&app).contains(DAMAGED_PEERS_MESSAGE));
    press(&mut app, KeyCode::Enter);
    assert!(!app.phone.pairing_open());
    settle(&mut app).await;

    remote(&mut app, "pair --peer");
    press(&mut app, KeyCode::Enter);
    let Some(PairCommand::Offer(answer)) = fake.command() else {
        panic!("expected Offer");
    };
    drop(answer);
    settle(&mut app).await;
    assert!(pairing_screen(&app).contains(FAILED));
    press(&mut app, KeyCode::Esc);
    settle(&mut app).await;
    drop(fake);

    let _old = install_linking(home.path(), false);
    remote(&mut app, "pair --peer");
    press(&mut app, KeyCode::Enter);
    assert!(pairing_screen(&app).contains(MACHINES_RESTART));
}

/// R-456 (2): on a link that outlives the attempt (a phone is paired), only the events of the attempt the screen shows
/// reach it. A cancelled attempt's "Pairing cancelled.", early or late, never reaches the next screen, whether Esc came
/// before or after the link's answer; the screen's own attempt still shows its events.
#[tokio::test]
async fn a_cancelled_attempt_never_reaches_the_next_screen() {
    use fuigo_shell::phone::peer_pairing::CANCELLED;
    let home = tempfile::tempdir().unwrap();
    pair_phone(home.path());
    let mut app = test_app_with_agent();
    let fake = install_linking(home.path(), true);
    let offer = |app: &mut AppView| {
        remote(app, "pair --peer");
        press(app, KeyCode::Enter);
        let Some(PairCommand::Offer(answer)) = fake.command() else {
            panic!("expected Offer");
        };
        answer
    };

    offer(&mut app)
        .send(Ok((1, "fuigo-xpeer:FIRST".into())))
        .unwrap();
    settle(&mut app).await;
    press(&mut app, KeyCode::Esc);
    assert!(matches!(fake.command(), Some(PairCommand::Cancel)));
    assert!(app.phone.running(), "the phone's link stays");

    let answer = offer(&mut app);
    fake.event(&mut app, 1, PairingEvent::Failed(CANCELLED))
        .await;
    answer.send(Ok((2, "fuigo-xpeer:SECOND".into()))).unwrap();
    settle(&mut app).await;
    fake.event(&mut app, 1, PairingEvent::Failed(CANCELLED))
        .await;
    let shown = pairing_screen(&app);
    assert!(
        shown.contains("fuigo-xpeer:SECOND") && !shown.contains(CANCELLED),
        "{shown}"
    );
    fake.event(
        &mut app,
        2,
        PairingEvent::TypeCode {
            label: "Tower".into(),
            fingerprint: "ab12".into(),
        },
    )
    .await;
    assert!(pairing_screen(&app).contains("Tower"));

    // Esc before the answer: the attempt the link began anyway never reaches the next screen.
    press(&mut app, KeyCode::Esc);
    assert!(matches!(fake.command(), Some(PairCommand::Cancel)));
    let begun = offer(&mut app);
    press(&mut app, KeyCode::Esc);
    assert!(matches!(fake.command(), Some(PairCommand::Cancel)));
    let _ = begun.send(Ok((3, "fuigo-xpeer:BEGUN".into())));
    let answer = offer(&mut app);
    fake.event(&mut app, 3, PairingEvent::Failed(CANCELLED))
        .await;
    fake.event(&mut app, 2, PairingEvent::Failed(CANCELLED))
        .await;
    answer.send(Ok((4, "fuigo-xpeer:FOURTH".into()))).unwrap();
    settle(&mut app).await;
    fake.event(&mut app, 3, PairingEvent::Failed(CANCELLED))
        .await;
    let shown = pairing_screen(&app);
    assert!(
        shown.contains("fuigo-xpeer:FOURTH") && !shown.contains(CANCELLED),
        "{shown}"
    );
    fake.event(&mut app, 4, PairingEvent::Failed(CANCELLED))
        .await;
    assert!(pairing_screen(&app).contains(CANCELLED));
}

/// Review N2: Esc always cancels the attempt on the link, even when the link's command queue is full at that moment.
#[tokio::test]
async fn esc_cancels_the_attempt_even_with_a_full_command_queue() {
    let home = tempfile::tempdir().unwrap();
    pair_phone(home.path());
    let mut app = test_app_with_agent();
    let fake = install_linking(home.path(), true);
    // Four Offer + Cancel pairs fill the queue of eight; one taken leaves room for the fifth Offer only.
    for round in 0..5 {
        if round == 4 {
            assert!(matches!(fake.command(), Some(PairCommand::Offer(_))));
        }
        remote(&mut app, "pair --peer");
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Esc);
        assert!(!app.phone.pairing_open());
    }
    let mut cancels = 0;
    for _ in 0..20 {
        tokio::task::yield_now().await;
        while let Some(command) = fake.command() {
            cancels += usize::from(matches!(command, PairCommand::Cancel));
        }
    }
    assert_eq!(cancels, 5, "every Esc reached the link");
    assert_eq!(fake.links(), 1);
}

/// R-456 (3): a bracketed (or key-coalesced) paste reaches the hidden Enter-offer input only, and only while it is the
/// focused stage; it is never drawn, never submits by itself (a trailing newline is dropped) and reaches nothing else.
#[tokio::test]
async fn a_paste_reaches_only_the_hidden_enter_offer_input() {
    let home = tempfile::tempdir().unwrap();
    pair_machine(home.path(), 1, "Laptop");
    let mut app = test_app_with_agent();
    let fake = install_linking(home.path(), true);
    let paste = |app: &mut AppView, text: &str| {
        app.handle_input(&crossterm::event::Event::Paste(text.to_owned()));
    };
    let composer = |app: &AppView| {
        app.agents[&crate::app::agent::AgentId(0)]
            .prompt
            .text()
            .to_owned()
    };

    remote(&mut app, "machines");
    paste(&mut app, "fuigo-xpeer:MACHINES");
    assert!(!screen(&app).contains("MACHINES"));
    press(&mut app, KeyCode::Esc);

    remote(&mut app, "pair --peer");
    paste(&mut app, "fuigo-xpeer:CHOOSE");
    assert!(pairing_screen(&app).contains("> Show offer"));
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter);
    paste(&mut app, "fuigo-xpeer:SECRET\n");
    let shown = pairing_screen(&app);
    assert!(shown.contains("Received: 18 characters"), "{shown}");
    assert!(!shown.contains("SECRET"), "{shown}");
    assert_eq!(fake.links(), 0, "a paste never submits");
    assert!(fake.command().is_none());
    press(&mut app, KeyCode::Enter);
    let Some(PairCommand::Enter(sent, answer)) = fake.command() else {
        panic!("expected Enter");
    };
    assert_eq!(sent.as_str(), "fuigo-xpeer:SECRET");
    answer.send(Ok(1)).unwrap();
    settle(&mut app).await;
    fake.event(
        &mut app,
        1,
        PairingEvent::AskConsent {
            label: "Tower".into(),
            fingerprint: "ab12".into(),
        },
    )
    .await;
    paste(&mut app, "\r");
    assert!(fake.command().is_none(), "a paste never consents");
    press(&mut app, KeyCode::Esc);
    assert!(matches!(fake.command(), Some(PairCommand::Cancel)));
    settle(&mut app).await;

    remote(&mut app, "pair --peer");
    press(&mut app, KeyCode::Enter);
    let Some(PairCommand::Offer(answer)) = fake.command() else {
        panic!("expected Offer");
    };
    answer.send(Ok((2, "fuigo-xpeer:OFFER".into()))).unwrap();
    settle(&mut app).await;
    fake.event(
        &mut app,
        2,
        PairingEvent::TypeCode {
            label: "Tower".into(),
            fingerprint: "ab12".into(),
        },
    )
    .await;
    paste(&mut app, "K7M2QX");
    assert!(
        !pairing_screen(&app).contains("K7M2QX"),
        "the code is typed, never pasted"
    );
    press(&mut app, KeyCode::Enter);
    let Some(PairCommand::Code(code)) = fake.command() else {
        panic!("expected Code");
    };
    assert!(code.is_empty());
    press(&mut app, KeyCode::Esc);
    assert!(matches!(fake.command(), Some(PairCommand::Cancel)));
    settle(&mut app).await;

    assert!(!app.phone.pairing_open());
    assert_eq!(
        composer(&app),
        "",
        "nothing pasted on a pairing screen reaches the composer"
    );
    let notes = notes(&app).join("\n");
    assert!(!notes.contains("SECRET") && !notes.contains("CHOOSE") && !notes.contains("MACHINES"));
}

/// A saved row this machine's key no longer confirms, as a crash or a lost acknowledgement can leave one (§2.2).
fn unconfirm(home: &Path, n: u8) {
    use base64::Engine as _;
    let path = home
        .join(fuigo_config::REMOTE_PAIRING_DIR)
        .join("peers.json");
    let mut file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for row in file["peers"].as_array_mut().unwrap() {
        if row["pair_ref"]
            == serde_json::json!(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([n; 16]))
        {
            row["confirmation"] = serde_json::json!("");
        }
    }
    std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
}

/// R-456 (5), §2.2 "Remove incomplete rows and start over": Machines shows a row that does not qualify as "Pairing
/// incomplete", never offers its delivery choice, and removes that row alone; status counts it apart.
#[tokio::test]
async fn an_incomplete_row_is_shown_and_removed_on_its_own() {
    let home = tempfile::tempdir().unwrap();
    pair_phone(home.path());
    pair_machine(home.path(), 1, "Laptop");
    pair_machine(home.path(), 2, "Tower");
    unconfirm(home.path(), 2);
    let mut app = test_app_with_agent();
    let _on = install(home.path(), true);

    remote(&mut app, "");
    assert!(
        notes(&app)
            .join("\n")
            .contains("Paired machines: 1, 1 incomplete"),
        "{}",
        notes(&app).join("\n")
    );
    remote(&mut app, "machines");
    let shown = screen(&app);
    let line = |shown: &str, name: &str| {
        shown
            .lines()
            .find(|line| line.contains(name))
            .unwrap_or_default()
            .to_owned()
    };
    assert!(line(&shown, "Laptop").contains("[ ]"), "{shown}");
    assert!(
        line(&shown, "Tower").contains("Pairing incomplete")
            && line(&shown, "Tower").contains(&hex(2)),
        "{shown}"
    );

    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter);
    let shown = screen(&app);
    assert!(shown.contains("Enter removes it here"), "{shown}");
    assert!(
        !shown.contains(crate::peer_ui::MACHINE_DELIVERY_WARNING),
        "{shown}"
    );
    assert!(app.pending_effects.is_empty());
    press(&mut app, KeyCode::Esc);
    assert!(app.pending_effects.is_empty(), "Esc keeps it");
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Enter);
    let effects = std::mem::take(&mut app.pending_effects);
    assert_eq!(effects.len(), 1);
    run(&mut app, effects);
    let shown = screen(&app);
    assert!(
        !shown.contains("Tower") && line(&shown, "Laptop").contains("[ ]"),
        "{shown}"
    );
    assert_eq!(stored(home.path()).len(), 1, "the confirmed pairing stays");
    let file = std::fs::read_to_string(
        home.path()
            .join(fuigo_config::REMOTE_PAIRING_DIR)
            .join("peers.json"),
    )
    .unwrap();
    assert!(!file.contains("Tower"));
}

/// R-456 (2): after a Murage account switch, `/remote revoke --peer all` clears the other account's machine store whole
/// (its local key too), so pairing as the signed-in account no longer ends on "clear local pairings first"; the same
/// account's store keeps its key. Typed with the switch off; phones are untouched.
#[tokio::test]
async fn revoke_all_clears_another_accounts_machine_store() {
    let home = tempfile::tempdir().unwrap();
    pair_phone(home.path());
    let other = uuid::Uuid::from_u128(8);
    pair_machine_for(home.path(), other, 1, "Old");
    let mut app = test_app_with_agent();
    let _off = install(home.path(), false);
    let store = PeerStore::new(home.path());
    assert_eq!(store.subject().unwrap(), Some(other));

    let effects = remote(&mut app, "revoke --peer all");
    assert_eq!(
        store.subject().unwrap(),
        Some(other),
        "nothing written on the UI thread"
    );
    run(&mut app, effects);
    assert_eq!(store.subject().unwrap(), None, "{}", last(&app));
    assert_eq!(phones(home.path()), 1);

    pair_machine(home.path(), 2, "New");
    let effects = remote(&mut app, "revoke --peer all");
    run(&mut app, effects);
    assert!(stored(home.path()).is_empty());
    assert_eq!(
        store.subject().unwrap(),
        Some(SUB),
        "the same account keeps its key"
    );
}

/// R-456 (6), R-460 (2): Machines and `/remote` status show each complete pairing online, offline or incompatible from
/// the link's live sets, read when drawn (a change after the screen opened shows); an incompatible row carries the
/// update guidance; with no link every row is offline.
#[tokio::test]
async fn machines_show_online_offline_and_incompatible_from_the_link() {
    let home = tempfile::tempdir().unwrap();
    pair_phone(home.path());
    pair_machine(home.path(), 1, "Laptop");
    pair_machine(home.path(), 2, "Tower");
    let mut app = test_app_with_agent();
    let fake = install_linking(home.path(), false);
    let row = |text: &str, name: &str| {
        text.lines()
            .find(|line| line.contains(name))
            .unwrap_or_default()
            .to_owned()
    };
    let guidance = fuigo_shell::phone::peer::UPDATE_GUIDANCE;

    remote(&mut app, "");
    let status = last(&app);
    assert!(
        row(&status, "Laptop").ends_with(": offline")
            && row(&status, "Tower").ends_with(": offline"),
        "no link: {status}"
    );

    remote(&mut app, "on");
    assert_eq!(fake.links(), 1);
    remote(&mut app, "machines");
    assert!(
        row(&screen(&app), "Laptop").ends_with("  offline"),
        "{}",
        screen(&app)
    );
    fake.set_live(&[[1; 16]], &[[2; 16]]);
    let shown = screen(&app);
    assert!(row(&shown, "Laptop").ends_with("  online"), "{shown}");
    assert!(row(&shown, "Tower").ends_with("  incompatible"), "{shown}");
    assert_eq!(shown.matches(guidance).count(), 1, "{shown}");
    let area = Rect::new(0, 0, 160, 30);
    let mut buf = Buffer::empty(area);
    render(&app.phone, area, &mut buf);
    let drawn: String = buf.content().iter().map(|cell| cell.symbol()).collect();
    assert!(drawn.contains("incompatible"));
    press(&mut app, KeyCode::Esc);

    remote(&mut app, "");
    let status = last(&app);
    assert!(row(&status, "Laptop").ends_with(": online"), "{status}");
    assert!(
        row(&status, "Tower").ends_with(": incompatible"),
        "{status}"
    );
    assert_eq!(status.matches(guidance).count(), 1, "{status}");
}

/// R-462 (d): with only machines paired, `/remote on` (and auto-connect: the same `connect`) starts the link when the
/// machine switch is on; with the switch off nothing changes (no link, "No phone is paired"); an incomplete machine row
/// alone starts nothing (the link would not run for it).
#[tokio::test]
async fn remote_on_connects_for_a_paired_machine_only_with_the_switch_on() {
    let home = tempfile::tempdir().unwrap();
    pair_machine(home.path(), 1, "Laptop");
    pair_machine(home.path(), 2, "Tower");
    unconfirm(home.path(), 2);
    let mut app = test_app_with_agent();
    {
        // This wiring panics if a link opens.
        let _off = install(home.path(), false);
        remote(&mut app, "on");
        assert!(last(&app).contains("No phone is paired"), "{}", last(&app));
        assert!(app.phone.remote.is_none());
    }
    let incomplete = tempfile::tempdir().unwrap();
    pair_machine(incomplete.path(), 3, "Spare");
    unconfirm(incomplete.path(), 3);
    {
        let fake = install_linking(incomplete.path(), true);
        remote(&mut app, "on");
        assert_eq!(fake.links(), 0, "{}", last(&app));
    }
    let fake = install_linking(home.path(), true);
    remote(&mut app, "on");
    assert_eq!(fake.links(), 1, "{}", last(&app));
    assert!(last(&app).contains("Connecting"), "{}", last(&app));
}
