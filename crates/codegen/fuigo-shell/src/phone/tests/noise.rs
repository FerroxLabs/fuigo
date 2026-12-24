use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

use super::*;
use crate::phone::{
    devices::PairingCounters,
    frame::{Fragmenter, Reassembler},
};

fn seed(label: &str) -> [u8; 32] {
    Sha256::digest(format!("fuigo-remote/1/test/{label}")).into()
}

/// Digests from `wire_reference.cjs`, an independent JS build of the wire. Its AES-GCM nonce is four zero bytes and
/// the big-endian counter; `kk` encrypts at nonces 1 and 2, so a little-endian counter changes it (to `077abc98…`).
const REFERENCE: [(&str, &str); 3] = [
    (
        "offer",
        "6ac64c2b72c63091f35c491459c2ebd1b44ae83c6abc94dd59ee74ebb1794960",
    ),
    (
        "ik",
        "9b8a9eacfba0deff744651f6a10c560902d54ab31d0a6f87608245b4d9c50665",
    ),
    (
        "kk",
        "9d3ba41af41bd57c839a5b8a910488de5d3ffc9ff8e278d063984d058fc7bedd",
    ),
];

fn matches_reference(name: &str, digest: &[u8]) {
    let (_, expected) = REFERENCE.iter().find(|(known, _)| *known == name).unwrap();
    let actual: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(actual, *expected, "Rust and JS vector digest for {name}");
}

/// The JS reference still produces the pinned digests. It runs wherever node is installed; the Rust side is compared
/// with the pinned digests in every run.
#[test]
fn the_js_reference_produces_the_pinned_vectors() {
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/phone/tests/wire_reference.cjs");
    let output = match std::process::Command::new("node").arg(&script).output() {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("node is not installed; the JS side of the wire vectors was not rerun");
            return;
        }
        Err(error) => panic!("node: {error}"),
    };
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let vectors: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    for (name, expected) in REFERENCE {
        assert_eq!(vectors[name], expected, "JS vector digest for {name}");
    }
}

fn keys() -> (StaticKey, StaticKey) {
    (
        StaticKey::from_bytes(seed("host")),
        StaticKey::from_bytes(seed("phone")),
    )
}

fn vector_offer(host: &StaticKey, psk: [u8; 32]) -> Offer {
    let page = "https://remote-page.test";
    let relay = "wss://remote.murage.ai/v1/remote/ws";
    let key_id = seed("offer");
    let endpoint = seed("host-e");
    let mut bytes = vec![1];
    bytes.extend(&key_id[..16]);
    bytes.extend(psk);
    bytes.extend(1_800_000_120u64.to_be_bytes());
    bytes.extend(host.public());
    bytes.extend(&endpoint[..8]);
    bytes.extend((relay.len() as u16).to_be_bytes());
    bytes.extend(relay.as_bytes());
    bytes.extend(b"\x04Desk");
    if psk == seed("psk") {
        matches_reference("offer", &Sha256::digest(&bytes));
    }
    let link = format!("{page}/#pair={}", URL_SAFE_NO_PAD.encode(bytes));
    let offer = Offer::from_link_with_pins(&link, page, relay, 1_800_000_000).unwrap();
    assert!(offer.link_with_pins(page, relay).unwrap() == link);
    assert!(Offer::from_link_with_pins(&link, page, relay, 1_800_000_120).is_err());
    assert!(
        Offer::from_link_with_pins(&link, "https://other-page.test", relay, 1_800_000_000).is_err()
    );
    offer
}

