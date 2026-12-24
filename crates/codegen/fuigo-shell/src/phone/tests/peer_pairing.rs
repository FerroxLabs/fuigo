use super::*;

const RELAY: &str = "wss://relay.test/v1/remote/ws";
const SUB: Uuid = Uuid::from_u128(7);
const NOW: u64 = 1_000;
const A_E: Endpoint = [1; 8];
const B_E: Endpoint = [2; 8];
const A_M: [u8; 16] = [0xA0; 16];
const B_M: [u8; 16] = [0xB0; 16];

fn ctx(machine_id: [u8; 16], endpoint: Endpoint, label: &str) -> Context {
    Context {
        sub: SUB,
        counter: 3,
        machine_id,
        endpoint,
        label: label.to_owned(),
        key: PeerKey::generate().expect("key"),
    }
}

fn presence() -> Vec<MachineSeen> {
    vec![
        MachineSeen {
            endpoint: A_E,
            machine_id: A_M,
            label: "Desk".to_owned(),
        },
        MachineSeen {
            endpoint: B_E,
            machine_id: B_M,
            label: "Laptop".to_owned(),
        },
    ]
}

#[derive(Default)]
struct Saved(Vec<PeerRow>, bool);

impl Saved {
    fn save(&mut self) -> impl FnMut(PeerRow, &PeerKey) -> std::io::Result<()> + '_ {
        move |row, _| {
            if self.1 {
                return Err(std::io::Error::other("read-only"));
            }
            self.0.push(row);
            Ok(())
        }
    }
}

/// Hand every frame of `out` to `to` (the relay overwrites the source with `from`).
fn deliver(
    out: Vec<Outgoing>,
    from: Endpoint,
    to: &mut MachinePairing,
    saved: &mut Saved,
) -> (Vec<Outgoing>, Vec<PairingEvent>) {
    let mut replies = Vec::new();
    let mut events = Vec::new();
    for frame in out {
        let (more, said) = to.frame(
            frame.kind,
            from,
            &frame.payload,
            &presence(),
            NOW + 1,
            &mut saved.save(),
        );
        replies.extend(more);
        events.extend(said);
    }
    (replies, events)
}

struct Both {
    a: MachinePairing,
    b: MachinePairing,
    a_saved: Saved,
    b_saved: Saved,
}

/// A shows an offer, B enters it, IK and both hellos run; B is asked to consent.
fn until_consent() -> (Both, Vec<PairingEvent>) {
    let (mut a, paste) = MachinePairing::offer(ctx(A_M, A_E, "Desk"), NOW, RELAY).expect("offer");
    let (mut b, out) =
        MachinePairing::enter(ctx(B_M, B_E, "Laptop"), &paste, RELAY, &presence(), NOW)
            .expect("enter");
    let (mut a_saved, mut b_saved) = (Saved::default(), Saved::default());
    assert_eq!(out[0].kind, IK1);
    let (out, events) = deliver(out, B_E, &mut a, &mut a_saved);
    assert!(events.is_empty() && out[0].kind == IK2);
    let (out, events) = deliver(out, A_E, &mut b, &mut b_saved);
    assert!(events.is_empty() && out[0].kind == IK_DATA, "B's hello");
    let (out, events) = deliver(out, B_E, &mut a, &mut a_saved);
    assert!(
        events.is_empty(),
        "A is not prompted before B consents: {events:?}"
    );
    let (out, events) = deliver(out, A_E, &mut b, &mut b_saved);
    assert!(out.is_empty());
    (
        Both {
            a,
            b,
            a_saved,
            b_saved,
        },
        events,
    )
}

fn code_of(events: &[PairingEvent]) -> String {
    events
        .iter()
        .find_map(|event| match event {
            PairingEvent::ShowCode(code) => Some(code.clone()),
            _ => None,
        })
        .expect("a code")
}

