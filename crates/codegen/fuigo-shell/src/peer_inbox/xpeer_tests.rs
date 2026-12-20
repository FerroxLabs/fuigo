use std::sync::{Arc, Mutex};

use fuigo_peer::host::HostFuture;
use fuigo_peer::{Address, Envelope, HostId, Op, Reply};

use super::xpeer::{Exchange, Handoff, MachineRequest, RemoteMessage, Route, VerifiedOrigin};
use crate::leader::{ClientId, ServerXpeer};
use crate::session::peer_message::test_envelope;

const A: &str = "0123456789abcdef0123456789abcdef";
const B: &str = "fedcba9876543210fedcba9876543210";

#[derive(Default)]
struct RecordingExchange {
    ops: Mutex<Vec<Op>>,
}

impl Exchange for RecordingExchange {
    fn exchange(&self, op: Op) -> HostFuture<'_, Option<Reply>> {
        Box::pin(async move {
            self.ops.lock().unwrap().push(op);
            Some(Reply::Notice {})
        })
    }
}

pub(crate) struct FakeRoutes {
    route: Arc<Route>,
    recorded: Arc<RecordingExchange>,
}

impl FakeRoutes {
    pub(crate) fn new() -> Self {
        Self::with_pin(1, A)
    }

    pub(crate) fn with_pin(pin: u8, host: &str) -> Self {
        let recorded = Arc::new(RecordingExchange::default());
        let route = Route::fake(
            VerifiedOrigin {
                sub: [0; 16],
                pair: fuigo_peer::host::PairRef([pin; 16]),
                host: HostId::new(host).unwrap(),
                generation: 1,
            },
            "Fixture laptop",
            recorded.clone(),
        );
        Self { route, recorded }
    }

    pub(crate) fn install(&self, directory: &super::directory::PeerDirectory) -> VerifiedOrigin {
        directory.machine_routes.install(Arc::clone(&self.route));
        self.route.origin.clone()
    }

    pub(crate) fn apply(&self, mut env: Envelope) -> (Envelope, RemoteMessage) {
        let origin = RemoteMessage::bind(Arc::clone(&self.route), &mut env).expect("fixture route");
        (env, origin)
    }

    pub(crate) fn choice(&self, enabled: bool) {
        assert!(self.route.set_choice(
            self.route.origin.pair,
            self.route.choice_revision(),
            enabled
        ));
    }

    pub(crate) fn revoke(&self) {
        self.route.invalidate();
    }

    pub(crate) fn sends(&self) -> Vec<Op> {
        self.recorded.ops.lock().unwrap().clone()
    }
}

#[test]
fn choice_is_inbound_only() {
    let a_to_b = FakeRoutes::new();
    let b_to_a = FakeRoutes::with_pin(1, B);
    let c_to_b = FakeRoutes::with_pin(2, A);
    let chosen = |routes: &FakeRoutes| {
        routes
            .route
            .current(&routes.route.origin)
            .unwrap()
            .deliver_without_asking
    };
    assert!(!chosen(&a_to_b) && !chosen(&b_to_a) && !chosen(&c_to_b));
    let review = a_to_b.route.choice_revision();
    a_to_b.choice(true);
    assert!(
        !a_to_b
            .route
            .set_choice(a_to_b.route.origin.pair, review, false)
    );
    assert!(!a_to_b.route.set_choice(
        c_to_b.route.origin.pair,
        a_to_b.route.choice_revision(),
        false
    ));
    assert!(chosen(&a_to_b));
    assert!(!chosen(&b_to_a) && !chosen(&c_to_b));
    a_to_b.choice(false);
    assert!(!chosen(&a_to_b));
    let mut stale = a_to_b.route.origin.clone();
    stale.generation += 1;
    assert!(a_to_b.route.current(&stale).is_none());
}