#[test]
fn deterministic_ik_wire_vector() {
    let (host, phone) = keys();
    let offer = vector_offer(&host, seed("psk"));
    let mut initiator = Handshake::build(
        &phone,
        Some(&host.public()),
        Some(&offer),
        true,
        Some(&seed("ik-p")),
    )
    .unwrap();
    let mut responder =
        Handshake::build(&host, None, Some(&offer), false, Some(&seed("ik-h"))).unwrap();
    let one = initiator.write().unwrap();
    responder.read(&one).unwrap();
    let two = responder.write().unwrap();
    initiator.read(&two).unwrap();
    let mut digest = Sha256::new();
    digest.update(one);
    digest.update(two);
    digest.update(initiator.state.get_handshake_hash());
    let (mut initiator, _, code) = initiator.finish().unwrap();
    let (mut responder, _, host_code) = responder.finish().unwrap();
    let code = code.unwrap();
    assert!(host_code.unwrap().matches(&code.0));
    digest.update(code.0);
    let chunks = Fragmenter::default()
        .message(br#"{"op":"hello","device_name":"Phone"}"#)
        .unwrap();
    let encrypted = initiator.encrypt(&chunks[0]).unwrap();
    assert!(responder.decrypt(&encrypted).unwrap() == chunks[0]);
    digest.update(encrypted);
    let chunks = Fragmenter::default()
        .message(br#"{"op":"paired"}"#)
        .unwrap();
    let encrypted = responder.encrypt(&chunks[0]).unwrap();
    assert!(initiator.decrypt(&encrypted).unwrap() == chunks[0]);
    digest.update(encrypted);
    matches_reference("ik", &digest.finalize());
}

#[test]
fn ik_proof_code_and_confirmation() {
    let now = 1_800_000_000;
    let (host, phone) = keys();
    let offer = vector_offer(&host, seed("psk"));
    let endpoint = seed("phone-e")[..8].try_into().unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut devices = crate::phone::devices::DeviceStore::new(home.path());
    let sub = uuid::Uuid::from_u128(42);
    let mut counters = PairingCounters::default();
    assert_eq!(
        counters.observe(sub, 7),
        crate::phone::devices::CounterObservation::Increased
    );
    let mut phone_handshake = Handshake::build(
        &phone,
        Some(&offer.host_static),
        Some(&offer),
        true,
        Some(&seed("ik-p")),
    )
    .unwrap();
    let message1 = phone_handshake.write().unwrap();
    assert_eq!(message1.len() + 16 + 17, 129);
    let mut pending = PendingPair::new(offer, sub, 7);
    let message2 = pending.start(now, endpoint, &host, &message1).unwrap();
    assert_eq!(message2.len() + 16 + 17, 81);
    phone_handshake.read(&message2).unwrap();
    let hash = phone_handshake.state.get_handshake_hash();
    let bits = |bit: usize| (hash[bit / 8] >> (7 - (bit % 8))) & 1;
    let independent: [u8; 6] = std::array::from_fn(|i| {
        let index = (i * 5..i * 5 + 5).fold(0, |acc, bit| 2 * acc + bits(bit));
        ALPHABET[index as usize]
    });
    let (mut client, _, code) = phone_handshake.finish().unwrap();
    let code = code.unwrap();
    assert!(code.matches(&independent));
    assert!(devices.devices().is_empty());
    let mut fragments = Fragmenter::default();
    let mut hello = fragments
        .message(br#"{"op":"hello","device_name":"Phone"}"#)
        .unwrap();
    let cipher = client.encrypt(&hello.remove(0)).unwrap();
    assert_eq!(pending.prove(now, endpoint, &cipher).unwrap(), "Phone");
    assert_eq!(
        pending
            .confirm(now, b"wrong", &devices, &counters, &host)
            .0
            .unwrap(),
        Confirmation::Retry
    );
    let (confirmation, transport) = pending.confirm(now, &independent, &devices, &counters, &host);
    assert_eq!(confirmation.unwrap(), Confirmation::Paired);
    assert!(transport.is_some());
    assert_eq!(devices.devices().len(), 1);
    assert!(devices.devices()[0].x25519_pub == phone.public());
    let id = crate::phone::keys::key_id(&phone.public());
    assert!(devices.paired_key(sub, &id, &counters, &host) == Some(phone.public()));
    // R-396(2): the confirmation is bound to this machine's key; another host key cannot use the row.
    let other = StaticKey::from_bytes(seed("other-host"));
    assert!(devices.paired_key(sub, &id, &counters, &other).is_none());
}

#[test]
fn wrong_psk_never_opens_confirmation() {
    let now = 1_800_000_000;
    let (host, phone) = keys();
    let right = vector_offer(&host, seed("psk"));
    let wrong = vector_offer(&host, seed("wrong"));
    let mut client = Handshake::pairing(&phone, &wrong, true).unwrap();
    let mut pending = PendingPair::new(right, uuid::Uuid::from_u128(42), 7);
    let endpoint = [1; 8];
    let ik2 = pending
        .start(now, endpoint, &host, &client.write().unwrap())
        .unwrap();
    assert!(client.read(&ik2).is_err());
    assert!(pending.prove(now, endpoint, &[0; 24]).is_err());
}

#[test]
fn kk_authentication_and_fragment_replay_do_not_advance_receive_nonce() {
    let (host, phone) = keys();
    let mut sender = Handshake::build(
        &phone,
        Some(&host.public()),
        None,
        true,
        Some(&seed("kk-p")),
    )
    .unwrap();
    let mut receiver = Handshake::build(
        &host,
        Some(&phone.public()),
        None,
        false,
        Some(&seed("kk-h")),
    )
    .unwrap();
    let m1 = sender.write().unwrap();
    assert_eq!(m1.len() + 16 + 17, 81);
    assert_eq!(m1.len() + 16 + 32 + 17, 113);
    let mut stranger =
        Handshake::paired(&host, &StaticKey::from_bytes(seed("other")).public(), false).unwrap();
    assert!(stranger.read(&m1).is_err());
    receiver.read(&m1).unwrap();
    let m2 = receiver.write().unwrap();
    assert_eq!(m2.len() + 17, 65);
    sender.read(&m2).unwrap();
    let (mut sender, _, _) = sender.finish().unwrap();
    let (mut receiver, _, _) = receiver.finish().unwrap();
    let mut fragmentation = Fragmenter::default();
    let mut reassembly = Reassembler::default();
    let now = std::time::Instant::now();
    let version = br#"{"op":"version","v":1}"#;
    let encrypted = sender
        .encrypt(&fragmentation.message(version).unwrap()[0])
        .unwrap();
    let host_version = receiver
        .encrypt(&Fragmenter::default().message(version).unwrap()[0])
        .unwrap();
    assert!(sender.decrypt(&host_version).is_ok());
    assert!(
        reassembly
            .chunk(now, &receiver.decrypt(&encrypted).unwrap())
            .unwrap()
            .as_deref()
            == Some(version)
    );
    let msg_id = URL_SAFE_NO_PAD.encode(&seed("msg")[..16]);
    let start = r#"{"op":"prompt","session":"s","text":""#;
    let end = format!(r#"","client_msg_id":"{msg_id}"}}"#);
    let prompt = format!(
        "{start}{}{end}",
        "x".repeat(61_441 - start.len() - end.len())
    );
    let parts = fragmentation.message(prompt.as_bytes()).unwrap();
    assert_eq!(&parts[0][..7], &[0, 0, 0, 1, 0, 0, 0]);
    assert_eq!(&parts[1][..7], &[0, 0, 0, 1, 0, 1, 1]);
    let first = sender.encrypt(&parts[0]).unwrap();
    let second = sender.encrypt(&parts[1]).unwrap();
    let mut digest = Sha256::new();
    for bytes in [&m1, &m2, &encrypted, &host_version, &first, &second] {
        digest.update(bytes);
    }
    matches_reference("kk", &digest.finalize());
    assert_eq!(first.len() + 17, 61_480);
    assert_eq!(second.len() + 17, 41);
    let mut corrupt = first.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    assert!(receiver.decrypt(&corrupt).is_err());
    assert!(
        reassembly
            .chunk(now, &receiver.decrypt(&first).unwrap())
            .unwrap()
            .is_none()
    );
    assert!(receiver.decrypt(&first).is_err());
    let complete = reassembly
        .chunk(now, &receiver.decrypt(&second).unwrap())
        .unwrap()
        .unwrap();
    assert!(complete == prompt.as_bytes());
}

#[test]
fn three_wrong_codes_burn_the_pairing_without_a_device_write() {
    let now = 1_800_000_000;
    let (host, phone) = keys();
    let offer = vector_offer(&host, seed("psk"));
    let endpoint = [1; 8];
    let sub = uuid::Uuid::from_u128(42);
    let home = tempfile::tempdir().unwrap();
    let mut store = crate::phone::devices::DeviceStore::new(home.path());
    let mut counters = PairingCounters::default();
    let _observation = counters.observe(sub, 7);
    let mut phone = Handshake::pairing(&phone, &offer, true).unwrap();
    let ik1 = phone.write().unwrap();
    let mut pending = PendingPair::new(offer, sub, 7);
    let ik2 = pending.start(now, endpoint, &host, &ik1).unwrap();
    phone.read(&ik2).unwrap();
    let (mut phone, _, code) = phone.finish().unwrap();
    let chunks = Fragmenter::default()
        .message(br#"{"op":"hello","device_name":"Phone"}"#)
        .unwrap();
    let cipher = phone.encrypt(&chunks[0]).unwrap();
    pending.prove(now, endpoint, &cipher).unwrap();
    for expected in [
        Confirmation::Retry,
        Confirmation::Retry,
        Confirmation::Burned,
    ] {
        assert_eq!(
            pending
                .confirm(now, b"wrong", &store, &counters, &host)
                .0
                .unwrap(),
            expected
        );
    }
    assert_eq!(
        pending
            .confirm(now, &code.unwrap().0, &store, &counters, &host)
            .0
            .unwrap(),
        Confirmation::Burned
    );
    assert!(store.devices().is_empty());
    assert!(!store.root.exists());
}

#[test]
fn a_phone_name_with_a_bidi_control_is_refused_at_pairing() {
    let now = 1_800_000_000;
    let (host, phone) = keys();
    let offer = vector_offer(&host, seed("psk"));
    let endpoint = [1; 8];
    let mut phone = Handshake::pairing(&phone, &offer, true).unwrap();
    let ik1 = phone.write().unwrap();
    let mut pending = PendingPair::new(offer, uuid::Uuid::from_u128(42), 7);
    let ik2 = pending.start(now, endpoint, &host, &ik1).unwrap();
    phone.read(&ik2).unwrap();
    let (mut phone, _, _) = phone.finish().unwrap();
    let chunks = Fragmenter::default()
        .message("{\"op\":\"hello\",\"device_name\":\"Ph\u{202E}one\"}".as_bytes())
        .unwrap();
    let cipher = phone.encrypt(&chunks[0]).unwrap();
    assert!(pending.prove(now, endpoint, &cipher).is_err());
}

// --- Machines: the peer role's own handshake domain (W-XPEER §§2.2, 2.3, 3.1). ---

fn peer_keys() -> (PeerKey, PeerKey) {
    (
        PeerKey::from_bytes(seed("peer-a")),
        PeerKey::from_bytes(seed("peer-b")),
    )
}

const SUB: uuid::Uuid = uuid::Uuid::from_u128(0x0011_2233_4455_6677_8899_aabb_ccdd_eeff);
const LOW: ([u8; 16], [u8; 8]) = ([1; 16], [0xa1; 8]);
const HIGH: ([u8; 16], [u8; 8]) = ([2; 16], [0xb2; 8]);

/// Run a two-message handshake; `Err` when either side refuses a message.
fn complete(mut i: Handshake, mut r: Handshake) -> Result<(Transport, Transport), NoiseError> {
    r.read(&i.write()?)?;
    i.read(&r.write()?)?;
    Ok((i.finish()?.0, r.finish()?.0))
}

#[test]
fn the_peer_prologue_is_the_exact_documented_bytes() {
    let kk = PeerBinding::paired(SUB, 7, [9; 16], HIGH, LOW).unwrap();
    let mut expected = b"fuigo-xpeer/1".to_vec();
    expected.push(2);
    expected.extend([
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ]);
    expected.extend(7u64.to_be_bytes());
    expected.extend([9; 16]);
    expected.push(1);
    expected.extend([1; 16]);
    expected.extend([0xa1; 8]);
    expected.push(2);
    expected.extend([2; 16]);
    expected.extend([0xb2; 8]);
    assert_eq!(kk.prologue(), expected);
    assert!(!kk.local_initiates(), "the higher machine responds");
    // The same binding from the other side is the same bytes, with the roles fixed by the tags.
    let other = PeerBinding::paired(SUB, 7, [9; 16], LOW, HIGH).unwrap();
    assert_eq!(other.prologue(), expected);
    assert!(other.local_initiates());
    let ik = PeerBinding::pairing(SUB, 7, [5; 16], HIGH, LOW, true).unwrap();
    assert_eq!(ik.prologue()[13], 1);
    assert_eq!(
        &ik.prologue()[54..79],
        [&[1u8][..], &[2; 16], &[0xb2; 8]].concat()
    );
    // Equal machines, equal endpoints and the relay's zero endpoint are refused.
    assert!(PeerBinding::paired(SUB, 7, [9; 16], LOW, (LOW.0, HIGH.1)).is_err());
    assert!(PeerBinding::paired(SUB, 7, [9; 16], LOW, (HIGH.0, LOW.1)).is_err());
    assert!(PeerBinding::paired(SUB, 7, [9; 16], LOW, (HIGH.0, [0; 8])).is_err());
    assert!(PeerBinding::pairing(SUB, 7, [5; 16], LOW, LOW, true).is_err());
}

#[test]
fn peer_kk_completes_only_on_the_same_binding() {
    let (a, b) = peer_keys();
    let pair = |sub, counter, reference, low: ([u8; 16], [u8; 8])| {
        let mine = PeerBinding::paired(SUB, 7, [9; 16], LOW, HIGH).unwrap();
        let theirs = PeerBinding::paired(sub, counter, reference, HIGH, low).unwrap();
        complete(
            Handshake::peer_paired(&a, &b.public(), &mine).unwrap(),
            Handshake::peer_paired(&b, &a.public(), &theirs).unwrap(),
        )
    };
    let (mut i, mut r) = pair(SUB, 7, [9; 16], LOW).expect("same binding");
    let mut chunk = vec![0; 7];
    chunk.extend(b"{\"op\":\"version\",\"v\":1}");
    assert_eq!(r.decrypt(&i.encrypt(&chunk).unwrap()).unwrap(), chunk);
    assert_eq!(i.decrypt(&r.encrypt(&chunk).unwrap()).unwrap(), chunk);
    // Each bound field changes the prologue, so the responder refuses the first message.
    assert!(
        pair(uuid::Uuid::from_u128(1), 7, [9; 16], LOW).is_err(),
        "subject"
    );
    assert!(pair(SUB, 8, [9; 16], LOW).is_err(), "counter");
    assert!(pair(SUB, 7, [8; 16], LOW).is_err(), "pair reference");
    assert!(
        pair(SUB, 7, [9; 16], (LOW.0, [0xa2; 8])).is_err(),
        "endpoint"
    );
    // A key other than the pinned one never completes.
    let stranger = PeerKey::from_bytes(seed("peer-c"));
    let mine = PeerBinding::paired(SUB, 7, [9; 16], LOW, HIGH).unwrap();
    let theirs = PeerBinding::paired(SUB, 7, [9; 16], HIGH, LOW).unwrap();
    assert!(
        complete(
            Handshake::peer_paired(&stranger, &b.public(), &mine).unwrap(),
            Handshake::peer_paired(&b, &a.public(), &theirs).unwrap(),
        )
        .is_err()
    );
    // An IK binding is not a KK one.
    let ik = PeerBinding::pairing(SUB, 7, [9; 16], LOW, HIGH, true).unwrap();
    assert!(Handshake::peer_paired(&a, &b.public(), &ik).is_err());
}

#[test]
fn a_phone_handshake_and_a_peer_handshake_never_meet() {
    // The same key bytes in both roles: only the domain differs, and it alone keeps them apart.
    let (host, phone) = keys();
    let as_peer = |key: &StaticKey| PeerKey::from_bytes(*key.private());
    let responds = PeerBinding::paired(SUB, 7, [9; 16], HIGH, LOW).unwrap();
    let initiates = PeerBinding::paired(SUB, 7, [9; 16], LOW, HIGH).unwrap();
    // Phone KK initiator against a machine responder, and the other way round.
    assert!(
        complete(
            Handshake::paired(&phone, &host.public(), true).unwrap(),
            Handshake::peer_paired(&as_peer(&host), &phone.public(), &responds).unwrap(),
        )
        .is_err()
    );
    let mut machine = Handshake::peer_paired(&as_peer(&phone), &host.public(), &initiates).unwrap();
    let mut host_side = Handshake::paired(&host, &phone.public(), false).unwrap();
    let m1 = machine.write().unwrap();
    assert!(host_side.read(&m1).is_err());
    // Phone IK pairing against a machine pairing responder with the same secret.
    let offer = vector_offer(&host, seed("psk"));
    let ik = PeerBinding::pairing(SUB, 7, offer.id, LOW, HIGH, false).unwrap();
    let mut phone_ik = Handshake::pairing(&phone, &offer, true).unwrap();
    let mut machine_ik = Handshake::peer_pairing(&as_peer(&host), None, offer.psk(), &ik).unwrap();
    assert!(machine_ik.read(&phone_ik.write().unwrap()).is_err());
}

#[test]
fn peer_ik_pairing_gives_both_sides_the_same_code() {
    let (a, b) = peer_keys();
    let psk = seed("peer-psk");
    let entering = PeerBinding::pairing(SUB, 7, [5; 16], HIGH, LOW, true).unwrap();
    let offering = PeerBinding::pairing(SUB, 7, [5; 16], LOW, HIGH, false).unwrap();
    assert_eq!(entering.prologue(), offering.prologue());
    // The entering side must know the offering side's key.
    assert!(Handshake::peer_pairing(&b, None, &psk, &entering).is_err());
    let mut i = Handshake::peer_pairing(&b, Some(&a.public()), &psk, &entering).unwrap();
    let mut r = Handshake::peer_pairing(&a, None, &psk, &offering).unwrap();
    let m1 = i.write().unwrap();
    assert_eq!(m1.len(), 96);
    r.read(&m1).unwrap();
    let m2 = r.write().unwrap();
    assert_eq!(m2.len(), 48);
    i.read(&m2).unwrap();
    let (_, seen_by_b, code_b) = i.finish().unwrap();
    let (_, seen_by_a, code_a) = r.finish().unwrap();
    assert_eq!((seen_by_b, seen_by_a), (a.public(), b.public()));
    let (code_a, code_b) = (code_a.unwrap(), code_b.unwrap());
    assert!(code_a.matches(&code_b.0));
    // A wrong secret never completes: IKpsk2 mixes it into the second message, which the entering side refuses.
    let mut i = Handshake::peer_pairing(&b, Some(&a.public()), &psk, &entering).unwrap();
    let mut r = Handshake::peer_pairing(&a, None, &seed("other-psk"), &offering).unwrap();
    r.read(&i.write().unwrap()).unwrap();
    assert!(i.read(&r.write().unwrap()).is_err());
}

/// Machine IK through the shared starting and answering steps, then the shared confirmation step with the machine
/// store's save as the callback: two misses ask again, the third burns without a save; an expired or re-countered
/// offer burns before any compare; only a match saves, once, with the proved name and the authenticated key
/// (XP-X1 things 3 and 4).
#[test]
fn the_shared_confirmation_step_saves_only_through_the_callers_save() {
    let (a, b) = peer_keys();
    let psk = seed("peer-psk");
    let entering = PeerBinding::pairing(SUB, 7, [5; 16], HIGH, LOW, true).unwrap();
    let offering = PeerBinding::pairing(SUB, 7, [5; 16], LOW, HIGH, false).unwrap();
    let confirming = || {
        let (started, m1) = Handshake::peer_pairing(&b, Some(&a.public()), &psk, &entering)
            .unwrap()
            .initiate()
            .unwrap();
        let (m2, transport, key, code) = Handshake::peer_pairing(&a, None, &psk, &offering)
            .unwrap()
            .respond(&m1)
            .unwrap();
        let (_, seen, shown) = started.finish(&m2).unwrap();
        assert_eq!((key, seen), (b.public(), a.public()));
        let mut step = Confirming::new(HIGH.1, transport, key, code.unwrap());
        assert!(step.named("Laptop".into()));
        assert!(!step.named("Other".into()), "the name is proved once");
        (step, shown.unwrap().0)
    };
    let saves = std::cell::RefCell::new(Vec::new());
    let save = |name: String, key: [u8; 32]| {
        saves.borrow_mut().push((name, key));
        Ok(())
    };
    // Three misses.
    let (mut step, shown) = confirming();
    let mut wrong = shown;
    wrong[0] = if shown[0] == b'0' { b'1' } else { b'0' };
    for left in [2, 1] {
        step = match step.confirm(true, &wrong, save) {
            Confirmed::Retry(step) => step,
            Confirmed::Done(..) => panic!("burned with {left} tries left"),
        };
    }
    assert!(matches!(
        step.confirm(true, &shown, save),
        Confirmed::Done(Ok(Confirmation::Paired), _)
    ));
    assert_eq!(saves.borrow().len(), 1, "the third try may still match");
    saves.borrow_mut().clear();
    let (mut step, _) = confirming();
    for _ in 0..2 {
        step = match step.confirm(true, &wrong, save) {
            Confirmed::Retry(step) => step,
            Confirmed::Done(..) => panic!("burned early"),
        };
    }
    assert!(matches!(
        step.confirm(true, &wrong, save),
        Confirmed::Done(Ok(Confirmation::Burned), _)
    ));
    // Expired or a changed counter: the right code saves nothing.
    let (step, shown) = confirming();
    assert!(matches!(
        step.confirm(false, &shown, save),
        Confirmed::Done(Ok(Confirmation::Burned), _)
    ));
    assert!(saves.borrow().is_empty());
    // A match saves once with the proved name and the entering machine's key; a failed save is no pairing.
    let (step, shown) = confirming();
    assert!(matches!(
        step.confirm(true, &shown, save),
        Confirmed::Done(Ok(Confirmation::Paired), _)
    ));
    assert_eq!(*saves.borrow(), vec![("Laptop".to_string(), b.public())]);
    let (step, shown) = confirming();
    assert!(matches!(
        step.confirm(true, &shown, |_, _| Err(std::io::Error::other("full"))),
        Confirmed::Done(Err(_), _)
    ));
}