#[test]
fn a_paste_round_trips_and_its_decoder_is_strict() {
    let (a, paste) = MachinePairing::offer(ctx(A_M, A_E, "Desk"), NOW, RELAY).expect("offer");
    assert!(paste.starts_with(PASTE_PREFIX));
    let offer = PeerOffer::decode(&paste, RELAY, NOW).expect("decodes");
    assert_eq!(
        (offer.machine_id, offer.endpoint, offer.label.as_str()),
        (A_M, A_E, "Desk")
    );
    assert_eq!(offer.expires, NOW + OFFER_SECONDS);
    assert_eq!(offer.peer_static, a.ctx.key.public());
    let body = paste.strip_prefix(PASTE_PREFIX).expect("prefix");
    for bad in [
        format!("fuigo-peer:{body}"),
        format!("{PASTE_PREFIX}{body}="),
        format!("https://app.murage.ai/#pair={body}"),
        format!("{PASTE_PREFIX}{}", &body[..body.len() - 1]),
    ] {
        assert_eq!(
            PeerOffer::decode(&bad, RELAY, NOW).err(),
            Some(PairError::InvalidOffer),
            "{bad}"
        );
    }
    assert!(
        PeerOffer::decode(&paste, "wss://other.test/ws", NOW).is_err(),
        "another relay"
    );
    assert!(
        PeerOffer::decode(&paste, RELAY, NOW + OFFER_SECONDS).is_err(),
        "expired"
    );
    // A phone offer is not a machine offer.
    assert!(
        super::super::offer::Offer::from_link_with_pins(
            &paste,
            "https://app.murage.ai",
            RELAY,
            NOW
        )
        .is_err()
    );
}

#[test]
fn two_machines_pair_after_consent_and_the_typed_code() {
    let (mut both, events) = until_consent();
    let [
        PairingEvent::AskConsent {
            label,
            fingerprint: shown,
        },
    ] = events.as_slice()
    else {
        panic!("B asks for consent: {events:?}");
    };
    assert_eq!(label, "Desk");
    assert_eq!(*shown, fingerprint(&both.a.ctx.key.public()));
    let (out, events) = both.b.consent();
    let code = code_of(&events);
    assert_eq!(code.len(), 6);
    let (out, events) = deliver(out, B_E, &mut both.a, &mut both.a_saved);
    assert!(out.is_empty());
    assert_eq!(
        events,
        vec![PairingEvent::TypeCode {
            label: "Laptop".to_owned(),
            fingerprint: fingerprint(&both.b.ctx.key.public()),
        }]
    );
    let (out, events) = both.a.typed(
        code.to_lowercase().as_bytes(),
        NOW + 2,
        &mut both.a_saved.save(),
    );
    assert!(events.is_empty(), "A waits for B's saved: {events:?}");
    let (out, b_events) = deliver(out, A_E, &mut both.b, &mut both.b_saved);
    let (out, a_events) = deliver(out, B_E, &mut both.a, &mut both.a_saved);
    assert!(out.is_empty());
    let [a_row] = both.a_saved.0.as_slice() else {
        panic!("A saved once")
    };
    let [b_row] = both.b_saved.0.as_slice() else {
        panic!("B saved once")
    };
    assert_eq!(
        a_row.pair_ref, b_row.pair_ref,
        "one pair reference, chosen by A"
    );
    assert_eq!(
        (a_row.machine_id, a_row.peer_static_public),
        (B_M, both.b.ctx.key.public())
    );
    assert_eq!(
        (b_row.machine_id, b_row.peer_static_public),
        (A_M, both.a.ctx.key.public())
    );
    assert_eq!(
        (a_row.label.as_str(), b_row.label.as_str()),
        ("Laptop", "Desk")
    );
    assert!(
        !a_row.deliver_without_asking && !b_row.deliver_without_asking,
        "the choice starts off on both ends"
    );
    assert_eq!(
        (a_row.peer_pairing_counter, b_row.peer_pairing_counter),
        (3, 3)
    );
    assert_eq!(
        a_events,
        vec![PairingEvent::Paired {
            label: "Laptop".to_owned(),
            pair_ref: a_row.pair_ref
        }]
    );
    assert_eq!(
        b_events,
        vec![PairingEvent::Paired {
            label: "Desk".to_owned(),
            pair_ref: b_row.pair_ref
        }]
    );
    assert!(!both.a.live() && !both.b.live());
}