#[tokio::test]
async fn exact_remote_only() {
    let routes = super::xpeer::Routes::default();
    let first = FakeRoutes::new();
    let second = FakeRoutes::with_pin(2, A);
    routes.install(Arc::clone(&first.route));
    routes.install(Arc::clone(&second.route));
    let host = HostId::new(A).unwrap();
    let got = routes.exact(second.route.origin.pair, &host).unwrap();
    assert!(Arc::ptr_eq(&got, &second.route));
    let mut env = test_envelope("m", "sender", "body");
    env.from = Address::new(B, "foreign", 1).unwrap();
    assert!(RemoteMessage::bind(Arc::clone(&got), &mut env).is_none());
    let collision = FakeRoutes::new();
    routes.install(Arc::clone(&collision.route));
    assert!(routes.exact(first.route.origin.pair, &host).is_none());
    second.revoke();
    assert!(routes.exact(second.route.origin.pair, &host).is_none());
    assert!(first.sends().is_empty() && second.sends().is_empty());
}

#[test]
fn owner_and_server_differ() {
    use crate::leader::protocol::ServerMessage;
    let mut handoff = Handoff::default();
    let host = HostId::new(A).unwrap();
    let owner = ClientId(1);
    let server = ClientId(2);
    assert!(matches!(
        handoff.ready(false, owner, &host),
        ServerMessage::Pong
    ));
    let ServerMessage::Xpeer(ServerXpeer::Ready { generation, .. }) =
        handoff.ready(true, server, &host)
    else {
        panic!("negotiation")
    };
    assert!(!handoff.offer(owner, generation));
    assert!(handoff.offer(server, generation));
    let (checked_tx, mut checked_rx) = tokio::sync::oneshot::channel();
    let (_, _, check) = handoff.request(MachineRequest::Check(checked_tx)).unwrap();
    assert!(handoff.checked(owner, generation, check, true).is_none());
    assert!(handoff.checked(server, generation, check, false).is_none());
    let Some(MachineRequest::Check(checked_tx)) = handoff.checked(server, generation, check, true)
    else {
        panic!("the serving peer's result");
    };
    checked_tx.send(None).unwrap();
    assert_eq!(checked_rx.try_recv().unwrap(), None);
    assert!(handoff.checked(server, generation, check, true).is_none());
    let (reply_tx, mut reply_rx) = tokio::sync::oneshot::channel();
    let (_, _, pending) = handoff.request(MachineRequest::Outbound(reply_tx)).unwrap();
    handoff.detach(server);
    let ServerMessage::Xpeer(ServerXpeer::Ready {
        generation: fresh, ..
    }) = handoff.ready(true, owner, &host)
    else {
        panic!("new handoff")
    };
    assert_ne!(generation, fresh);
    assert!(handoff.offer(owner, fresh));
    assert!(
        handoff
            .checked(server, generation, pending, false)
            .is_none()
    );
    assert_eq!(
        reply_rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    );
}

#[tokio::test]
async fn separate_pair_limits_notice_race_is_plain_and_exact() {
    use crate::session::message_delivery::peer_test_notice_session;
    use fuigo_peer::{BoundedId, DeliveryOutcome, HoldReason, NoticeKind};
    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let home = super::directory::PeerDirectory::new(HostId::new(B).unwrap());
    let sender = FakeRoutes::new();
    let wrong = FakeRoutes::with_pin(2, A);
    home.machine_routes.install(Arc::clone(&sender.route));
    home.machine_routes.install(Arc::clone(&wrong.route));
    let (handle, mut seen) = peer_test_notice_session("sender");
    handle.peer_gate().set_interactive();
    home.register("sender", handle, "sender", "sender").unwrap();
    let target = Address::new(A, "target", 1).unwrap();
    let id = BoundedId::new("one").unwrap();
    assert!(home.note_machine_sent("sender", Arc::clone(&sender.route), id.clone(), target));
    let notice = Op::Notice {
        message_id: id.clone(),
        kind: NoticeKind::Released,
    };
    home.receive_machine(Arc::clone(&wrong.route), notice.clone())
        .await;
    home.receive_machine(Arc::clone(&sender.route), notice.clone())
        .await;
    assert!(seen.try_recv().is_err());
    home.finish_machine_send(
        "sender",
        &sender.route,
        &id,
        &DeliveryOutcome::Held {
            reason: HoldReason::PolicyHold,
            expires_at: 300,
        },
    );
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), seen.recv())
            .await
            .unwrap(),
        Some(("one".into(), NoticeKind::Released))
    );
    home.receive_machine(Arc::clone(&sender.route), notice)
        .await;
    assert!(seen.try_recv().is_err());
}

