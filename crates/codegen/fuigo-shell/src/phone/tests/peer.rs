use std::time::{Duration, Instant};

use fuigo_peer::{
    Address, BoundedId, DeliveryOutcome, Envelope, Hello, HostId, NoticeKind, Op, OperatorKind,
    PeerBase, PeerMode, Reply,
};

use super::*;

const A: &str = "0123456789abcdef0123456789abcdef";
const B: &str = "fedcba9876543210fedcba9876543210";
const OTHER: &str = "00000000000000000000000000000000";

fn hid(text: &str) -> HostId {
    HostId::new(text).unwrap()
}

fn envelope(id: &str) -> Envelope {
    Envelope {
        message_id: id.into(),
        seq: 7,
        from: Address::new(A, "3f2a9c10-aaaa", 3).unwrap(),
        from_name: "lane a".into(),
        from_auto_title: None,
        from_ref: "3f2a9c10".into(),
        from_mode: PeerMode::new(false, PeerBase::AcceptEdits, false),
        from_operator: OperatorKind::Human,
        conversation_id: "c-1".into(),
        hop: 2,
        denied_recently: vec![],
        body: "hi".into(),
    }
}

fn send(id: &str, watch: bool) -> Op {
    Op::Send {
        to: Address::new(B, "9a8b7c6d-bbbb", 1).unwrap(),
        envelope: envelope(id),
        watch,
    }
}

/// Records every host method a machine reached.
#[derive(Default)]
struct Host {
    calls: Vec<String>,
}

impl PeerHost for Host {
    fn list(&mut self, page: u32) -> Reply {
        self.calls.push(format!("list {page}"));
        Reply::List {
            rows: vec![],
            more: false,
        }
    }

    fn send(&mut self, _to: Address, envelope: Envelope) -> Reply {
        self.calls.push(format!("send {}", envelope.message_id));
        Reply::Send {
            outcome: DeliveryOutcome::Delivered {},
        }
    }

    fn notice(&mut self, message_id: BoundedId, _kind: NoticeKind) -> Reply {
        self.calls.push(format!("notice {}", message_id.as_str()));
        Reply::Notice {}
    }
}

/// Two machines over an in-memory tunnel: each written record reaches the other side whole and in order.
struct Pair {
    a: Exchange,
    b: Exchange,
    a_host: Host,
    b_host: Host,
    now: Instant,
}

impl Pair {
    fn new() -> Self {
        let now = Instant::now();
        let (a, discovery) = Exchange::new(Side::Initiator, hid(A), now).unwrap();
        let (b, nothing) = Exchange::new(Side::Responder, hid(B), now).unwrap();
        assert!(nothing.is_empty(), "the responder waits for the hello");
        let mut pair = Self {
            a,
            b,
            a_host: Host::default(),
            b_host: Host::default(),
            now,
        };
        let (a_seen, b_seen) = pair.run(discovery, vec![]);
        assert_eq!(a_seen, [Step::Discovered(hid(B))]);
        assert_eq!(b_seen, [Step::Discovered(hid(A))]);
        pair
    }

    /// Deliver `from_a` to B and `from_b` to A until nothing is written; return what each side reported.
    fn run(&mut self, mut from_a: Vec<Step>, mut from_b: Vec<Step>) -> (Vec<Step>, Vec<Step>) {
        let (mut a_seen, mut b_seen) = (Vec::new(), Vec::new());
        while !(from_a.is_empty() && from_b.is_empty()) {
            for step in std::mem::take(&mut from_a) {
                match step {
                    Step::Write(bytes) => {
                        from_b.extend(self.b.receive(self.now, &bytes, &mut self.b_host).unwrap())
                    }
                    other => a_seen.push(other),
                }
            }
            for step in std::mem::take(&mut from_b) {
                match step {
                    Step::Write(bytes) => {
                        from_a.extend(self.a.receive(self.now, &bytes, &mut self.a_host).unwrap())
                    }
                    other => b_seen.push(other),
                }
            }
        }
        (a_seen, b_seen)
    }
}

