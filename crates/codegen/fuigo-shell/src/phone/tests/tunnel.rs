//! The host tunnel layer against a phone built from the same Noise and chunk code (`W-REMOTE-WIRE.md` "Offer and
//! Noise", "Transport and messages"). Every refusal the wire names has its own test.

use std::time::{Duration, Instant};

use base64::Engine as _;
use sha2::{Digest as _, Sha256};

use super::*;
use crate::phone::devices::{CounterObservation, DeviceStore, PairingCounters};
use crate::phone::frame::{Fragmenter, Reassembler};

const ME: Endpoint = [5; 8];
const PHONE: Endpoint = [9; 8];
const OTHER: Endpoint = [10; 8];
const NOW: u64 = 1_800_000_000;
const PAGE: &str = "https://remote-page.test";
const RELAY: &str = "wss://remote.murage.ai/v1/remote/ws";
const SESSION: [u8; 32] = [3; 32];

fn key(label: &str) -> StaticKey {
    StaticKey::from_bytes(Sha256::digest(format!("fuigo-remote/1/test/{label}")).into())
}

fn device_id(label: &str) -> DeviceId {
    crate::phone::keys::key_id(&key(label).public())
}

/// The pager's side of the store: paired keys from `devices.json`, at the counter it observed.
struct Store {
    _home: tempfile::TempDir,
    store: DeviceStore,
    counters: PairingCounters,
    sub: uuid::Uuid,
    host: StaticKey,
    closed: bool,
    /// The device was removed or Remote switched off after its KK.
    denied: bool,
}

impl Store {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let store = DeviceStore::new(home.path());
        let mut counters = PairingCounters::default();
        let sub = uuid::Uuid::from_u128(42);
        assert_eq!(counters.observe(sub, 7), CounterObservation::Increased);
        Self {
            _home: home,
            store,
            counters,
            sub,
            host: key("host"),
            closed: false,
            denied: false,
        }
    }
}

impl Keys for Store {
    fn kk_key(&mut self, device: &DeviceId) -> KnownDevice {
        if self.closed {
            return KnownDevice::Closed;
        }
        match self
            .store
            .paired_key(self.sub, device, &self.counters, &self.host)
        {
            Some(key) => KnownDevice::Paired(key),
            None => KnownDevice::Unknown,
        }
    }

    fn permits(&mut self, _device: &DeviceId) -> bool {
        !self.denied
    }
}

fn host() -> Host {
    let mut host = Host::new(key("host"));
    assert!(host.ready(ME).is_empty());
    host
}

fn frames(out: &[Output]) -> Vec<(u8, Endpoint, Vec<u8>)> {
    out.iter()
        .filter_map(|output| match output {
            Output::Frame { kind, to, payload } => Some((*kind, *to, payload.clone())),
            _ => None,
        })
        .collect()
}

/// The only frame in `out`.
fn one(out: &[Output], what: &str) -> (u8, Endpoint, Vec<u8>) {
    let mut sent = frames(out);
    assert_eq!(sent.len(), 1, "{what}: {out:?}");
    sent.remove(0)
}

fn events(out: Vec<Output>) -> Vec<Output> {
    out.into_iter()
        .filter(|output| !matches!(output, Output::Frame { .. }))
        .collect()
}

/// One end of an established transport, as the phone runs it.
struct Peer {
    transport: Transport,
    send: Fragmenter,
    receive: Reassembler,
}

impl Peer {
    fn new(transport: Transport) -> Self {
        Self {
            transport,
            send: Fragmenter::default(),
            receive: Reassembler::default(),
        }
    }

    fn seal(&mut self, message: &[u8]) -> Vec<Vec<u8>> {
        self.send
            .message(message)
            .unwrap()
            .iter()
            .map(|chunk| self.transport.encrypt(chunk).unwrap())
            .collect()
    }

    fn open(&mut self, cipher: &[u8]) -> Option<Vec<u8>> {
        let plain = self.transport.decrypt(cipher).ok()?;
        self.receive.chunk(Instant::now(), &plain).ok()?
    }
}

/// The offer as the phone reads it from the QR.
fn scanned(host: &mut Host, store: &Store) -> Offer {
    let offer = host
        .offer(NOW, store.sub, 7, "Desk".into())
        .unwrap()
        .link_with_pins(PAGE, RELAY)
        .unwrap();
    Offer::from_link_with_pins(&offer, PAGE, RELAY, NOW).unwrap()
}

fn ik1(phone: &str, offer: &Offer) -> (Handshake, Vec<u8>) {
    let mut handshake = Handshake::pairing(&key(phone), offer, true).unwrap();
    let mut payload = offer.id.to_vec();
    payload.extend(handshake.write().unwrap());
    (handshake, payload)
}