struct MemoryLink {
    receiver: std::sync::Weak<super::directory::PeerDirectory>,
    origin: VerifiedOrigin,
    drop_send_reply: bool,
    ops: Mutex<Vec<Op>>,
}

impl Exchange for MemoryLink {
    fn exchange(&self, op: Op) -> HostFuture<'_, Option<Reply>> {
        Box::pin(async move {
            let committed_send = matches!(op, Op::Send { .. });
            self.ops.lock().unwrap().push(op.clone());
            let reply = self
                .receiver
                .upgrade()?
                .machine_inbound(&self.origin, op)
                .await;
            if committed_send && self.drop_send_reply {
                None
            } else {
                reply
            }
        })
    }
}

#[tokio::test]
async fn origin_survives_commit_before_reply() {
    use crate::session::message_delivery::peer_test_session;
    use crate::session::peer_admission::PeerSubmit;
    use fuigo_peer::DeliveryOutcome;
    use fuigo_peer::host::PairRef;

    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let home_a = super::directory::PeerDirectory::new(HostId::new(A).unwrap());
    let home_b = super::directory::PeerDirectory::new(HostId::new(B).unwrap());
    let pin = PairRef([7; 16]);
    let a_origin = VerifiedOrigin {
        sub: [0; 16],
        pair: pin,
        host: HostId::new(A).unwrap(),
        generation: 1,
    };
    let b_origin = VerifiedOrigin {
        host: HostId::new(B).unwrap(),
        ..a_origin.clone()
    };
    let link = Arc::new(MemoryLink {
        receiver: Arc::downgrade(&home_b),
        origin: a_origin.clone(),
        drop_send_reply: true,
        ops: Mutex::default(),
    });
    let b_at_a = Route::fake(b_origin, "B", link.clone());
    let a_at_b = Route::fake(a_origin, "A", Arc::new(RecordingExchange::default()));
    home_a.machine_routes.install(b_at_a);
    home_b.machine_routes.install(a_at_b);

    let (a_handle, _) = peer_test_session("a", None);
    a_handle.peer_gate().set_interactive();
    let a = home_a.register("a", a_handle, "same", "same").unwrap();
    let (b_handle, mut received) = peer_test_session(
        "b",
        Some(PeerSubmit::Outcome(DeliveryOutcome::Delivered {})),
    );
    b_handle.peer_gate().set_interactive();
    let b = home_b.register("b", b_handle, "same", "same").unwrap();
    let (acp, _) = peer_test_session("acp", None);
    let acp = home_b.register("acp", acp, "same", "same").unwrap();
    let mut envelope = test_envelope("one-send", "session", "read and reply");
    envelope.from = a;
    assert!(matches!(
        super::tool_host::send_machine(&home_a, "a", pin, acp, envelope.clone(), false)
            .await
            .unwrap(),
        DeliveryOutcome::Rejected { .. }
    ));
    let before = link.ops.lock().unwrap().len();
    assert!(matches!(
        super::tool_host::send_machine(&home_a, "a", pin, b.clone(), envelope.clone(), true)
            .await
            .unwrap(),
        DeliveryOutcome::Rejected { .. }
    ));
    assert_eq!(link.ops.lock().unwrap().len(), before);
    let outcome = super::tool_host::send_machine(&home_a, "a", pin, b, envelope, false)
        .await
        .unwrap();
    assert_eq!(outcome, DeliveryOutcome::Unknown {});
    let got = received.recv().await.unwrap();
    assert_eq!(got.body, "read and reply");
    assert_ne!(got.message_id, "one-send");
    assert_eq!(
        link.ops
            .lock()
            .unwrap()
            .iter()
            .filter(|op| matches!(op, Op::Send { .. }))
            .count(),
        1
    );
    assert!(received.try_recv().is_err());
}