#[test]
fn three_wrong_codes_burn_and_nothing_is_saved() {
    let (mut both, _) = until_consent();
    let (out, events) = both.b.consent();
    let code = code_of(&events);
    deliver(out, B_E, &mut both.a, &mut both.a_saved);
    let wrong = if code == "000000" { "111111" } else { "000000" };
    let (_, events) = both
        .a
        .typed(wrong.as_bytes(), NOW + 2, &mut both.a_saved.save());
    assert_eq!(events, vec![PairingEvent::WrongCode { left: 2 }]);
    let (_, events) = both.a.typed(b"short", NOW + 2, &mut both.a_saved.save());
    assert_eq!(events, vec![PairingEvent::WrongCode { left: 1 }]);
    let (out, events) = both
        .a
        .typed(wrong.as_bytes(), NOW + 2, &mut both.a_saved.save());
    assert_eq!(events, vec![PairingEvent::Failed(WRONG_CODE)]);
    let (_, events) = deliver(out, A_E, &mut both.b, &mut both.b_saved);
    assert_eq!(events, vec![PairingEvent::Failed(STOPPED)], "B is told");
    let (_, events) = both
        .a
        .typed(code.as_bytes(), NOW + 2, &mut both.a_saved.save());
    assert!(events.is_empty(), "a burned attempt takes no more codes");
    assert!(both.a_saved.0.is_empty() && both.b_saved.0.is_empty());
}

#[test]
fn a_second_handshake_on_the_offer_burns_it() {
    let (mut a, paste) = MachinePairing::offer(ctx(A_M, A_E, "Desk"), NOW, RELAY).expect("offer");
    let (_b, out) = MachinePairing::enter(ctx(B_M, B_E, "Laptop"), &paste, RELAY, &presence(), NOW)
        .expect("enter");
    let mut saved = Saved::default();
    deliver(out, B_E, &mut a, &mut saved);
    let mut rows = presence();
    rows.push(MachineSeen {
        endpoint: [3; 8],
        machine_id: [0xC0; 16],
        label: "Other".to_owned(),
    });
    let (_c, out) =
        MachinePairing::enter(ctx([0xC0; 16], [3; 8], "Other"), &paste, RELAY, &rows, NOW)
            .expect("enter");
    let (out, events) = deliver(out, [3; 8], &mut a, &mut saved);
    assert_eq!(events, vec![PairingEvent::Failed(ANOTHER_MACHINE)]);
    assert!(
        out.iter().all(|frame| frame.to == B_E),
        "only the first machine is told"
    );
    assert!(!a.live());
}

#[test]
fn entering_needs_the_offering_machine_in_presence_and_never_pairs_with_itself() {
    let (a, paste) = MachinePairing::offer(ctx(A_M, A_E, "Desk"), NOW, RELAY).expect("offer");
    let wrong_id = vec![MachineSeen {
        endpoint: A_E,
        machine_id: [9; 16],
        label: "Desk".to_owned(),
    }];
    let entered = MachinePairing::enter(ctx(B_M, B_E, "Laptop"), &paste, RELAY, &wrong_id, NOW);
    assert_eq!(entered.err(), Some(PairError::NotPresent));
    let entered = MachinePairing::enter(ctx(B_M, B_E, "Laptop"), &paste, RELAY, &[], NOW);
    assert_eq!(entered.err(), Some(PairError::NotPresent));
    let own = Context {
        key: PeerKey::from_bytes(*a.ctx.key.private()),
        ..ctx(A_M, [4; 8], "Desk")
    };
    let entered = MachinePairing::enter(own, &paste, RELAY, &presence(), NOW);
    assert_eq!(entered.err(), Some(PairError::OwnOffer));
}

#[test]
fn a_hello_naming_another_machine_fails_the_attempt() {
    // B's endpoint is listed with B_M, but B proves another machine ID in its hello.
    let (mut a, paste) = MachinePairing::offer(ctx(A_M, A_E, "Desk"), NOW, RELAY).expect("offer");
    let (mut b, out) = MachinePairing::enter(
        ctx([0xEE; 16], B_E, "Laptop"),
        &paste,
        RELAY,
        &presence(),
        NOW,
    )
    .expect("enter");
    let (mut a_saved, mut b_saved) = (Saved::default(), Saved::default());
    // The prologue binds both machine IDs: A's answer fails before any hello, and nothing goes back.
    let (out, events) = deliver(out, B_E, &mut a, &mut a_saved);
    assert_eq!(events, vec![PairingEvent::Failed(FAILED)]);
    assert!(out.is_empty());
    assert!(b.live() && b_saved.0.is_empty());
    assert_eq!(
        b.tick(NOW + OFFER_SECONDS).1,
        vec![PairingEvent::Failed(EXPIRED)]
    );
}