/// IK1, IK2 and `hello`: the host asks for the code; returns the phone's IK transport and the code it shows.
fn prove(host: &mut Host, store: &mut Store, offer: &Offer) -> (Peer, [u8; 6]) {
    let (mut handshake, payload) = ik1("phone", offer);
    let out = host.peer(NOW, Instant::now(), 10, PHONE, &payload, store);
    let (ik2_kind, ik2_to, ik2) = one(&out, "IK2 to the phone");
    assert_eq!((ik2_kind, ik2_to), (11, PHONE));
    assert_eq!(ik2[..16], offer.id);
    handshake.read(&ik2[16..]).unwrap();
    let (transport, _, code) = handshake.finish().unwrap();
    let mut phone = Peer::new(transport);
    let hello = phone.seal(br#"{"op":"hello","device_name":"Phone"}"#);
    let out = host.peer(NOW, Instant::now(), 12, PHONE, &hello[0], store);
    assert_eq!(
        out,
        vec![Output::AskCode {
            device_name: "Phone".into()
        }]
    );
    (phone, code.unwrap().shown())
}

fn pair(host: &mut Host, store: &mut Store) -> Peer {
    let offer = scanned(host, store);
    let (mut phone, code) = prove(host, store, &offer);
    let out = host.confirm(NOW, &code, &store.store, &store.counters);
    let (paired_kind, paired_to, paired) = one(&out, "paired over IK");
    assert_eq!((paired_kind, paired_to), (12, PHONE));
    assert_eq!(
        phone.open(&paired).as_deref(),
        Some(&br#"{"op":"paired"}"#[..])
    );
    assert_eq!(
        events(out),
        vec![Output::Paired {
            device_name: "Phone".into()
        }]
    );
    phone
}

fn kk1(phone: &str, from_key: &StaticKey) -> (Handshake, Vec<u8>) {
    let mut handshake = Handshake::paired(&key(phone), &from_key.public(), true).unwrap();
    let mut payload = device_id(phone).to_vec();
    payload.extend(SESSION);
    payload.extend(handshake.write().unwrap());
    (handshake, payload)
}

/// KK and both `version` messages: an open tunnel from `from`.
fn connect(host: &mut Host, store: &mut Store, from: Endpoint) -> Peer {
    let (mut handshake, payload) = kk1("phone", &key("host"));
    let out = host.peer(NOW, Instant::now(), 13, from, &payload, store);
    let (kk2_kind, to, kk2) = one(&out, "KK2");
    assert_eq!(kk2_kind, 14);
    assert_eq!(to, from);
    handshake.read(&kk2).unwrap();
    let mut phone = Peer::new(handshake.finish().unwrap().0);
    let version = phone.seal(br#"{"op":"version","v":1}"#);
    let out = host.peer(NOW, Instant::now(), 15, from, &version[0], store);
    let (reply_kind, _, reply) = one(&out, "version back");
    assert_eq!(reply_kind, 15);
    assert_eq!(
        phone.open(&reply).as_deref(),
        Some(&br#"{"op":"version","v":1}"#[..])
    );
    assert_eq!(
        events(out),
        vec![Output::Opened {
            device: device_id("phone"),
            from,
            session: SESSION,
        }]
    );
    phone
}

fn deliver(host: &mut Host, store: &mut Store, from: Endpoint, ciphers: &[Vec<u8>]) -> Vec<Output> {
    ciphers
        .iter()
        .flat_map(|cipher| host.peer(NOW, Instant::now(), 15, from, cipher, store))
        .collect()
}

fn message(bytes: &[u8], from: Endpoint) -> Output {
    Output::Message {
        device: device_id("phone"),
        from,
        bytes: bytes.to_vec(),
    }
}

/// Offer, proof, a wrong code, the right code, `paired` only after the save, then KK, `version` and verbs both ways.
/// The used offer is never accepted again.
#[test]
fn a_phone_pairs_then_opens_a_tunnel_and_exchanges_messages() {
    let mut store = Store::new();
    let mut host = host();
    let offer = scanned(&mut host, &store);
    let (mut ik_phone, code) = prove(&mut host, &mut store, &offer);
    assert!(
        store.store.devices().is_empty(),
        "nothing saved before the code"
    );
    let wrong = if code[0] == b'0' { b"1" } else { b"0" };
    let mut typed = code;
    typed[0] = wrong[0];
    let out = host.confirm(NOW, &typed, &store.store, &store.counters);
    assert_eq!(out, vec![Output::WrongCode { left: 2 }]);
    let out = host.confirm(NOW, &code, &store.store, &store.counters);
    let (paired_kind, paired_to, paired) = one(&out, "paired");
    assert_eq!((paired_kind, paired_to), (12, PHONE));
    assert_eq!(
        ik_phone.open(&paired).as_deref(),
        Some(&br#"{"op":"paired"}"#[..])
    );
    assert_eq!(store.store.devices().len(), 1);
    assert!(!host.offer_pending());
    // The same offer again: no answer at all.
    let (_, again) = ik1("phone", &offer);
    assert!(
        host.peer(NOW, Instant::now(), 10, PHONE, &again, &mut store)
            .is_empty()
    );

    let mut phone = connect(&mut host, &mut store, PHONE);
    let prompt = br#"{"op":"list"}"#;
    let out = deliver(&mut host, &mut store, PHONE, &phone.seal(prompt));
    assert_eq!(out, vec![message(prompt, PHONE)]);
    let reply = vec![b'r'; 70_000];
    let sent = frames(&host.send(PHONE, &reply));
    assert_eq!(sent.len(), 2, "split at 61,440 bytes");
    let received: Vec<_> = sent.iter().filter_map(|(_, _, c)| phone.open(c)).collect();
    assert_eq!(received, vec![reply]);
}

/// Three wrong codes burn the offer and write nothing; the phone is told `pair_failed`.
#[test]
fn three_wrong_codes_burn_the_offer_and_save_nothing() {
    let mut store = Store::new();
    let mut host = host();
    let offer = scanned(&mut host, &store);
    let (mut phone, code) = prove(&mut host, &mut store, &offer);
    let mut typed = code;
    typed[5] = if code[5] == b'Z' { b'Y' } else { b'Z' };
    assert_eq!(
        host.confirm(NOW, &typed, &store.store, &store.counters),
        vec![Output::WrongCode { left: 2 }]
    );
    assert_eq!(
        host.confirm(NOW, b"abcdef", &store.store, &store.counters),
        vec![Output::WrongCode { left: 1 }]
    );
    let out = host.confirm(NOW, &typed, &store.store, &store.counters);
    let (failed_kind, failed_to, failed) = one(&out, "pair_failed");
    assert_eq!((failed_kind, failed_to), (12, PHONE));
    assert_eq!(
        phone.open(&failed).as_deref(),
        Some(&br#"{"op":"pair_failed"}"#[..])
    );
    assert_eq!(events(out), vec![Output::Burned(Burned::WrongCode)]);
    // The right code afterwards finds nothing to confirm.
    assert!(
        host.confirm(NOW, &code, &store.store, &store.counters)
            .is_empty()
    );
    assert!(store.store.devices().is_empty());
}

/// An offer is used only before it expires, at the host as well as at the phone.
#[test]
fn an_expired_offer_burns() {
    let mut store = Store::new();
    let mut host = host();
    let offer = scanned(&mut host, &store);
    let (_, payload) = ik1("phone", &offer);
    let out = host.peer(NOW + 120, Instant::now(), 10, PHONE, &payload, &mut store);
    assert_eq!(out, vec![Output::Burned(Burned::Expired)]);

    // Expiry while the code is asked: the clock burns it, and a late code saves nothing.
    let offer = scanned(&mut host, &store);
    let (_, code) = prove(&mut host, &mut store, &offer);
    assert!(host.tick(NOW + 119, Instant::now()).is_empty());
    assert_eq!(
        host.tick(NOW + 120, Instant::now()),
        vec![Output::Burned(Burned::Expired)]
    );
    assert!(
        host.confirm(NOW + 120, &code, &store.store, &store.counters)
            .is_empty()
    );
    assert!(store.store.devices().is_empty());
}

/// A second handshake on one offer burns it (another phone, or the same IK1 replayed) and the first phone is told.
#[test]
fn a_second_or_replayed_handshake_burns_the_offer() {
    for (second, from) in [("other", OTHER), ("phone", PHONE)] {
        let mut store = Store::new();
        let mut host = host();
        let offer = scanned(&mut host, &store);
        let (mut handshake, payload) = ik1("phone", &offer);
        let out = host.peer(NOW, Instant::now(), 10, PHONE, &payload, &mut store);
        let (ik2_kind, ik2_to, ik2) = one(&out, "IK2");
        assert_eq!((ik2_kind, ik2_to), (11, PHONE));
        handshake.read(&ik2[16..]).unwrap();
        let mut phone = Peer::new(handshake.finish().unwrap().0);
        let replay = if second == "phone" {
            payload.clone()
        } else {
            ik1(second, &offer).1
        };
        let out = host.peer(NOW, Instant::now(), 10, from, &replay, &mut store);
        let (failed_kind, failed_to, failed) = one(&out, "pair_failed to the first phone");
        assert_eq!((failed_kind, failed_to), (12, PHONE));
        assert_eq!(
            phone.open(&failed).as_deref(),
            Some(&br#"{"op":"pair_failed"}"#[..])
        );
        assert_eq!(events(out), vec![Output::Burned(Burned::AnotherDevice)]);
        // Its proof now opens nothing.
        let hello = phone.seal(br#"{"op":"hello","device_name":"Phone"}"#);
        assert!(
            host.peer(NOW, Instant::now(), 12, PHONE, &hello[0], &mut store)
                .is_empty()
        );
    }
}

/// A wrong psk never reaches the code prompt; a message after `hello` and a proof from another endpoint are refused.
#[test]
fn a_failed_proof_or_a_message_out_of_place_burns_the_offer() {
    let mut store = Store::new();
    let mut host = host();
    let offer = scanned(&mut host, &store);
    let (mut handshake, payload) = ik1("phone", &offer);
    let out = host.peer(NOW, Instant::now(), 10, PHONE, &payload, &mut store);
    let ik2 = frames(&out).remove(0).2;
    handshake.read(&ik2[16..]).unwrap();
    let mut phone = Peer::new(handshake.finish().unwrap().0);
    let hello = phone.seal(br#"{"op":"hello","device_name":"Phone"}"#);
    // From another endpoint: ignored, the offer stays.
    assert!(
        host.peer(NOW, Instant::now(), 12, OTHER, &hello[0], &mut store)
            .is_empty()
    );
    let mut tampered = hello[0].clone();
    tampered[0] ^= 1;
    assert_eq!(
        host.peer(NOW, Instant::now(), 12, PHONE, &tampered, &mut store),
        vec![Output::Burned(Burned::Failed)]
    );

    let offer = scanned(&mut host, &store);
    let (mut phone, _) = prove(&mut host, &mut store, &offer);
    let verb = phone.seal(br#"{"op":"list"}"#);
    let out = host.peer(NOW, Instant::now(), 12, PHONE, &verb[0], &mut store);
    let (failed_kind, failed_to, failed) = one(&out, "pair_failed");
    assert_eq!((failed_kind, failed_to), (12, PHONE));
    assert_eq!(
        phone.open(&failed).as_deref(),
        Some(&br#"{"op":"pair_failed"}"#[..])
    );
    assert_eq!(events(out), vec![Output::Burned(Burned::Failed)]);
}

/// The pairing counter rose between the offer and the code: nothing is saved and the phone is told.
#[test]
fn a_counter_change_during_pairing_saves_nothing() {
    let mut store = Store::new();
    let mut host = host();
    let offer = scanned(&mut host, &store);
    let (_, code) = prove(&mut host, &mut store, &offer);
    assert_eq!(
        store.counters.observe(store.sub, 8),
        CounterObservation::Increased
    );
    let out = host.confirm(NOW, &code, &store.store, &store.counters);
    assert_eq!(frames(&out).len(), 1, "pair_failed");
    assert_eq!(events(out), vec![Output::Burned(Burned::Failed)]);
    assert!(store.store.devices().is_empty());
}

/// A new endpoint or a lost link ends the offer, and a lost phone ends its own offer.
#[test]
fn a_new_endpoint_or_a_lost_link_burns_the_offer() {
    let mut store = Store::new();
    let mut host = host();
    scanned(&mut host, &store);
    assert!(host.ready(ME).is_empty(), "the same endpoint again");
    assert_eq!(host.ready(OTHER), vec![Output::Burned(Burned::Lost)]);
    scanned(&mut host, &store);
    assert_eq!(host.down(), vec![Output::Burned(Burned::Lost)]);
    assert!(
        host.offer(NOW, store.sub, 7, "Desk".into()).is_err(),
        "no offer while down"
    );
    host.ready(ME);
    let offer = scanned(&mut host, &store);
    prove(&mut host, &mut store, &offer);
    assert!(host.lost(OTHER).is_empty());
    assert_eq!(host.lost(PHONE), vec![Output::Burned(Burned::Lost)]);
}

/// KK1 from an unknown or revoked device gets PAIR_REQUIRED; with Remote off or signed out nothing is answered; a
/// handshake under another key opens nothing.
#[test]
fn unknown_revoked_and_unauthenticated_devices_get_no_tunnel() {
    let mut store = Store::new();
    let mut host = host();
    let (_, unknown) = kk1("stranger", &key("host"));
    assert_eq!(
        frames(&host.peer(NOW, Instant::now(), 13, OTHER, &unknown, &mut store)),
        vec![(16, OTHER, Vec::new())]
    );
    pair(&mut host, &mut store);
    // The paired id with another static key fails authentication: dropped, no KK2.
    let mut forged = device_id("phone").to_vec();
    forged.extend(SESSION);
    forged.extend(
        Handshake::paired(&key("stranger"), &key("host").public(), true)
            .unwrap()
            .write()
            .unwrap(),
    );
    assert!(
        host.peer(NOW, Instant::now(), 13, OTHER, &forged, &mut store)
            .is_empty()
    );
    store.closed = true;
    let (_, payload) = kk1("phone", &key("host"));
    assert!(
        host.peer(NOW, Instant::now(), 13, PHONE, &payload, &mut store)
            .is_empty()
    );
    store.closed = false;
    let id = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(device_id("phone"));
    store.store.revoke(store.sub, &id).unwrap();
    assert_eq!(
        frames(&host.peer(NOW, Instant::now(), 13, PHONE, &payload, &mut store)),
        vec![(16, PHONE, Vec::new())]
    );
    // A short or long KK1 is dropped before any lookup.
    assert!(
        host.peer(NOW, Instant::now(), 13, PHONE, &payload[1..], &mut store)
            .is_empty()
    );
}

/// A replayed KK1 never replaces a working tunnel; verbs before `version` end the tunnel.
#[test]
fn a_replayed_kk1_keeps_the_working_tunnel_and_verbs_need_version() {
    let mut store = Store::new();
    let mut host = host();
    pair(&mut host, &mut store);
    let (mut handshake, payload) = kk1("phone", &key("host"));
    let out = host.peer(NOW, Instant::now(), 13, PHONE, &payload, &mut store);
    handshake.read(&frames(&out)[0].2).unwrap();
    let mut phone = Peer::new(handshake.finish().unwrap().0);
    // Before `version`, a verb ends the tunnel.
    let verb = phone.seal(br#"{"op":"list"}"#);
    assert!(deliver(&mut host, &mut store, PHONE, &verb).is_empty());
    assert!(!host.is_open(&PHONE));
    let version = phone.seal(br#"{"op":"version","v":1}"#);
    assert!(deliver(&mut host, &mut store, PHONE, &version).is_empty());

    let mut phone = connect(&mut host, &mut store, PHONE);
    let (_, again) = kk1("phone", &key("host"));
    for replay in [&payload, &again] {
        assert!(
            host.peer(NOW, Instant::now(), 13, PHONE, replay, &mut store)
                .is_empty()
        );
    }
    let list = br#"{"op":"list"}"#;
    assert_eq!(
        deliver(&mut host, &mut store, PHONE, &phone.seal(list)),
        vec![message(list, PHONE)]
    );
    // A wrong version ends a fresh tunnel, after this host's own `version` so the phone can show the update
    // guidance (REM/R3 review note 4).
    let (mut handshake, payload) = kk1("phone", &key("host"));
    let out = host.peer(NOW, Instant::now(), 13, OTHER, &payload, &mut store);
    handshake.read(&frames(&out)[0].2).unwrap();
    let mut other = Peer::new(handshake.finish().unwrap().0);
    let v2 = other.seal(br#"{"op":"version","v":2}"#);
    let out = deliver(&mut host, &mut store, OTHER, &v2);
    let (kind, to, reply) = one(&out, "the host's version");
    assert_eq!((kind, to), (15, OTHER));
    assert_eq!(
        other.open(&reply).as_deref(),
        Some(&br#"{"op":"version","v":1}"#[..])
    );
    assert!(
        events(out)
            .iter()
            .all(|e| matches!(e, Output::Closed { .. }))
    );
    assert!(!host.is_open(&OTHER));
    assert!(
        deliver(
            &mut host,
            &mut store,
            OTHER,
            &other.seal(br#"{"op":"list"}"#)
        )
        .is_empty()
    );
}

/// A replayed or tampered chunk (the counter going back) is dropped without advancing; the next genuine one passes.
#[test]
fn a_replayed_or_tampered_chunk_is_dropped_and_the_tunnel_goes_on() {
    let mut store = Store::new();
    let mut host = host();
    pair(&mut host, &mut store);
    let mut phone = connect(&mut host, &mut store, PHONE);
    let first = phone.seal(br#"{"op":"list","n":1}"#);
    assert_eq!(deliver(&mut host, &mut store, PHONE, &first).len(), 1);
    assert!(
        deliver(&mut host, &mut store, PHONE, &first).is_empty(),
        "replay"
    );
    let mut second = phone.seal(br#"{"op":"list","n":2}"#);
    let genuine = second[0].clone();
    second[0][3] ^= 0x40;
    assert!(
        deliver(&mut host, &mut store, PHONE, &second).is_empty(),
        "tampered"
    );
    assert_eq!(
        deliver(&mut host, &mut store, PHONE, &[genuine]),
        vec![message(br#"{"op":"list","n":2}"#, PHONE)]
    );
}

/// One chunk with a header of the test's choosing, encrypted in order (a reordered ciphertext fails to decrypt).
fn raw(phone: &mut Peer, id: u32, index: u16, last: u8, body: &[u8]) -> Vec<u8> {
    let mut chunk = id.to_be_bytes().to_vec();
    chunk.extend(index.to_be_bytes());
    chunk.push(last);
    chunk.extend(body);
    phone.transport.encrypt(&chunk).unwrap()
}

/// Out-of-order, short, oversized and third interleaved fragments are dropped with `too_large`; partial messages
/// expire after 30 s with one `too_large` each; an id going back is ignored; the tunnel goes on.
#[test]
fn out_of_order_and_oversized_fragments_are_refused() {
    let mut store = Store::new();
    let mut host = host();
    pair(&mut host, &mut store);
    let mut phone = connect(&mut host, &mut store, PHONE);
    fn too_large(phone: &mut Peer, host: &mut Host, store: &mut Store, cipher: Vec<u8>) {
        let out = deliver(host, store, PHONE, &[cipher]);
        let sent = frames(&out);
        assert_eq!(sent.len(), 1, "{out:?}");
        assert_eq!(
            phone.open(&sent[0].2).as_deref(),
            Some(&br#"{"op":"err","code":"too_large"}"#[..])
        );
    }
    let full = vec![b'x'; 61_440];
    // Index 1 before index 0.
    let cipher = raw(&mut phone, 1, 1, 1, b"{}");
    too_large(&mut phone, &mut host, &mut store, cipher);
    // A non-final chunk shorter than 61,440 bytes.
    let cipher = raw(&mut phone, 2, 0, 0, b"{}");
    too_large(&mut phone, &mut host, &mut store, cipher);
    // A third message id while two are open.
    for id in [3, 4] {
        let cipher = raw(&mut phone, id, 0, 0, &full);
        assert!(deliver(&mut host, &mut store, PHONE, &[cipher]).is_empty());
    }
    let cipher = raw(&mut phone, 5, 0, 0, &full);
    too_large(&mut phone, &mut host, &mut store, cipher);
    // Both open ids expire with one `too_large` each.
    let out = host.tick(NOW, Instant::now() + Duration::from_secs(31));
    let expired = frames(&out);
    assert_eq!(expired.len(), 2);
    for (_, _, cipher) in expired {
        assert_eq!(
            phone.open(&cipher).as_deref(),
            Some(&br#"{"op":"err","code":"too_large"}"#[..])
        );
    }
    // Over 8 MiB in one message: refused at the chunk that passes the cap.
    for index in 0..136 {
        let cipher = raw(&mut phone, 6, index, 0, &full);
        assert!(deliver(&mut host, &mut store, PHONE, &[cipher]).is_empty());
    }
    let cipher = raw(&mut phone, 6, 136, 0, &full);
    too_large(&mut phone, &mut host, &mut store, cipher);
    // An id going back is ignored.
    let cipher = raw(&mut phone, 1, 0, 1, b"{}");
    assert!(deliver(&mut host, &mut store, PHONE, &[cipher]).is_empty());
    // The tunnel is still open.
    let list = br#"{"op":"list"}"#;
    let cipher = raw(&mut phone, 7, 0, 1, list);
    assert_eq!(
        deliver(&mut host, &mut store, PHONE, &[cipher]),
        vec![message(list, PHONE)]
    );
}

/// After ENDPOINT_LOST nothing from that endpoint is taken and nothing is sent to it; a fresh KK opens a new tunnel.
#[test]
fn nothing_passes_after_lost() {
    let mut store = Store::new();
    let mut host = host();
    pair(&mut host, &mut store);
    let mut phone = connect(&mut host, &mut store, PHONE);
    let pending = phone.seal(br#"{"op":"list"}"#);
    assert_eq!(
        host.lost(PHONE),
        vec![Output::Closed {
            device: device_id("phone"),
            from: PHONE
        }]
    );
    assert!(deliver(&mut host, &mut store, PHONE, &pending).is_empty());
    assert!(host.send(PHONE, b"{}").is_empty());
    let mut phone = connect(&mut host, &mut store, PHONE);
    let list = br#"{"op":"list"}"#;
    assert_eq!(
        deliver(&mut host, &mut store, PHONE, &phone.seal(list)),
        vec![message(list, PHONE)]
    );
    // The socket closed: every tunnel ends.
    assert_eq!(
        host.down(),
        vec![Output::Closed {
            device: device_id("phone"),
            from: PHONE
        }]
    );
    assert!(deliver(&mut host, &mut store, PHONE, &phone.seal(list)).is_empty());
}

/// A device that loses its permission after KK gets nothing more through: the next message ends the tunnel
/// (XP-X1 thing 5, the per-message check before a decrypted message is handed on).
#[test]
fn a_device_no_longer_allowed_ends_its_tunnel_at_its_next_message() {
    let mut host = host();
    let mut store = Store::new();
    pair(&mut host, &mut store);
    let mut phone = connect(&mut host, &mut store, PHONE);
    let first = phone.seal(br#"{"op":"list"}"#);
    assert_eq!(
        events(deliver(&mut host, &mut store, PHONE, &first)),
        vec![message(br#"{"op":"list"}"#, PHONE)]
    );
    store.denied = true;
    let second = phone.seal(br#"{"op":"list"}"#);
    assert_eq!(
        deliver(&mut host, &mut store, PHONE, &second),
        vec![Output::Closed {
            device: device_id("phone"),
            from: PHONE
        }]
    );
    assert!(!host.is_open(&PHONE));
    assert!(host.send(PHONE, b"{}").is_empty());
}

// --- Machines: the same table with the machine kinds and cap, started from either side (W-XPEER §§2.3, 3.1, 3.2). ---

const M_LOW: ([u8; 16], [u8; 8]) = ([1; 16], [0xa1; 8]);
const M_HIGH: ([u8; 16], [u8; 8]) = ([2; 16], [0xb2; 8]);
const M_THIRD: Endpoint = [0xc3; 8];

fn machine_key(label: &str) -> crate::phone::keys::PeerKey {
    crate::phone::keys::PeerKey::from_bytes(
        Sha256::digest(format!("fuigo-xpeer/1/test/{label}")).into(),
    )
}

/// KK from the lower machine to the higher one through two machine tables; both tunnels exist, not yet open.
fn machine_kk(low: &mut Tunnels, high: &mut Tunnels, high_at: Endpoint) {
    use crate::phone::noise::PeerBinding;
    let (a, b) = (machine_key("low"), machine_key("high"));
    let sub = uuid::Uuid::from_u128(42);
    let high_end = (M_HIGH.0, high_at);
    let mine = PeerBinding::paired(sub, 7, [9; 16], M_LOW, high_end).unwrap();
    let theirs = PeerBinding::paired(sub, 7, [9; 16], high_end, M_LOW).unwrap();
    assert!(mine.local_initiates() && !theirs.local_initiates());
    let mut out = Vec::new();
    let started = low.initiate(
        high_at,
        M_HIGH.0,
        Handshake::peer_paired(&a, &b.public(), &mine).unwrap(),
        &M_LOW.0,
        b.public(),
        &mut out,
    );
    assert!(started);
    let (kind, to, kk1) = one(&out, "machine KK1");
    assert_eq!((kind, to, kk1.len()), (26, high_at, 16 + 48));
    assert_eq!(kk1[..16], M_LOW.0);
    let mut out = Vec::new();
    let answered = high.respond(
        M_LOW.1,
        M_LOW.0,
        Handshake::peer_paired(&b, &a.public(), &theirs).unwrap(),
        &kk1[16..],
        &a.public(),
        &mut out,
    );
    assert!(answered);
    let (kind, to, kk2) = one(&out, "machine KK2");
    assert_eq!((kind, to), (high.kinds.kk2, M_LOW.1));
    assert!(low.finish(high_at, &kk2));
}

/// The machine table carries its records as kind 28 and reassembles at most 65,600 bytes, refused before the buffer
/// grows; a phone table at the same size passes it (XP-X1 thing 1).
#[test]
fn machine_tunnels_use_their_own_kinds_and_cap() {
    let mut low = Tunnels::new(MACHINE, MAX_MACHINE_TUNNELS);
    let mut high = Tunnels::new(MACHINE, MAX_MACHINE_TUNNELS);
    machine_kk(&mut low, &mut high, M_HIGH.1);
    assert_eq!((MACHINE.kk1, MACHINE.kk2), (26, 27));
    low.set_open(&M_HIGH.1);
    high.set_open(&M_LOW.1);
    let mut out = Vec::new();
    low.seal(M_HIGH.1, br#"{"op":"version","v":1}"#, &mut out);
    let (kind, to, record) = one(&out, "one record");
    assert_eq!((kind, to), (28, M_HIGH.1));
    let mut out = Vec::new();
    match high.receive(Instant::now(), M_LOW.1, &record, &mut out) {
        Received::Message { device, bytes } => {
            assert_eq!(device, M_LOW.0);
            assert_eq!(bytes, br#"{"op":"version","v":1}"#);
        }
        _ => panic!("the record did not arrive"),
    }
    // The responder sends on the same tunnel.
    let mut out = Vec::new();
    high.seal(M_LOW.1, b"{}", &mut out);
    let (_, _, back) = one(&out, "the answer");
    assert!(matches!(
        low.receive(Instant::now(), M_HIGH.1, &back, &mut Vec::new()),
        Received::Message { .. }
    ));
    // Sending past the cap ends the tunnel instead of sending.
    let big = vec![b'x'; 65_601];
    let mut out = Vec::new();
    high.seal(M_LOW.1, &big, &mut out);
    assert!(
        frames(&out).is_empty(),
        "nothing over the machine cap is sent"
    );
    assert!(!high.is_open(&M_LOW.1));
    // Receiving past it: the first chunk that would pass 65,600 bytes is refused.
    let chunks = Fragmenter::default().message(&big).unwrap();
    let mut machine = Tunnels::new(MACHINE, MAX_MACHINE_TUNNELS);
    let mut phone = Tunnels::new(super::PHONE, MAX_MACHINE_TUNNELS);
    for table in [&mut machine, &mut phone] {
        let mut other = Tunnels::new(MACHINE, MAX_MACHINE_TUNNELS);
        machine_kk(&mut other, table, M_THIRD);
        let mut sender = other.tunnels.remove(&M_THIRD).unwrap();
        let ciphers: Vec<Vec<u8>> = chunks
            .iter()
            .map(|chunk| sender.transport.encrypt(chunk).unwrap())
            .collect();
        let results: Vec<Received> = ciphers
            .iter()
            .map(|cipher| table.receive(Instant::now(), M_LOW.1, cipher, &mut Vec::new()))
            .collect();
        let whole = results
            .iter()
            .any(|received| matches!(received, Received::Message { .. }));
        let refused = results
            .iter()
            .any(|received| matches!(received, Received::TooLarge));
        if table.kinds == MACHINE {
            assert!(refused && !whole, "the machine cap refuses 65,601 bytes");
        } else {
            assert!(whole && !refused, "a phone table takes the same message");
        }
    }
}

/// The starting side keeps one handshake per endpoint, never replaces a live tunnel, and a wrong answer leaves
/// nothing behind (XP-X1 thing 3).
#[test]
fn a_machine_initiator_keeps_one_handshake_and_never_replaces_a_live_tunnel() {
    use crate::phone::noise::PeerBinding;
    let (a, b) = (machine_key("low"), machine_key("high"));
    let sub = uuid::Uuid::from_u128(42);
    let binding = PeerBinding::paired(sub, 7, [9; 16], M_LOW, M_HIGH).unwrap();
    let kk = || Handshake::peer_paired(&a, &b.public(), &binding).unwrap();
    let mut low = Tunnels::new(MACHINE, MAX_MACHINE_TUNNELS);
    let mut out = Vec::new();
    assert!(low.initiate(M_HIGH.1, M_HIGH.0, kk(), &M_LOW.0, b.public(), &mut out));
    assert!(
        !low.initiate(M_HIGH.1, M_HIGH.0, kk(), &M_LOW.0, b.public(), &mut out),
        "a second pending handshake to the same endpoint"
    );
    assert_eq!(frames(&out).len(), 1);
    // A wrong message 2 fails, drops the handshake, opens nothing.
    assert!(!low.finish(M_HIGH.1, &[0; 48]));
    assert!(!low.finish(M_HIGH.1, &[0; 48]), "nothing is left to finish");
    assert!(low.device(&M_HIGH.1).is_none());
    // A real handshake, then a live tunnel: no new handshake starts over it, and a stray answer changes nothing.
    let mut high = Tunnels::new(MACHINE, MAX_MACHINE_TUNNELS);
    machine_kk(&mut low, &mut high, M_HIGH.1);
    low.set_open(&M_HIGH.1);
    let mut out = Vec::new();
    assert!(!low.initiate(M_HIGH.1, M_HIGH.0, kk(), &M_LOW.0, b.public(), &mut out));
    assert!(out.is_empty());
    assert!(!low.finish(M_HIGH.1, &[0; 48]));
    let mut out = Vec::new();
    low.seal(M_HIGH.1, b"{}", &mut out);
    let (_, _, record) = one(&out, "still sends");
    assert!(matches!(
        high.receive(Instant::now(), M_LOW.1, &record, &mut Vec::new()),
        Received::Message { .. }
    ));
    // A key other than the pinned one never finishes: the answer must authenticate the expected machine.
    let stranger = machine_key("stranger");
    let mut other = Tunnels::new(MACHINE, MAX_MACHINE_TUNNELS);
    let mut out = Vec::new();
    let wrong_pin = PeerBinding::paired(sub, 7, [9; 16], M_LOW, (M_HIGH.0, M_THIRD)).unwrap();
    assert!(other.initiate(
        M_THIRD,
        M_HIGH.0,
        Handshake::peer_paired(&a, &stranger.public(), &wrong_pin).unwrap(),
        &M_LOW.0,
        b.public(),
        &mut out
    ));
    let (_, _, kk1) = one(&out, "KK1");
    let theirs = PeerBinding::paired(sub, 7, [9; 16], (M_HIGH.0, M_THIRD), M_LOW).unwrap();
    let (kk2, _, _, _) = Handshake::peer_paired(&stranger, &a.public(), &theirs)
        .unwrap()
        .respond(&kk1[16..])
        .unwrap();
    assert!(
        !other.finish(M_THIRD, &kk2),
        "authenticated a key other than the pin"
    );
    assert!(other.device(&M_THIRD).is_none());
}

/// Losing one endpoint drops its tunnel, its pending handshake and its buffers only (XP-X1 thing 2).
#[test]
fn losing_one_machine_endpoint_keeps_the_others() {
    let mut low = Tunnels::new(MACHINE, MAX_MACHINE_TUNNELS);
    let mut high = Tunnels::new(MACHINE, MAX_MACHINE_TUNNELS);
    let mut third = Tunnels::new(MACHINE, MAX_MACHINE_TUNNELS);
    machine_kk(&mut low, &mut high, M_HIGH.1);
    machine_kk(&mut low, &mut third, M_THIRD);
    low.set_open(&M_HIGH.1);
    low.set_open(&M_THIRD);
    let mut out = Vec::new();
    low.close(M_THIRD, &mut out);
    assert_eq!(
        out,
        vec![Output::Closed {
            device: M_HIGH.0,
            from: M_THIRD
        }]
    );
    assert!(!low.is_open(&M_THIRD) && low.device(&M_THIRD).is_none());
    let mut out = Vec::new();
    low.seal(M_THIRD, b"{}", &mut out);
    assert!(out.is_empty(), "nothing goes to a lost endpoint");
    low.seal(M_HIGH.1, b"{}", &mut out);
    let (_, to, record) = one(&out, "the other machine still works");
    assert_eq!(to, M_HIGH.1);
    assert!(matches!(
        high.receive(Instant::now(), M_LOW.1, &record, &mut Vec::new()),
        Received::Message { .. }
    ));
    // A pending handshake to a lost endpoint goes too: its late answer opens nothing.
    let mut fresh = Tunnels::new(MACHINE, MAX_MACHINE_TUNNELS);
    let mut out = Vec::new();
    {
        use crate::phone::noise::PeerBinding;
        let (a, b) = (machine_key("low"), machine_key("high"));
        let binding =
            PeerBinding::paired(uuid::Uuid::from_u128(42), 7, [9; 16], M_LOW, M_HIGH).unwrap();
        assert!(fresh.initiate(
            M_HIGH.1,
            M_HIGH.0,
            Handshake::peer_paired(&a, &b.public(), &binding).unwrap(),
            &M_LOW.0,
            b.public(),
            &mut out
        ));
    }
    let mut closed = Vec::new();
    fresh.close_all(&mut closed);
    assert!(closed.is_empty(), "no tunnel was open");
    assert!(fresh.starting.is_empty(), "the pending handshake is gone");
    assert!(fresh.admits(&M_HIGH.1));
}