#[tokio::test]
async fn exact_remote_only_cannot_dial_a_local_collision_or_an_acp_session() {
    use crate::session::message_delivery::peer_test_session;
    use crate::session::peer_admission::PeerSubmit;
    use fuigo_peer::host::PairRef;
    use fuigo_peer::{DeliveryOutcome, RejectReason};

    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let home = super::directory::PeerDirectory::new(HostId::new(B).unwrap());
    let sender = FakeRoutes::new();
    home.machine_routes.install(Arc::clone(&sender.route));
    let answer = Some(PeerSubmit::Outcome(DeliveryOutcome::Delivered {}));
    let (main, mut main_received) = peer_test_session("main", answer.clone());
    main.peer_gate().set_interactive();
    let main = home.register("main", main, "main", "ref").unwrap();
    let (acp, mut acp_received) = peer_test_session("acp", answer);
    let acp = home.register("acp", acp, "acp", "ref").unwrap();
    let mut local_env = test_envelope("local-copy", "main", "a message");
    local_env.from = main.clone();
    let expected = DeliveryOutcome::Rejected {
        reason: RejectReason::Unavailable,
    };
    assert_eq!(
        super::tool_host::send_machine(&home, "main", PairRef([99; 16]), main, local_env, false)
            .await
            .unwrap(),
        expected,
    );
    let reply = home
        .receive_machine(
            Arc::clone(&sender.route),
            Op::Send {
                to: acp,
                envelope: test_envelope("remote-copy", "sender", "a message"),
                watch: false,
            },
        )
        .await;
    assert_eq!(reply, Some(Reply::Send { outcome: expected }));
    assert!(main_received.try_recv().is_err() && acp_received.try_recv().is_err());
}

#[test]
#[ignore = "started by the crash-after-commit witness"]
fn machine_crash_receiver() {
    use crate::session::peer_admission::{
        Live, OperatorPresence, PeerAdmissionConfig, PeerAdmissionState, Submitted,
    };
    use fuigo_peer::{DeliveryOutcome, HoldReason, PeerMode};
    use std::io::Write;

    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    let Op::Send {
        envelope,
        watch: false,
        ..
    } = serde_json::from_str(&line).unwrap()
    else {
        panic!("expected one checked send");
    };
    let receiver = PeerAdmissionState::unmetered();
    receiver.configure(PeerAdmissionConfig {
        opted_in: true,
        policy: fuigo_config_types::PeerInboundPolicy::Accept,
        operator: OperatorPresence::Present,
        relay_driven: false,
    });
    receiver.gate().set_interactive();
    let (envelope, origin) = FakeRoutes::new().apply(envelope);
    assert!(matches!(
        receiver.submit_with_origin(
            envelope,
            1,
            &Live {
                feature_on: true,
                receiver_mode: PeerMode::Unknown,
            },
            Some(origin)
        ),
        Submitted::Done(DeliveryOutcome::Held {
            reason: HoldReason::PolicyHold,
            ..
        })
    ));
    assert_eq!(receiver.held_count(), 1);
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "\nmachine message committed").unwrap();
    stdout.flush().unwrap();
    let mut after_commit = String::new();
    std::io::stdin().read_line(&mut after_commit).unwrap();
    panic!("receiver must be killed before replying");
}