#[test]
fn expiry_loss_and_cancel_end_the_attempt_and_a_lost_acknowledgement_is_incomplete() {
    let (mut both, _) = until_consent();
    let (_, events) = both.b.tick(NOW + OFFER_SECONDS);
    assert_eq!(events, vec![PairingEvent::Failed(EXPIRED)]);
    let (mut both, _) = until_consent();
    assert!(
        both.a.lost([9; 8]).is_empty(),
        "another endpoint changes nothing"
    );
    assert_eq!(both.a.lost(B_E), vec![PairingEvent::Failed(LOST)]);
    let (out, events) = both.b.cancel();
    assert_eq!(events, vec![PairingEvent::Failed(CANCELLED)]);
    assert_eq!(out.len(), 1, "the other side is told");
    // A saves, B never answers: incomplete after the wait, never paired.
    let (mut both, _) = until_consent();
    let (out, events) = both.b.consent();
    deliver(out, B_E, &mut both.a, &mut both.a_saved);
    let code = code_of(&events);
    both.a
        .typed(code.as_bytes(), NOW + 2, &mut both.a_saved.save());
    assert_eq!(both.a_saved.0.len(), 1);
    assert!(both.a.tick(NOW + 3).1.is_empty());
    assert_eq!(
        both.a.tick(NOW + 2 + SAVED_WAIT_SECONDS).1,
        vec![PairingEvent::Incomplete]
    );
}

#[test]
fn a_failed_save_pairs_nothing_and_tells_the_other_side() {
    let (mut both, _) = until_consent();
    let (out, events) = both.b.consent();
    deliver(out, B_E, &mut both.a, &mut both.a_saved);
    both.a_saved.1 = true;
    let (out, events) = both.a.typed(
        code_of(&events).as_bytes(),
        NOW + 2,
        &mut both.a_saved.save(),
    );
    assert_eq!(events, vec![PairingEvent::Failed(FAILED)]);
    let (_, events) = deliver(out, A_E, &mut both.b, &mut both.b_saved);
    assert_eq!(events, vec![PairingEvent::Failed(STOPPED)]);
    assert!(both.a_saved.0.is_empty() && both.b_saved.0.is_empty());
}

/// Review N3: the typed code is read as Crockford base32: O is 0, I and L are 1.
#[test]
fn the_typed_code_reads_crockford_look_alikes() {
    for _ in 0..200 {
        let (mut both, _) = until_consent();
        let (out, events) = both.b.consent();
        let code = code_of(&events);
        if !code.contains(['0', '1']) {
            continue;
        }
        deliver(out, B_E, &mut both.a, &mut both.a_saved);
        let typed: String = code
            .chars()
            .enumerate()
            .map(|(at, c)| match c {
                '0' => 'o',
                '1' if at % 2 == 0 => 'I',
                '1' => 'l',
                c => c,
            })
            .collect();
        let (_, events) = both
            .a
            .typed(typed.as_bytes(), NOW + 2, &mut both.a_saved.save());
        assert!(events.is_empty(), "{code} typed as {typed}: {events:?}");
        return;
    }
    panic!("no code with a 0 or a 1 in 200 attempts");
}

#[test]
fn a_new_machine_name_with_a_bidi_control_is_refused() {
    assert!(MachinePairing::offer(ctx(A_M, A_E, "De\u{202E}sk"), NOW, RELAY).is_err());
    // A paste naming the other machine with a bidi control: same length as "Desk", so only the name changes.
    let (_a, paste) = MachinePairing::offer(ctx(A_M, A_E, "Desk"), NOW, RELAY).expect("offer");
    let body = paste.strip_prefix(PASTE_PREFIX).expect("prefix");
    let mut decoded = URL_SAFE_NO_PAD.decode(body).expect("base64");
    let at = decoded.len() - 4;
    assert_eq!(&decoded[at..], b"Desk");
    decoded[at..].copy_from_slice("D\u{202E}".as_bytes());
    let bidi = format!("{PASTE_PREFIX}{}", URL_SAFE_NO_PAD.encode(&decoded));
    assert_eq!(
        PeerOffer::decode(&bidi, RELAY, NOW).err(),
        Some(PairError::InvalidOffer)
    );
}