fn writes(steps: Vec<Step>) -> Vec<Vec<u8>> {
    steps
        .into_iter()
        .map(|step| match step {
            Step::Write(bytes) => bytes,
            other => panic!("expected a write, got {other:?}"),
        })
        .collect()
}

fn record<T: serde::Serialize>(side: Side, seq: u32, phase: u8, message: &T) -> Vec<u8> {
    Record::encode(side, seq, phase, &local_frame(message).unwrap()).unwrap()
}

fn framed(json: &[u8]) -> Vec<u8> {
    let mut frame = (json.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(json);
    frame
}

/// §3.2 records: the F1 JSON goes in and comes out byte for byte (spacing and escapes kept), the length prefix is
/// checked and restored, and every bound holds on both ends.
#[test]
fn a_record_carries_the_f1_json_byte_for_byte_within_its_bounds() {
    let json = br#"{ "version" : 1,"host_id":"0123456789abcdef0123456789abcdef" }"#;
    let bytes = Record::encode(Side::Responder, 7, 1, &framed(json)).unwrap();
    assert!(
        bytes.starts_with(br#"{"op":"exchange","side":2,"seq":7,"phase":1,"frame":{ "version""#)
    );
    let decoded = Record::decode(&bytes).unwrap();
    assert_eq!(
        (decoded.side, decoded.seq, decoded.phase),
        (Side::Responder, 7, 1)
    );
    assert_eq!(decoded.json, json);
    assert_eq!(decoded.local_frame().unwrap(), framed(json));
    // A wrong length prefix, a phase past 3 or a value with something after it never becomes a record.
    let mut wrong = framed(json);
    wrong[3] ^= 1;
    assert_eq!(
        Record::encode(Side::Initiator, 1, 0, &wrong),
        Err(ExchangeError::Malformed)
    );
    assert_eq!(
        Record::encode(Side::Initiator, 1, 4, &framed(json)),
        Err(ExchangeError::Malformed)
    );
    assert_eq!(
        Record::encode(Side::Initiator, 1, 0, &framed(b"{} {}")),
        Err(ExchangeError::Malformed)
    );
    // The raw value up to 65,536 bytes, at the largest seq, fits the 65,600-byte record; one more byte does not.
    let string = |len: usize| format!("\"{}\"", "a".repeat(len - 2)).into_bytes();
    let largest = Record::encode(Side::Initiator, u32::MAX, 3, &framed(&string(MAX_RAW))).unwrap();
    assert!(largest.len() <= MAX_RECORD);
    assert_eq!(
        Record::decode(&largest)
            .unwrap()
            .local_frame()
            .unwrap()
            .len(),
        MAX_RESTORED
    );
    assert_eq!(
        Record::encode(Side::Initiator, 1, 0, &framed(&string(MAX_RAW + 1))),
        Err(ExchangeError::TooLarge)
    );
    // Receipt: the record bound before parsing, the raw bound on its own, and a strict shape.
    let mut over = largest.clone();
    over.splice(1..1, b" ".repeat(MAX_RECORD + 1 - largest.len()));
    assert_eq!(Record::decode(&over), Err(ExchangeError::TooLarge));
    let prefix = br#"{"op":"exchange","side":1,"seq":0,"phase":0,"frame":"#;
    let raw_over = [&prefix[..], &string(MAX_RAW + 1), b"}"].concat();
    assert!(raw_over.len() <= MAX_RECORD);
    assert_eq!(Record::decode(&raw_over), Err(ExchangeError::TooLarge));
    for bad in [
        &br#"{"side":1,"op":"exchange","seq":0,"phase":0,"frame":{}}"#[..],
        br#"{"op":"exchange","side":1,"seq":0,"phase":0,"frame":{},"more":1}"#,
        br#"{"op":"exchange","side":3,"seq":0,"phase":0,"frame":{}}"#,
        br#"{"op":"exchange","side":1,"seq":0,"phase":4,"frame":{}}"#,
        br#"{"op":"exchange","side":1,"seq":-1,"phase":0,"frame":{}}"#,
        br#"{"op":"exchange","side":1,"seq":0,"phase":0}"#,
        br#"{"op":"exchange","side":1,"seq":0,"phase":0,"frame":{}} {}"#,
        br#"{"op":"exchange","side":1,"seq":0,"seq":1,"phase":0,"frame":{}}"#,
    ] {
        assert_eq!(
            Record::decode(bad),
            Err(ExchangeError::Malformed),
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
}

/// Discovery pins each inbox; then each side asks on its own count, one request outstanding each way, both at once.
#[test]
fn discovery_then_hello_hello_op_reply_each_way() {
    let mut pair = Pair::new();
    let now = pair.now;
    let ask = pair.a.request(now, Op::List { page: 0 }).unwrap();
    let (a_seen, _) = pair.run(ask, vec![]);
    assert_eq!(
        a_seen,
        [Step::Answered(Answer::Reply(Reply::List {
            rows: vec![],
            more: false
        }))]
    );
    assert_eq!(pair.b_host.calls, ["list 0"]);
    // Both ask at the same time; a second request of one side waits for its first.
    let from_a = pair.a.request(now, send("m-1", false)).unwrap();
    assert_eq!(
        pair.a.request(now, Op::List { page: 0 }),
        Err(RequestError::Busy)
    );
    let notice = Op::Notice {
        message_id: BoundedId::new("m-0").unwrap(),
        kind: NoticeKind::Released,
    };
    let from_b = pair.b.request(now, notice).unwrap();
    let (a_seen, b_seen) = pair.run(from_a, from_b);
    assert_eq!(
        a_seen,
        [Step::Answered(Answer::Reply(Reply::Send {
            outcome: DeliveryOutcome::Delivered {}
        }))]
    );
    assert_eq!(b_seen, [Step::Answered(Answer::Reply(Reply::Notice {}))]);
    assert_eq!(pair.b_host.calls, ["list 0", "send m-1"]);
    assert_eq!(pair.a_host.calls, ["notice m-0"]);
    // Requests use their own numbers: A's third and B's second.
    let next = writes(pair.a.request(now, Op::List { page: 1 }).unwrap());
    assert_eq!(Record::decode(&next[0]).unwrap().seq, 3);
    let next = writes(pair.b.request(now, Op::List { page: 1 }).unwrap());
    assert_eq!(Record::decode(&next[0]).unwrap().seq, 2);
}

/// The allowlist runs before any host method: Roster, Stop and a watch are never sent by this machine, and when
/// another machine sends them they are answered `unavailable` without reaching the host. Unknown ops, extra fields
/// and a request before discovery are refused.
#[test]
fn only_list_send_and_notice_reach_the_host() {
    let mut pair = Pair::new();
    let now = pair.now;
    let session = BoundedId::new("3f2a9c10").unwrap();
    for op in [
        Op::Roster { page: 0 },
        Op::Stop {
            session_ref: session.clone(),
        },
        send("m-w", true),
    ] {
        assert_eq!(pair.a.request(now, op), Err(RequestError::NotOffered));
    }
    // A hostile machine writes them anyway.
    let mut seq = 0;
    for op in [
        Op::Roster { page: 0 },
        Op::Stop {
            session_ref: session.clone(),
        },
        send("m-w", true),
        Op::List { page: 0 },
    ] {
        seq += 1;
        let hello = record(Side::Initiator, seq, 0, &Hello::new(hid(A)));
        assert_eq!(
            writes(pair.b.receive(now, &hello, &mut pair.b_host).unwrap()).len(),
            1
        );
        let reply = writes(
            pair.b
                .receive(now, &record(Side::Initiator, seq, 2, &op), &mut pair.b_host)
                .unwrap(),
        );
        let reply: Reply = parse(&Record::decode(&reply[0]).unwrap()).unwrap();
        if seq < 4 {
            assert_eq!(reply, unavailable(), "op {seq}");
            assert!(pair.b_host.calls.is_empty(), "op {seq} reached the host");
        }
    }
    assert_eq!(pair.b_host.calls, ["list 0"], "the control reaches it");
    // An op the F1 set does not know, or a known one with an extra field: refused, nothing called.
    for (bad, json) in [
        (5, &br#"{"op":"peek","session_ref":"x"}"#[..]),
        (5, br#"{"op":"list","page":0,"watch":true}"#),
    ] {
        let mut fresh = Pair::new();
        let hello = record(Side::Initiator, 1, 0, &Hello::new(hid(A)));
        fresh.b.receive(now, &hello, &mut fresh.b_host).unwrap();
        let op = Record::encode(Side::Initiator, 1, 2, &framed(json)).unwrap();
        assert_eq!(
            fresh.b.receive(now, &op, &mut fresh.b_host),
            Err(ExchangeError::Malformed),
            "{bad}"
        );
        assert!(fresh.b_host.calls.is_empty());
    }
    // Nothing is asked before the other inbox answered its hello.
    let (mut lone, _) = Exchange::new(Side::Responder, hid(B), now).unwrap();
    assert_eq!(
        lone.request(now, Op::List { page: 0 }),
        Err(RequestError::NotDiscovered)
    );
}

/// Wrong numbers, phases, sides and replies end the exchange before any effect.
#[test]
fn records_out_of_order_or_of_the_wrong_kind_are_refused_before_any_effect() {
    let now = Instant::now();
    let hello = |seq| record(Side::Initiator, seq, 0, &Hello::new(hid(A)));
    let list = |seq| record(Side::Initiator, seq, 2, &Op::List { page: 0 });
    let cases: Vec<(&str, Vec<Vec<u8>>)> = vec![
        ("op without hello", vec![list(1)]),
        ("skipped number", vec![hello(2)]),
        ("second hello while one is open", vec![hello(1), hello(2)]),
        ("op of another number", vec![hello(1), list(2)]),
        ("discovery again", vec![hello(0)]),
        (
            "a reply to nothing",
            vec![record(Side::Responder, 1, 3, &Reply::Notice {})],
        ),
        (
            "a hello of another inbox",
            vec![record(Side::Initiator, 1, 0, &Hello::new(hid(OTHER)))],
        ),
    ];
    for (name, records) in cases {
        let mut pair = Pair::new();
        let (last, before) = records.split_last().unwrap();
        for record in before {
            pair.b.receive(now, record, &mut pair.b_host).unwrap();
        }
        assert!(
            pair.b.receive(now, last, &mut pair.b_host).is_err(),
            "{name}"
        );
        assert!(pair.b_host.calls.is_empty(), "{name}");
    }
    // Discovery only from the initiator: a responder-side seq 0 hello is refused by the initiator.
    let mut pair = Pair::new();
    let theirs = record(Side::Responder, 0, 0, &Hello::new(hid(B)));
    assert!(pair.a.receive(now, &theirs, &mut pair.a_host).is_err());
    // A reply of the wrong kind to a send: refused, and the send may have been delivered.
    let mut pair = Pair::new();
    let hello = writes(pair.a.request(now, send("m-2", false)).unwrap());
    let back = writes(pair.b.receive(now, &hello[0], &mut pair.b_host).unwrap());
    let op = writes(pair.a.receive(now, &back[0], &mut pair.a_host).unwrap());
    assert_eq!(Record::decode(&op[0]).unwrap().phase, 2);
    let wrong = record(
        Side::Initiator,
        1,
        3,
        &Reply::List {
            rows: vec![],
            more: false,
        },
    );
    assert_eq!(
        pair.a.receive(now, &wrong, &mut pair.a_host),
        Err(ExchangeError::UnexpectedReply)
    );
    assert_eq!(pair.a.broken(), Some(Answer::MayHaveBeenDelivered));
}

/// Deadlines: a send whose op went out and got no answer within 10 s is "may have been delivered" and is never resent;
/// a request that never went out is a plain timeout; a late reply is ignored.
#[test]
fn a_send_without_an_answer_may_have_been_delivered_and_is_never_resent() {
    assert_eq!(
        MAY_HAVE_BEEN_DELIVERED,
        "may have been delivered; do not resend without checking"
    );
    let mut pair = Pair::new();
    let now = pair.now;
    let hello = writes(pair.a.request(now, send("m-3", false)).unwrap());
    let back = writes(pair.b.receive(now, &hello[0], &mut pair.b_host).unwrap());
    let op = writes(pair.a.receive(now, &back[0], &mut pair.a_host).unwrap());
    assert!(
        pair.a
            .tick(now + OP_DEADLINE - Duration::from_millis(1))
            .is_empty()
    );
    assert_eq!(
        pair.a.tick(now + OP_DEADLINE),
        [Step::Answered(Answer::MayHaveBeenDelivered)],
        "no write: nothing is resent"
    );
    assert!(pair.a.tick(now + OP_DEADLINE * 2).is_empty());
    // The op arrives late; its reply is ignored, and the next request starts fresh.
    let reply = writes(pair.b.receive(now, &op[0], &mut pair.b_host).unwrap());
    assert_eq!(pair.b_host.calls, ["send m-3"]);
    assert_eq!(pair.a.receive(now, &reply[0], &mut pair.a_host), Ok(vec![]));
    // A request whose op never went out: a timeout, safe to retry by hand.
    let later = now + OP_DEADLINE * 3;
    pair.a.request(later, send("m-4", false)).unwrap();
    assert_eq!(
        pair.a.tick(later + OP_DEADLINE),
        [Step::Answered(Answer::NotSent(Failure::TimedOut))]
    );
    // A tunnel lost mid-send says the same as the deadline, once.
    let mut pair = Pair::new();
    let hello = writes(pair.a.request(now, send("m-5", false)).unwrap());
    let back = writes(pair.b.receive(now, &hello[0], &mut pair.b_host).unwrap());
    pair.a.receive(now, &back[0], &mut pair.a_host).unwrap();
    assert_eq!(pair.a.broken(), Some(Answer::MayHaveBeenDelivered));
    assert_eq!(pair.a.broken(), None);
}

/// Another wire version or another inbox behind the pinned endpoint: fixed update guidance, nothing pinned or sent.
/// Review M1: a deferred op answered late (the leader held the Inbound) never becomes the reply to the next op. A
/// gives up on Send #1 at its deadline and sends #2; B, which took #1 a moment later, then gets #1's reply from its
/// host: it writes nothing, and #2 gets its own reply.
#[test]
fn a_late_deferred_reply_never_answers_the_next_op() {
    let mut pair = Pair::new();
    let now = pair.now;
    let b_late = now + Duration::from_secs(1);
    let hello = writes(pair.a.request(now, send("m-1", false)).unwrap());
    let back = writes(pair.b.receive_deferred(now, &hello[0]).unwrap());
    let op = writes(pair.a.receive(now, &back[0], &mut pair.a_host).unwrap());
    let served = pair.b.receive_deferred(b_late, &op[0]).unwrap();
    let [Step::Serve(first, _)] = served.as_slice() else {
        panic!("deferred: {served:?}");
    };
    let later = now + OP_DEADLINE;
    assert_eq!(
        pair.a.tick(later),
        [Step::Answered(Answer::MayHaveBeenDelivered)]
    );
    let hello = writes(pair.a.request(later, send("m-2", false)).unwrap());
    let back = writes(pair.b.receive_deferred(later, &hello[0]).unwrap());
    let op = writes(pair.a.receive(later, &back[0], &mut pair.a_host).unwrap());
    let served = pair.b.receive_deferred(later, &op[0]).unwrap();
    let [Step::Serve(second, _)] = served.as_slice() else {
        panic!("deferred: {served:?}");
    };
    let delivered = Reply::Send {
        outcome: DeliveryOutcome::Delivered {},
    };
    let refused = Reply::Send {
        outcome: DeliveryOutcome::Rejected {
            reason: fuigo_peer::RejectReason::Unavailable,
        },
    };
    assert_eq!(
        pair.b.reply(later, *first, delivered),
        Ok(vec![]),
        "#1's late reply writes nothing"
    );
    let own = writes(pair.b.reply(later, *second, refused.clone()).unwrap());
    assert_eq!(
        pair.a.receive(later, &own[0], &mut pair.a_host),
        Ok(vec![Step::Answered(Answer::Reply(refused))]),
        "#2 gets its own reply"
    );
}

#[test]
fn another_version_or_inbox_gets_update_guidance() {
    let now = Instant::now();
    let (mut a, discovery) = Exchange::new(Side::Initiator, hid(A), now).unwrap();
    assert_eq!(writes(discovery).len(), 1);
    let newer = record(
        Side::Initiator,
        0,
        1,
        &serde_json::json!({"version": 2, "host_id": B}),
    );
    assert_eq!(
        a.receive(now, &newer, &mut Host::default()).unwrap(),
        [Step::Answered(Answer::NotSent(Failure::Update)), Step::End]
    );
    assert_eq!(a.peer(), None);
    let mut pair = Pair::new();
    pair.a.request(now, Op::List { page: 0 }).unwrap();
    let other = record(Side::Initiator, 1, 1, &Hello::new(hid(OTHER)));
    assert_eq!(
        pair.a.receive(now, &other, &mut pair.a_host).unwrap(),
        [Step::Answered(Answer::NotSent(Failure::Update))]
    );
    assert_eq!(pair.a.peer(), Some(&hid(B)));
    assert!(UPDATE_GUIDANCE.contains("Update both machines"));
}

/// REVIEW-2 item 4: a written record may hold message text; its `Debug` shows the length only.
#[test]
fn a_written_record_debugs_as_its_length() {
    let mut pair = Pair::new();
    let now = pair.now;
    let hello = writes(pair.a.request(now, send("m-9", false)).unwrap());
    let back = writes(pair.b.receive(now, &hello[0], &mut pair.b_host).unwrap());
    let op = pair.a.receive(now, &back[0], &mut pair.a_host).unwrap();
    let [Step::Write(record)] = op.as_slice() else {
        panic!("expected the op record")
    };
    let shown = format!("{op:?}");
    assert_eq!(shown, format!("[Write {{ len: {} }}]", record.len()));
    assert!(!shown.contains(&format!("{:?}", &record[..8])));
}

/// REVIEW-2 item 5: the answering side replies to another version with its own hello before it stops, so the asking
/// side shows the update guidance instead of a broken exchange; then nothing more is served.
#[test]
fn another_version_hears_this_version_before_the_exchange_stops() {
    let now = Instant::now();
    let (mut b, _) = Exchange::new(Side::Responder, hid(B), now).unwrap();
    let newer = record(
        Side::Initiator,
        0,
        0,
        &serde_json::json!({"version": 2, "host_id": A}),
    );
    let mut steps = b.receive(now, &newer, &mut Host::default()).unwrap();
    assert_eq!(steps.pop(), Some(Step::End), "then the tunnel ends");
    let answer = writes(steps);
    assert_eq!(answer.len(), 1);
    let reply = Record::decode(&answer[0]).unwrap();
    assert_eq!(
        (reply.side, reply.seq, reply.phase),
        (Side::Initiator, 0, 1)
    );
    let hello: Hello = parse(&reply).unwrap();
    assert!(hello.version_matches() && hello.host_id == hid(B));
    assert_eq!(b.peer(), None, "nothing pinned");
    let again = record(Side::Initiator, 0, 0, &Hello::new(hid(A)));
    assert_eq!(
        b.receive(now, &again, &mut Host::default()),
        Err(ExchangeError::OutOfOrder)
    );
    assert_eq!(
        b.request(now, Op::List { page: 0 }),
        Err(RequestError::Exhausted)
    );
}

/// REVIEW-2 item 6: a discovery that times out (or meets another version, above) ends the tunnel with `End` instead
/// of leaving an exchange that can never send.
#[test]
fn a_failed_discovery_ends_the_tunnel() {
    let now = Instant::now();
    let (mut a, discovery) = Exchange::new(Side::Initiator, hid(A), now).unwrap();
    assert_eq!(writes(discovery).len(), 1);
    assert_eq!(
        a.tick(now + OP_DEADLINE),
        [
            Step::Answered(Answer::NotSent(Failure::TimedOut)),
            Step::End
        ]
    );
    assert_eq!(
        a.request(now, Op::List { page: 0 }),
        Err(RequestError::Exhausted)
    );
    assert_eq!(format!("{:?}", Step::End), "End");
}