#[tokio::test]
async fn origin_survives_receiver_process_death_before_reply() {
    use crate::session::message_delivery::peer_test_session;
    use fuigo_peer::{DeliveryOutcome, SessionRow};
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    struct CrashLink {
        target: Address,
        sends: std::sync::atomic::AtomicUsize,
        crashed: std::sync::atomic::AtomicBool,
    }

    impl Exchange for CrashLink {
        fn exchange(&self, op: Op) -> HostFuture<'_, Option<Reply>> {
            Box::pin(async move {
                if matches!(op, Op::List { page: 0 }) {
                    return Some(Reply::List {
                        rows: vec![SessionRow {
                            address: self.target.clone(),
                            name: "B".into(),
                            session_ref: "ref".into(),
                        }],
                        more: false,
                    });
                }
                assert!(matches!(op, Op::Send { .. }));
                self.sends
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
                command
                    .args([
                        "--ignored",
                        "--exact",
                        "peer_inbox::xpeer_tests::machine_crash_receiver",
                        "--nocapture",
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .kill_on_drop(true);
                let scope = fuigo_tty_utils::ProcessScope::new();
                let (mut child, _owner) = scope.spawn(command).unwrap();
                let mut stdin = child.stdin.take().unwrap();
                let mut bytes = serde_json::to_vec(&op).unwrap();
                bytes.push(b'\n');
                stdin.write_all(&bytes).await.unwrap();
                let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
                loop {
                    let line = lines
                        .next_line()
                        .await
                        .unwrap()
                        .expect("receiver stays alive after commit");
                    if line == "machine message committed" {
                        break;
                    }
                }
                child.kill().await.unwrap();
                assert!(!child.wait().await.unwrap().success());
                drop(stdin);
                self.crashed
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                None
            })
        }
    }

    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let home = super::directory::PeerDirectory::new(HostId::new(A).unwrap());
    let target = Address::new(B, "remote", 1).unwrap();
    let link = Arc::new(CrashLink {
        target: target.clone(),
        sends: 0.into(),
        crashed: false.into(),
    });
    let FakeRoutes { route, .. } = FakeRoutes::with_pin(1, B);
    let pin = route.origin.pair;
    home.machine_routes
        .install(Route::fake(route.origin.clone(), "B", link.clone()));
    let (handle, _) = peer_test_session("a", None);
    handle.peer_gate().set_interactive();
    let sender = home.register("a", handle, "a", "ref").unwrap();
    let mut envelope = test_envelope("crash-window", "sender", "read and reply");
    envelope.from = sender;
    let outcome = super::tool_host::send_machine(&home, "a", pin, target, envelope, false)
        .await
        .unwrap();
    assert_eq!(outcome, DeliveryOutcome::Unknown {});
    assert!(link.crashed.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(link.sends.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[tokio::test]
async fn owner_and_server_differ_direct_detach_keeps_resident_provenance() {
    use crate::session::message_delivery::peer_test_session;
    let home = super::directory::PeerDirectory::new(HostId::new(B).unwrap());
    let (handle, _) = peer_test_session("direct", None);
    let gate = Arc::clone(handle.peer_gate());
    gate.set_interactive();
    home.register("direct", handle, "Direct", "ref").unwrap();
    assert!(gate.owner().is_none());
    home.set_direct_machine_owner("direct", Some(true));
    assert!(gate.owner().unwrap().auto_answers());
    home.set_direct_machine_owner("direct", None);
    assert!(gate.owner().is_none());
    assert!(gate.remote_eligible());
}

/// R-457 (1): on the remote branch an `Unavailable` answer (the link turns another version's hello into the update
/// guidance) reaches the user as its reason, never as "may have been delivered"; one send, no resend.
#[tokio::test]
async fn exact_remote_only_an_unavailable_answer_shows_its_reason() {
    use crate::session::message_delivery::peer_test_session;
    use fuigo_peer::host::PairRef;
    use fuigo_peer::{SessionRow, wire::ReasonText};

    struct Refusing {
        target: Address,
        sends: std::sync::atomic::AtomicUsize,
    }

    impl Exchange for Refusing {
        fn exchange(&self, op: Op) -> HostFuture<'_, Option<Reply>> {
            Box::pin(async move {
                if matches!(op, Op::List { .. }) {
                    return Some(Reply::List {
                        rows: vec![SessionRow {
                            address: self.target.clone(),
                            name: "B".into(),
                            session_ref: "ref".into(),
                        }],
                        more: false,
                    });
                }
                self.sends
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Some(Reply::Unavailable {
                    reason: ReasonText::new(crate::phone::peer::UPDATE_GUIDANCE).unwrap(),
                })
            })
        }
    }

    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let home = super::directory::PeerDirectory::new(HostId::new(A).unwrap());
    let target = Address::new(B, "remote", 1).unwrap();
    let link = Arc::new(Refusing {
        target: target.clone(),
        sends: 0.into(),
    });
    let FakeRoutes { route, .. } = FakeRoutes::with_pin(1, B);
    let pin: PairRef = route.origin.pair;
    home.machine_routes
        .install(Route::fake(route.origin.clone(), "B", link.clone()));
    let (handle, _) = peer_test_session("a", None);
    handle.peer_gate().set_interactive();
    let sender = home.register("a", handle, "a", "ref").unwrap();
    let mut envelope = test_envelope("old-peer", "sender", "read and reply");
    envelope.from = sender;
    let outcome = super::tool_host::send_machine(&home, "a", pin, target, envelope, false).await;
    match outcome {
        Err(fuigo_peer::host::PeerHostError::Unavailable(reason)) => {
            assert!(reason.contains("Update both machines"), "{reason}")
        }
        other => panic!("the reason must show: {other:?}"),
    }
    assert_eq!(link.sends.load(std::sync::atomic::Ordering::Relaxed), 1);
}

/// R-460 (3): `send_machine` rereads the pin right before the Send. A local revoke (the link's recheck now finds no
/// pin) refuses the very next send although the route's cached grant is still valid, and no Send goes out.
#[tokio::test]
async fn a_local_revoke_refuses_the_next_send_before_it_goes_out() {
    use crate::session::message_delivery::peer_test_session;
    use fuigo_peer::{DeliveryOutcome, RejectReason, SessionRow};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct Counting {
        target: Address,
        sends: AtomicUsize,
    }

    impl Exchange for Counting {
        fn exchange(&self, op: Op) -> HostFuture<'_, Option<Reply>> {
            Box::pin(async move {
                if matches!(op, Op::List { .. }) {
                    return Some(Reply::List {
                        rows: vec![SessionRow {
                            address: self.target.clone(),
                            name: "B".into(),
                            session_ref: "ref".into(),
                        }],
                        more: false,
                    });
                }
                self.sends.fetch_add(1, Ordering::Relaxed);
                None
            })
        }
    }

    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let home = super::directory::PeerDirectory::new(HostId::new(A).unwrap());
    let target = Address::new(B, "remote", 1).unwrap();
    let link = Arc::new(Counting {
        target: target.clone(),
        sends: 0.into(),
    });
    let FakeRoutes { route, .. } = FakeRoutes::with_pin(1, B);
    let pin = route.origin.pair;
    let installed = Route::fake(route.origin.clone(), "B", link.clone());
    let grant = installed.current(&installed.origin).unwrap();
    let paired = Arc::new(AtomicBool::new(true));
    let store = paired.clone();
    installed.set_recheck(Box::new(move || {
        store.load(Ordering::SeqCst).then(|| grant.clone())
    }));
    home.machine_routes.install(installed.clone());
    let (handle, _) = peer_test_session("a", None);
    handle.peer_gate().set_interactive();
    let sender = home.register("a", handle, "a", "ref").unwrap();
    let mut envelope = test_envelope("after-revoke", "sender", "read and reply");
    envelope.from = sender;
    paired.store(false, Ordering::SeqCst);
    let outcome = super::tool_host::send_machine(&home, "a", pin, target, envelope, false).await;
    assert!(
        matches!(
            outcome,
            Ok(DeliveryOutcome::Rejected {
                reason: RejectReason::Unavailable
            })
        ),
        "refused at once: {outcome:?}"
    );
    assert_eq!(link.sends.load(Ordering::Relaxed), 0, "no Send went out");
    assert!(
        installed.current(&installed.origin).is_some(),
        "the cached grant was still valid: only the recheck refused"
    );
}

/// R-462 (a): in leader mode a Send the pager handed to its leader and never got an answer for (the 30 s wait ran out,
/// or the leader connection went) may have been committed by the leader: the reply is uncertain (`Unknown`), never
/// a refusal. A Send that never reached the leader is still a plain refusal.
#[tokio::test(start_paused = true)]
async fn a_leader_mode_send_with_no_answer_is_uncertain_and_an_unsent_one_is_refused() {
    use crate::leader::protocol::{ClientXpeer, LeaderService};
    use fuigo_peer::{DeliveryOutcome, RejectReason};
    let send = |id: &str| Op::Send {
        to: Address::new(A, "leader", 1).unwrap(),
        envelope: test_envelope(id, "b", "hi"),
        watch: false,
    };
    let unknown = Some(Reply::Send {
        outcome: DeliveryOutcome::Unknown {},
    });
    let mut service = LeaderService::start(1, HostId::new(A).unwrap());
    let dir = super::xpeer::serving_directory().expect("serving");
    let origin = FakeRoutes::with_pin(3, B).install(&dir);
    // The leader takes the Send and never answers: the 30 s wait runs out.
    let (reply, packet) = tokio::join!(
        dir.machine_inbound(&origin, send("timed-out")),
        service.next_packet()
    );
    assert!(
        matches!(packet, ClientXpeer::Inbound { .. }),
        "handed to the leader"
    );
    assert_eq!(reply, unknown, "timed out after hand-on");
    // The leader connection goes while the Send waits.
    let (reply, ()) = tokio::join!(dir.machine_inbound(&origin, send("lost")), async {
        assert!(matches!(
            service.next_packet().await,
            ClientXpeer::Inbound { .. }
        ));
        drop(service);
    });
    assert_eq!(reply, unknown, "connection lost after hand-on");
    // Never handed on: the service goes before the Send leaves the pager.
    let service = LeaderService::start(2, HostId::new(A).unwrap());
    let (reply, ()) = tokio::join!(dir.machine_inbound(&origin, send("unsent")), async {
        tokio::task::yield_now().await;
        drop(service);
    });
    assert_eq!(
        reply,
        Some(Reply::Send {
            outcome: DeliveryOutcome::Rejected {
                reason: RejectReason::Unavailable
            }
        }),
        "never reached the leader"
    );
}

/// R-464 (2): a Send that reaches a leader service while it shuts down is refused, never dropped unanswered (which the
/// tunnel reads as "may have been delivered"). Another thread sends Inbound without pause while the service drops, so
/// some land between the drain and the receiver's end; every one the channel took must get a refusal.
#[test]
fn a_send_arriving_during_leader_shutdown_is_refused() {
    use super::xpeer::Forward;
    use crate::leader::protocol::LeaderService;
    use fuigo_peer::DeliveryOutcome;
    use tokio::sync::mpsc::error::TrySendError;
    let first = LeaderService::start(0, HostId::new(A).unwrap());
    let dir = super::xpeer::serving_directory().expect("serving");
    let origin = FakeRoutes::with_pin(3, B).install(&dir);
    drop(first);
    let mut unanswered = 0;
    for round in 1..=300 {
        let service = LeaderService::start(round, HostId::new(A).unwrap());
        let sender = super::xpeer::serving_sender().expect("serving");
        let origin = origin.clone();
        let hammer = std::thread::spawn(move || {
            let mut replies = Vec::new();
            loop {
                let (answer, reply) = tokio::sync::oneshot::channel();
                let op = Op::Send {
                    to: Address::new(A, "leader", 1).unwrap(),
                    envelope: test_envelope("late", "b", "hi"),
                    watch: false,
                };
                match sender.try_send(Forward::Inbound(origin.clone(), Box::new(op), answer)) {
                    Ok(()) => replies.push(reply),
                    Err(TrySendError::Full(_)) => std::thread::yield_now(),
                    Err(TrySendError::Closed(_)) => return replies,
                }
            }
        });
        std::thread::sleep(std::time::Duration::from_micros(200));
        drop(service);
        for mut reply in hammer.join().unwrap() {
            if !matches!(
                reply.try_recv(),
                Ok(Reply::Send {
                    outcome: DeliveryOutcome::Rejected { .. }
                })
            ) {
                unanswered += 1;
            }
        }
    }
    assert_eq!(
        unanswered, 0,
        "Sends taken during shutdown and never refused"
    );
}

/// Review N1: Route and Invalidate hand-ons are never dropped. More route changes than the hand-on queue holds, made
/// while the bridge is not reading, all reach the leader.
#[tokio::test(start_paused = true)]
async fn every_route_change_reaches_the_leader_past_a_full_queue() {
    use crate::leader::protocol::{ClientXpeer, LeaderService};
    let mut service = LeaderService::start(4, HostId::new(A).unwrap());
    let dir = super::xpeer::serving_directory().expect("serving");
    let routes: Vec<_> = (1..=70).map(|pin| FakeRoutes::with_pin(pin, B)).collect();
    for fake in &routes {
        super::xpeer::install_route(&dir, Arc::clone(&fake.route));
    }
    for fake in &routes {
        super::xpeer::remove_route(&dir, fake.route.origin());
    }
    let (mut installed, mut invalidated) = (0, 0);
    while let Ok(packet) =
        tokio::time::timeout(std::time::Duration::from_millis(1), service.next_packet()).await
    {
        match packet {
            ClientXpeer::Route { .. } => installed += 1,
            ClientXpeer::Invalidate { .. } => invalidated += 1,
            _ => {}
        }
    }
    assert_eq!((installed, invalidated), (70, 70));
}
