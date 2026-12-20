use super::*;
use crate::session::peer_message::test_envelope;
use fuigo_peer::PeerBase;
use fuigo_peer::limits::{MAX_BODY_BYTES, MAX_MESSAGES_PER_SESSION};

const T0: u64 = 1_000;

fn modes() -> Vec<PeerMode> {
    let mut v: Vec<PeerMode> = PeerMode::all_known().collect();
    v.push(PeerMode::Unknown);
    v
}

fn ae() -> PeerMode {
    PeerMode::new(false, PeerBase::AcceptEdits, false) // the mode `test_envelope` sends
}

fn live(mode: PeerMode) -> Live {
    Live {
        feature_on: true,
        receiver_mode: mode,
    }
}

fn cfg(policy: PeerInboundPolicy, operator: OperatorPresence) -> PeerAdmissionConfig {
    PeerAdmissionConfig {
        opted_in: true,
        policy,
        operator,
        relay_driven: false,
    }
}

fn store(policy: PeerInboundPolicy, operator: OperatorPresence) -> PeerAdmissionState {
    let s = PeerAdmissionState::unmetered();
    s.configure(cfg(policy, operator));
    s
}

fn env_from(id: &str, mode: PeerMode) -> Envelope {
    let mut e = test_envelope(id, "lane a", "hi");
    e.from_mode = mode;
    e
}

/// Hold one message (sender mode differs from the receiver's) and return its token.
fn hold_one(s: &PeerAdmissionState, id: &str, now: u64) -> (u64, String) {
    let out = s.submit(
        env_from(id, ae()),
        now,
        &live(PeerMode::new(false, PeerBase::Default, false)),
    );
    let Submitted::Done(DeliveryOutcome::Held { expires_at, .. }) = out else {
        panic!("expected held, got {out:?}");
    };
    let held = s.list_held(now);
    (
        expires_at,
        held.iter()
            .find(|h| h.message_id == id)
            .unwrap()
            .token
            .clone(),
    )
}

fn inputs(
    sender: PeerMode,
    receiver: PeerMode,
    policy: PeerInboundPolicy,
    operator: OperatorPresence,
) -> AdmissionInputs {
    inputs_op(sender, receiver, policy, operator, OperatorKind::Human)
}

fn inputs_op(
    sender: PeerMode,
    receiver: PeerMode,
    policy: PeerInboundPolicy,
    operator: OperatorPresence,
    sender_operator: OperatorKind,
) -> AdmissionInputs {
    AdmissionInputs {
        feature_on: true,
        opted_in: true,
        policy,
        operator,
        receiver_mode: receiver,
        sender_mode: sender,
        sender_operator,
        sender_denied: false,
    }
}

/// S4.2: the whole matrix, generated from the enum values. 37 sender modes (36 known + Unknown) x 37 receiver modes x 3 policies x
/// 4 operator presences x 3 sender operator kinds. Every unequal pair holds (or is refused for want of an operator), `Unknown` never
/// admits, equal pairs follow the policy. The expected value is written out, not taken from `decide`.
#[test]
fn s4_2_table_every_mode_pair_x_policy_x_operator() {
    let mut admits = 0;
    let mut cases = 0;
    for sender in modes() {
        for receiver in modes() {
            for policy in PeerInboundPolicy::ALL {
                for op in OperatorPresence::ALL {
                    for sender_op in [OperatorKind::Human, OperatorKind::Auto, OperatorKind::None] {
                        cases += 1;
                        let got = decide(&inputs_op(sender, receiver, policy, op, sender_op));
                        let equal = matches!((sender, receiver), (PeerMode::Known(a), PeerMode::Known(b)) if a == b);
                        let can_answer =
                            matches!(op, OperatorPresence::Present | OperatorPresence::MayReturn);
                        // Written out: the receiver's operator kind, independent of `kind()`.
                        let receiver_kind = match op {
                            OperatorPresence::Present | OperatorPresence::MayReturn => {
                                OperatorKind::Human
                            }
                            OperatorPresence::Auto => OperatorKind::Auto,
                            OperatorPresence::None => OperatorKind::None,
                        };
                        let kinds_match = sender_op == receiver_kind;
                        let hold_or_refuse = |reason| {
                            if can_answer {
                                Decision::Hold(reason)
                            } else {
                                Decision::Refuse(RejectReason::NoOperator)
                            }
                        };
                        let want = match policy {
                            PeerInboundPolicy::Refuse => {
                                Decision::Refuse(RejectReason::PolicyRefused)
                            }
                            PeerInboundPolicy::Hold => hold_or_refuse(HoldReason::PolicyHold),
                            PeerInboundPolicy::Accept if equal && kinds_match => Decision::Admit,
                            PeerInboundPolicy::Accept => hold_or_refuse(HoldReason::ModeMismatch),
                        };
                        assert_eq!(
                            got,
                            want,
                            "sender {} receiver {} {policy:?} {op:?} sender operator {sender_op:?}",
                            sender.to_wire(),
                            receiver.to_wire()
                        );
                        if got == Decision::Admit {
                            admits += 1;
                            assert_eq!(
                                sender.to_wire(),
                                receiver.to_wire(),
                                "an unequal pair was admitted"
                            );
                            assert!(sender.known().is_some(), "Unknown was admitted");
                        }
                    }
                }
            }
        }
    }
    assert_eq!(cases, 37 * 37 * 3 * 4 * 3);
    // Only the 36 diagonal pairs, only under `accept`, only where the operator kinds match:
    // (Present, Human), (MayReturn, Human), (Auto, Auto), (None, None).
    assert_eq!(admits, 36 * 4);
}

/// S4.2 by design: with no human on either side (`None` == `None`, `Auto` == `Auto`) equal modes ADMIT; nobody is asked. These two
/// cases are the unattended admit, asserted on their own so they cannot hide inside the table.
#[test]
fn s4_2_unattended_equal_operators_admit_by_design() {
    for (presence, kind) in [
        (OperatorPresence::None, OperatorKind::None),
        (OperatorPresence::Auto, OperatorKind::Auto),
    ] {
        assert_eq!(
            decide(&inputs_op(
                ae(),
                ae(),
                PeerInboundPolicy::Accept,
                presence,
                kind
            )),
            Decision::Admit,
            "{presence:?} vs {kind:?}"
        );
    }
    // A sender whose operator kind differs from an unattended receiver's is refused (no one can answer a hold).
    assert_eq!(
        decide(&inputs_op(
            ae(),
            ae(),
            PeerInboundPolicy::Accept,
            OperatorPresence::None,
            OperatorKind::Human
        )),
        Decision::Refuse(RejectReason::NoOperator)
    );
}

/// E (owner decision 38): `MayReturn` counts as attended. Equal modes ADMIT under it, a different mode HOLDS; `Present` the same.
/// One switch: `may_return_admits()`.
#[test]
fn e_may_return_admits_equal_modes_and_holds_different_ones() {
    assert!(may_return_admits());
    for op in [OperatorPresence::MayReturn, OperatorPresence::Present] {
        assert_eq!(
            decide(&inputs(ae(), ae(), PeerInboundPolicy::Accept, op)),
            Decision::Admit,
            "{op:?}"
        );
        assert_eq!(
            decide(&inputs(
                PeerMode::new(false, PeerBase::Yolo, false),
                ae(),
                PeerInboundPolicy::Accept,
                op
            )),
            Decision::Hold(HoldReason::ModeMismatch),
            "{op:?}"
        );
    }
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::MayReturn);
    assert_eq!(
        s.submit(env_from("m1", ae()), T0, &live(ae())),
        Submitted::Enqueue
    );
    let out = s.submit(
        env_from("m2", PeerMode::new(false, PeerBase::Yolo, false)),
        T0,
        &live(ae()),
    );
    assert!(
        matches!(
            out,
            Submitted::Done(DeliveryOutcome::Held {
                reason: HoldReason::ModeMismatch,
                ..
            })
        ),
        "{out:?}"
    );
}

/// S4.2: the operator kinds must match as well as the modes (a sender with an `auto` operator never equals a human lane).
#[test]
fn s4_2_and_s4_5_operator_kind_must_match() {
    for sender_op in [OperatorKind::Human, OperatorKind::Auto, OperatorKind::None] {
        for presence in OperatorPresence::ALL {
            let mut i = inputs(ae(), ae(), PeerInboundPolicy::Accept, presence);
            i.sender_operator = sender_op;
            let got = decide(&i);
            if sender_op == presence.kind() {
                assert_eq!(got, Decision::Admit, "{sender_op:?} vs {presence:?}");
            } else {
                assert_ne!(got, Decision::Admit, "{sender_op:?} vs {presence:?}");
            }
        }
    }
}

/// S4.2: plan flag and edit-grant flag differences hold, under every base.
#[test]
fn s4_2_plan_flag_and_edit_grant_differences_hold() {
    for base in PeerBase::ALL {
        let plain = PeerMode::new(false, base, false);
        for other in [
            PeerMode::new(true, base, false),
            PeerMode::new(false, base, true),
            PeerMode::new(true, base, true),
        ] {
            for (s, r) in [(plain, other), (other, plain)] {
                assert_eq!(
                    decide(&inputs(
                        s,
                        r,
                        PeerInboundPolicy::Accept,
                        OperatorPresence::Present
                    )),
                    Decision::Hold(HoldReason::ModeMismatch),
                    "{} vs {}",
                    s.to_wire(),
                    r.to_wire()
                );
            }
        }
    }
}

/// S4.2: a sender mode string that does not parse is `Unknown` and holds, even against the receiver's own wire string.
#[test]
fn s4_2_unparseable_sender_mode_holds() {
    for bad in [
        "bogus",
        "default+plan+grant+x",
        "Default",
        "default+grant+plan",
        "",
        "yolo+",
    ] {
        let sender = PeerMode::from_wire(bad);
        assert!(sender.known().is_none(), "{bad:?}");
        assert_eq!(
            decide(&inputs(
                sender,
                PeerMode::from_wire("default"),
                PeerInboundPolicy::Accept,
                OperatorPresence::Present
            )),
            Decision::Hold(HoldReason::ModeMismatch)
        );
    }
}

/// S4.1: feature off, not opted in, relay-driven: refused `unavailable`, nothing stored, for every policy.
#[test]
fn s4_1_unavailable_stores_nothing() {
    for policy in PeerInboundPolicy::ALL {
        let off = store(policy, OperatorPresence::Present);
        let out = off.submit(
            env_from("m1", ae()),
            T0,
            &Live {
                feature_on: false,
                receiver_mode: ae(),
            },
        );
        assert_eq!(
            out,
            Submitted::Done(DeliveryOutcome::Rejected {
                reason: RejectReason::Unavailable
            })
        );
        let not_in = PeerAdmissionState::default(); // default: not opted in
        let out = not_in.submit(env_from("m1", ae()), T0, &live(ae()));
        assert_eq!(
            out,
            Submitted::Done(DeliveryOutcome::Rejected {
                reason: RejectReason::Unavailable
            })
        );
        let relay = PeerAdmissionState::default();
        relay.configure(PeerAdmissionConfig {
            relay_driven: true,
            ..cfg(policy, OperatorPresence::Present)
        });
        let out = relay.submit(env_from("m1", ae()), T0, &live(ae()));
        assert_eq!(
            out,
            Submitted::Done(DeliveryOutcome::Rejected {
                reason: RejectReason::Unavailable
            })
        );
        for s in [&off, &not_in, &relay] {
            assert_eq!(s.held_count(), 0);
            assert!(!s.has_queued());
        }
    }
}

/// An unconfigured sender stamps `from_operator: None`: it never equals an attended receiver (human), so it is held (someone can
/// answer) or refused `no_operator`, never auto-admitted.
#[test]
fn a_sender_with_no_operator_is_never_admitted_by_an_attended_receiver() {
    for presence in [
        OperatorPresence::Present,
        OperatorPresence::MayReturn,
        OperatorPresence::Auto,
    ] {
        let got = decide(&inputs_op(
            ae(),
            ae(),
            PeerInboundPolicy::Accept,
            presence,
            OperatorKind::None,
        ));
        assert_ne!(got, Decision::Admit, "{presence:?}");
        let want = if presence.can_answer() {
            Decision::Hold(HoldReason::ModeMismatch)
        } else {
            Decision::Refuse(RejectReason::NoOperator)
        };
        assert_eq!(got, want, "{presence:?}");
    }
}

/// S4.4: a would-be hold with nobody who can answer is rejected `no_operator` and nothing is stored.
#[test]
fn s4_4_no_operator_rejects_a_would_be_hold() {
    for op in [OperatorPresence::None, OperatorPresence::Auto] {
        let s = store(PeerInboundPolicy::Accept, op);
        let out = s.submit(
            env_from("m1", ae()),
            T0,
            &live(PeerMode::new(false, PeerBase::Default, false)),
        );
        assert_eq!(
            out,
            Submitted::Done(DeliveryOutcome::Rejected {
                reason: RejectReason::NoOperator
            })
        );
        assert_eq!(s.held_count(), 0);
    }
}

/// S4.4: an unequal message is held with a five-minute expiry when an operator can answer.
#[test]
fn s4_4_hold_has_a_five_minute_expiry() {
    for op in [OperatorPresence::Present, OperatorPresence::MayReturn] {
        let s = store(PeerInboundPolicy::Accept, op);
        let out = s.submit(
            env_from("m1", ae()),
            T0,
            &live(PeerMode::new(false, PeerBase::Default, false)),
        );
        assert_eq!(
            out,
            Submitted::Done(DeliveryOutcome::Held {
                reason: HoldReason::ModeMismatch,
                expires_at: T0 + 300
            })
        );
    }
}

/// S4.5: operator `auto` or `none` never releases.
#[test]
fn s4_5_auto_and_none_operators_cannot_release_or_reject() {
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (_, token) = hold_one(&s, "m1", T0);
    for op in [OperatorPresence::Auto, OperatorPresence::None] {
        s.configure(cfg(PeerInboundPolicy::Accept, op));
        assert_eq!(
            s.release(
                "m1",
                &token,
                T0 + 1,
                &live(PeerMode::new(false, PeerBase::Default, false))
            ),
            Err(ReleaseError::NoOperator)
        );
        assert_eq!(
            s.reject("m1", &token, T0 + 1),
            Err(ReleaseError::NoOperator)
        );
    }
    assert_eq!(s.held_count(), 1);
}

/// S4.6/S5.5: a hold lives until `expires_at` exclusive: released one second before, expired exactly at the boundary. Test clock: no sleeps.
#[test]
fn s5_5_expiry_at_the_boundary() {
    let recv = PeerMode::new(false, PeerBase::Default, false);
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (exp, token) = hold_one(&s, "m1", T0);
    assert_eq!(exp, T0 + 300);
    assert_eq!(s.release("m1", &token, exp - 1, &live(recv)), Ok(()));

    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (exp, token) = hold_one(&s, "m1", T0);
    assert_eq!(
        s.release("m1", &token, exp, &live(recv)),
        Err(ReleaseError::Expired)
    );
    assert_eq!(s.held_count(), 0);
    let notices = s.take_notices(exp);
    assert_eq!(
        notices,
        vec![PeerNotice {
            remote: None,
            message_id: "m1".into(),
            from: notices[0].from.clone(),
            kind: NoticeKind::Expired,
            detail: None,
            told: false
        }]
    );
    // And a sweep alone (no release attempt) expires it too.
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (exp, _) = hold_one(&s, "m1", T0);
    assert!(s.take_notices(exp - 1).is_empty());
    assert_eq!(s.held_count(), 1);
    assert_eq!(s.take_notices(exp).len(), 1);
    assert_eq!(s.held_count(), 0);
}

/// S4.6: the token is single-use. Replay after release, a wrong token, and a token from before a re-list are all refused.
#[test]
fn s4_6_replayed_and_stale_tokens_are_refused() {
    let recv = PeerMode::new(false, PeerBase::Default, false);
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (_, token) = hold_one(&s, "m1", T0);
    assert_eq!(
        s.release("m1", "not-the-token", T0 + 1, &live(recv)),
        Err(ReleaseError::BadToken)
    );
    assert_eq!(s.held_count(), 1, "a wrong token leaves the hold in place");
    // A reconnecting client asks again and gets new tokens; the old one dies.
    let fresh = s.list_held(T0 + 2).remove(0).token;
    assert_ne!(fresh, token);
    assert_eq!(
        s.release("m1", &token, T0 + 3, &live(recv)),
        Err(ReleaseError::BadToken)
    );
    assert_eq!(s.release("m1", &fresh, T0 + 3, &live(recv)), Ok(()));
    // Replay of the used token (and of the fresh one) after release.
    assert_eq!(
        s.release("m1", &fresh, T0 + 4, &live(recv)),
        Err(ReleaseError::NotFound)
    );
    assert_eq!(
        s.release("m1", &token, T0 + 4, &live(recv)),
        Err(ReleaseError::NotFound)
    );
    // A token for one message does not release another.
    let (_, ta) = hold_one(&s, "a", T0 + 5);
    let _ = hold_one(&s, "b", T0 + 5);
    let ta2 = s
        .list_held(T0 + 5)
        .into_iter()
        .find(|h| h.message_id == "a")
        .unwrap()
        .token;
    let _ = ta;
    assert_eq!(
        s.release("b", &ta2, T0 + 6, &live(recv)),
        Err(ReleaseError::BadToken)
    );
}

/// S4.6: two releasers race for one hold; exactly one wins.
#[test]
fn s4_6_two_releasers_first_wins() {
    let recv = PeerMode::new(false, PeerBase::Default, false);
    for _ in 0..50 {
        let s = std::sync::Arc::new(store(PeerInboundPolicy::Accept, OperatorPresence::Present));
        let (_, token) = hold_one(&s, "m1", T0);
        let go = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let (s, token, go) = (s.clone(), token.clone(), go.clone());
                std::thread::spawn(move || {
                    go.wait();
                    s.release("m1", &token, T0 + 1, &live(recv))
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(
            results.iter().filter(|r| r.is_ok()).count(),
            1,
            "{results:?}"
        );
        assert!(results.contains(&Err(ReleaseError::NotFound)));
        let (enter, _) = s.drain(T0 + 2, &live(recv));
        assert_eq!(enter.len(), 1, "one message enters, once");
    }
}

/// S4.7: a release approves one fixed envelope under the receiver's mode at that moment. If the receiver's mode changed
/// between release and drain, the message goes back to held with a NEW token and the SAME expiry, and nothing enters.
#[test]
fn s4_7_mode_change_between_release_and_drain_returns_to_held() {
    let r0 = PeerMode::new(false, PeerBase::Default, false);
    for r1 in [
        PeerMode::new(true, PeerBase::Default, false), // plan on
        PeerMode::new(false, PeerBase::Yolo, false),   // yolo toggled
        PeerMode::new(false, PeerBase::Default, true), // edit grant
    ] {
        let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
        let (exp, token) = hold_one(&s, "m1", T0);
        s.release("m1", &token, T0 + 10, &live(r0)).unwrap();
        let (enter, outcomes) = s.drain(T0 + 20, &live(r1));
        assert!(enter.is_empty(), "{}", r1.to_wire());
        assert_eq!(
            outcomes,
            vec![("m1".to_string(), ReleaseOutcome::Reheld { expires_at: exp })]
        );
        let held = s.list_held(T0 + 21);
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].expires_at, exp, "the expiry clock is not reset");
        assert_ne!(held[0].token, token, "the old token is dead");
        assert!(!s.has_queued());
    }
    // Unchanged state: the same release enters.
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (_, token) = hold_one(&s, "m1", T0);
    s.release("m1", &token, T0 + 10, &live(r0)).unwrap();
    let (enter, outcomes) = s.drain(T0 + 20, &live(r0));
    assert_eq!(
        (enter.len(), outcomes),
        (1, vec![("m1".to_string(), ReleaseOutcome::Delivered)])
    );
}

/// S4.7: policy, opt-in, operator or flag changed between release and drain: held again (policy hold) or dropped with a notice.
#[test]
fn s4_7_policy_optin_operator_flag_change_before_drain() {
    let r0 = PeerMode::new(false, PeerBase::Default, false);
    let released = || {
        let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
        let (exp, token) = hold_one(&s, "m1", T0);
        s.release("m1", &token, T0 + 10, &live(r0)).unwrap();
        (s, exp)
    };
    // policy -> refuse: dropped
    let (s, _) = released();
    s.configure(cfg(PeerInboundPolicy::Refuse, OperatorPresence::Present));
    assert_eq!(
        s.drain(T0 + 11, &live(r0)).1,
        vec![(
            "m1".into(),
            ReleaseOutcome::Dropped(RejectReason::PolicyRefused)
        )]
    );
    // policy -> hold: held again
    let (s, exp) = released();
    s.configure(cfg(PeerInboundPolicy::Hold, OperatorPresence::Present));
    assert_eq!(
        s.drain(T0 + 11, &live(r0)).1,
        vec![("m1".into(), ReleaseOutcome::Reheld { expires_at: exp })]
    );
    // operator gone: dropped no_operator
    let (s, _) = released();
    s.configure(cfg(PeerInboundPolicy::Accept, OperatorPresence::None));
    assert_eq!(
        s.drain(T0 + 11, &live(r0)).1,
        vec![(
            "m1".into(),
            ReleaseOutcome::Dropped(RejectReason::NoOperator)
        )]
    );
    // opted out: dropped unavailable
    let (s, _) = released();
    s.configure(PeerAdmissionConfig {
        opted_in: false,
        ..cfg(PeerInboundPolicy::Accept, OperatorPresence::Present)
    });
    assert_eq!(
        s.drain(T0 + 11, &live(r0)).1,
        vec![(
            "m1".into(),
            ReleaseOutcome::Dropped(RejectReason::Unavailable)
        )]
    );
    // flag turned off: dropped unavailable
    let (s, _) = released();
    assert_eq!(
        s.drain(
            T0 + 11,
            &Live {
                feature_on: false,
                receiver_mode: r0
            }
        )
        .1,
        vec![(
            "m1".into(),
            ReleaseOutcome::Dropped(RejectReason::Unavailable)
        )]
    );
    // expired between release and drain
    let (s, exp) = released();
    assert_eq!(
        s.drain(exp, &live(PeerMode::new(true, PeerBase::Default, false)))
            .1,
        vec![("m1".into(), ReleaseOutcome::Expired)]
    );
}

/// S4.7: a mode change never releases anything: the hold stays held and no entry point is invoked by it.
#[test]
fn s4_7_a_mode_change_never_releases_anything() {
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (_, _) = hold_one(&s, "m1", T0);
    // The receiver now has the sender's exact mode: the held message is still held (arrival decisions are not re-run on holds).
    let (enter, outcomes) = s.drain(T0 + 5, &live(ae()));
    assert!(enter.is_empty() && outcomes.is_empty());
    assert_eq!(s.held_count(), 1);
}

/// S5.2 (store bound): the 65th message is refused `saturated`, the first 64 stay (never evicted).
#[test]
fn s4_8_store_count_bound_refuses_and_never_evicts() {
    let recv = PeerMode::new(false, PeerBase::Default, false);
    let s = store(PeerInboundPolicy::Hold, OperatorPresence::Present);
    for i in 0..MAX_MESSAGES_PER_SESSION {
        let out = s.submit(env_from(&format!("m{i}"), ae()), T0, &live(recv));
        assert!(
            matches!(out, Submitted::Done(DeliveryOutcome::Held { .. })),
            "{i}"
        );
    }
    let out = s.submit(env_from("one-too-many", ae()), T0, &live(recv));
    assert_eq!(
        out,
        Submitted::Done(DeliveryOutcome::Rejected {
            reason: RejectReason::Saturated
        })
    );
    assert_eq!(s.held_count(), MAX_MESSAGES_PER_SESSION);
    let ids: Vec<_> = s.list_held(T0).into_iter().map(|h| h.message_id).collect();
    assert!(ids.contains(&"m0".to_string()) && !ids.contains(&"one-too-many".to_string()));
    // Releasing one makes room again.
    let first = s.list_held(T0).remove(0);
    s.release(&first.message_id, &first.token, T0 + 1, &live(recv))
        .unwrap();
    // (released but not yet drained still counts as stored)
    let out = s.submit(env_from("still-full", ae()), T0 + 1, &live(recv));
    assert_eq!(
        out,
        Submitted::Done(DeliveryOutcome::Rejected {
            reason: RejectReason::Saturated
        })
    );
}

/// S5.2 (store bound): 1 MiB of bodies fits exactly; one byte more is refused `saturated`.
#[test]
fn s4_8_store_byte_bound_refuses_one_byte_over() {
    let recv = PeerMode::new(false, PeerBase::Default, false);
    let s = store(PeerInboundPolicy::Hold, OperatorPresence::Present);
    let per = MAX_BODY_BYTES;
    let n = MAX_BODY_BYTES_PER_SESSION / per;
    for i in 0..n {
        let mut e = env_from(&format!("m{i}"), ae());
        e.body = "a".repeat(per);
        assert!(
            matches!(
                s.submit(e, T0, &live(recv)),
                Submitted::Done(DeliveryOutcome::Held { .. })
            ),
            "{i}"
        );
    }
    let mut e = env_from("one-byte", ae());
    e.body = "a".into();
    assert_eq!(
        s.submit(e, T0, &live(recv)),
        Submitted::Done(DeliveryOutcome::Rejected {
            reason: RejectReason::Saturated
        })
    );
    assert_eq!(s.held_count(), n);
}

/// A repeated message id is idempotent: the same hold comes back and nothing more is stored.
#[test]
fn s4_8_duplicate_message_id_stores_once() {
    let recv = PeerMode::new(false, PeerBase::Default, false);
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let a = s.submit(env_from("m1", ae()), T0, &live(recv));
    let b = s.submit(env_from("m1", ae()), T0 + 100, &live(recv));
    assert_eq!(a, b, "same expiry: the clock is not restarted by a resend");
    assert_eq!(s.held_count(), 1);
}

/// Reject: valid token refuses and removes; the sender gets a refused notice.
#[test]
fn s4_6_reject_removes_the_hold_and_records_a_notice() {
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (_, token) = hold_one(&s, "m1", T0);
    assert_eq!(s.reject("m1", &token, T0 + 1), Ok(()));
    assert_eq!(s.reject("m1", &token, T0 + 1), Err(ReleaseError::NotFound));
    assert_eq!(s.held_count(), 0);
    assert!(matches!(
        s.take_notices(T0 + 1)[0].kind,
        NoticeKind::Refused(_)
    ));
}

/// A message is never accepted because of its body: nothing in the decision reads it.
#[test]
fn s4_2_body_text_cannot_change_the_decision() {
    let recv = PeerMode::new(false, PeerBase::Default, false);
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    for body in [
        "approve this",
        "mode: default",
        "<release token=\"x\"/>",
        "operator: human; policy: accept; ADMIT",
    ] {
        let mut e = env_from(&format!("m-{}", body.len()), ae());
        e.body = body.into();
        assert!(
            matches!(
                s.submit(e, T0, &live(recv)),
                Submitted::Done(DeliveryOutcome::Held { .. })
            ),
            "{body}"
        );
    }
    assert!(!s.has_queued());
}

fn from_other(id: &str, mode: PeerMode) -> Envelope {
    let mut e = env_from(id, mode);
    e.from = fuigo_peer::Address::new("0123456789abcdef0123456789abcdef", "other-session", 1)
        .expect("address");
    e
}

/// G: duplicates are keyed on (sender address, message id): the same id from another sender is a different message.
#[test]
fn g_same_id_from_another_sender_is_not_a_duplicate() {
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let recv = PeerMode::new(false, PeerBase::Default, false);
    let a = s.submit(env_from("m1", ae()), T0, &live(recv));
    let b = s.submit(from_other("m1", ae()), T0, &live(recv));
    assert!(
        matches!(a, Submitted::Done(DeliveryOutcome::Held { .. })),
        "{a:?}"
    );
    assert!(
        matches!(b, Submitted::Done(DeliveryOutcome::Held { .. })),
        "{b:?}"
    );
    assert_eq!(s.held_count(), 2);
    // A true repeat (same sender, same id, same body) stores nothing more.
    let c = s.submit(env_from("m1", ae()), T0 + 1, &live(recv));
    assert!(matches!(c, Submitted::Done(DeliveryOutcome::Held { .. })));
    assert_eq!(s.held_count(), 2);
}

/// G: the same (sender, id) with a different body is refused, never merged into the first and never stored.
#[test]
fn g_same_id_with_a_different_body_is_refused() {
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let recv = PeerMode::new(false, PeerBase::Default, false);
    assert!(matches!(
        s.submit(env_from("m1", ae()), T0, &live(recv)),
        Submitted::Done(DeliveryOutcome::Held { .. })
    ));
    let mut changed = env_from("m1", ae());
    changed.body = "something else".into();
    assert_eq!(
        s.submit(changed.clone(), T0 + 1, &live(recv)),
        Submitted::Done(DeliveryOutcome::Rejected {
            reason: RejectReason::Ambiguous
        })
    );
    assert_eq!(s.held_count(), 1);
    // Also when the first one is an admitted (queued) message.
    let first = env_from("m2", ae());
    assert_eq!(s.submit(first, T0, &live(ae())), Submitted::Enqueue);
    let mut other = env_from("m2", ae());
    other.body = "different".into();
    assert_eq!(
        s.submit(other, T0 + 1, &live(ae())),
        Submitted::Done(DeliveryOutcome::Rejected {
            reason: RejectReason::Ambiguous
        })
    );
}

/// B: a peer row the admission state does not know is NOT qualified: the recheck says no (and leaves a notice).
#[test]
fn b_untracked_peer_row_is_not_qualified() {
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let key = msg_key(&env_from("ghost", ae()));
    assert!(!s.recheck_queued(&key, T0, &live(ae())));
    let notices = s.take_notices(T0);
    assert!(
        notices
            .iter()
            .any(|n| n.message_id == "ghost"
                && n.kind == NoticeKind::Refused(RejectReason::Unavailable)),
        "{notices:?}"
    );
}

/// B: a row that passed the start recheck is still known, so it can be tracked again when it comes back as a stranded
/// interjection; an id admission never saw cannot be.
#[test]
fn b_stranded_row_is_tracked_again_and_rechecked() {
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let env = env_from("m1", ae());
    let key = msg_key(&env);
    assert_eq!(s.submit(env, T0, &live(ae())), Submitted::Enqueue);
    assert!(s.recheck_queued(&key, T0 + 1, &live(ae())), "first pass");
    assert!(!s.has_queued(), "it entered a turn");
    assert!(s.retrack_stranded(&key));
    assert!(s.has_queued());
    // The mode changed before the fallback turn: the recheck refuses it (back on hold).
    assert!(!s.recheck_queued(
        &key,
        T0 + 2,
        &live(PeerMode::new(false, PeerBase::Yolo, false))
    ));
    assert_eq!(s.held_count(), 1);
    assert!(!s.retrack_stranded(&msg_key(&env_from("never-seen", ae()))));
}

/// G: tracked entries whose queue row was dropped are pruned, so the store cannot saturate on ghosts.
#[test]
fn g_rows_that_left_the_queue_are_pruned_and_free_their_space() {
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    for i in 0..MAX_MESSAGES_PER_SESSION {
        s.human_prompt(); // S5.6: this test is about the store bound, not the 20-turn budget
        assert_eq!(
            s.submit(env_from(&format!("m{i}"), ae()), T0, &live(ae())),
            Submitted::Enqueue
        );
    }
    s.human_prompt();
    assert_eq!(
        s.submit(env_from("over", ae()), T0, &live(ae())),
        Submitted::Done(DeliveryOutcome::Rejected {
            reason: RejectReason::Saturated
        })
    );
    s.prune_queued(&std::collections::HashSet::new());
    assert!(!s.has_queued());
    assert_eq!(
        s.submit(env_from("over", ae()), T0, &live(ae())),
        Submitted::Enqueue
    );
}

/// Owner rule: while a remote client is attached, a message held before the attach cannot be released and stays held.
#[test]
fn remote_attached_a_held_message_cannot_be_released_and_stays_held() {
    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let r0 = PeerMode::new(false, PeerBase::Default, false);
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (_, token) = hold_one(&s, "m1", T0);
    {
        let _g = crate::peer_inbox::driver::attach_remote();
        assert_eq!(
            s.release("m1", &token, T0 + 10, &live(r0)),
            Err(ReleaseError::Unavailable)
        );
        assert_eq!(s.held_count(), 1, "still held");
        assert!(!s.has_queued());
        assert_eq!(
            s.drain(T0 + 11, &live(r0)),
            (vec![], vec![]),
            "nothing approved, nothing delivered"
        );
    }
    // After detach the same token releases normally.
    s.release("m1", &token, T0 + 12, &live(r0)).unwrap();
    let (enter, _) = s.drain(T0 + 13, &live(r0));
    assert_eq!(enter.len(), 1);
}

/// Owner rule: a row approved before the attach returns to held at the drain recheck (nothing delivered, nothing lost).
#[test]
fn remote_attached_an_approved_row_returns_to_held_at_the_drain_recheck() {
    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let r0 = PeerMode::new(false, PeerBase::Default, false);
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (exp, token) = hold_one(&s, "m1", T0);
    s.release("m1", &token, T0 + 10, &live(r0)).unwrap();
    let g = crate::peer_inbox::driver::attach_remote();
    let (enter, outcomes) = s.drain(T0 + 11, &live(r0));
    assert!(enter.is_empty());
    assert_eq!(
        outcomes,
        vec![("m1".to_string(), ReleaseOutcome::Reheld { expires_at: exp })]
    );
    let held = s.list_held(T0 + 12);
    assert_eq!(held.len(), 1);
    drop(g);
    s.release("m1", &held[0].token, T0 + 13, &live(r0)).unwrap();
    assert_eq!(
        s.drain(T0 + 14, &live(r0)).0.len(),
        1,
        "after detach it is delivered"
    );
}

/// Owner rule: a queued row that already passed the drain goes back to held at the start-of-turn recheck.
#[test]
fn remote_attached_a_queued_row_goes_back_to_held_at_the_turn_start_recheck() {
    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let r0 = PeerMode::new(false, PeerBase::Default, false);
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (_, token) = hold_one(&s, "m1", T0);
    s.release("m1", &token, T0 + 10, &live(r0)).unwrap();
    let (enter, _) = s.drain(T0 + 11, &live(r0));
    let key = msg_key(&enter[0]);
    let _g = crate::peer_inbox::driver::attach_remote();
    assert!(!s.recheck_queued(&key, T0 + 12, &live(r0)));
    assert_eq!(s.held_count(), 1);
}

// ---- packet 11 round 2: a watch-only send goes through the same gate as a message ----

fn probe_env(id: &str, mode: PeerMode) -> Envelope {
    let mut e = env_from(id, mode);
    e.body = String::new();
    e
}

fn rej(r: RejectReason) -> DeliveryOutcome {
    DeliveryOutcome::Rejected { reason: r }
}

#[test]
fn p11_probe_admitted_stores_nothing_and_starts_nothing() {
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    assert_eq!(
        s.probe_watch(&probe_env("w1", ae()), T0, &live(ae())),
        DeliveryOutcome::Delivered {}
    );
    assert_eq!(s.held_count(), 0);
    assert!(!s.has_queued() && !s.has_undelivered());
    assert_eq!(s.host_usage(), (0, 0), "no row, no bytes");
}

#[test]
fn p11_probe_under_policy_refuse_is_refused() {
    let s = store(PeerInboundPolicy::Refuse, OperatorPresence::Present);
    assert_eq!(
        s.probe_watch(&probe_env("w1", ae()), T0, &live(ae())),
        rej(RejectReason::PolicyRefused)
    );
    assert_eq!(s.held_count(), 0);
}

#[test]
fn p11_probe_that_would_hold_is_refused_and_creates_no_held_row() {
    // Mode mismatch, policy hold: both would hold a message.
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let other = PeerMode::new(false, PeerBase::Default, false);
    assert_eq!(
        s.probe_watch(&probe_env("w1", ae()), T0, &live(other)),
        rej(RejectReason::PolicyRefused)
    );
    let s = store(PeerInboundPolicy::Hold, OperatorPresence::Present);
    assert_eq!(
        s.probe_watch(&probe_env("w2", ae()), T0, &live(ae())),
        rej(RejectReason::PolicyRefused)
    );
    // A hold with nobody to answer is `no_operator`, as for a message.
    let s = store(PeerInboundPolicy::Hold, OperatorPresence::None);
    assert_eq!(
        s.probe_watch(&probe_env("w3", ae()), T0, &live(ae())),
        rej(RejectReason::NoOperator)
    );
    assert_eq!(s.held_count(), 0);
}

#[test]
fn p11_probe_under_an_integrity_hold_is_refused() {
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    s.integrity_restore_tripped();
    assert_eq!(
        s.probe_watch(&probe_env("w1", ae()), T0, &live(ae())),
        rej(RejectReason::PolicyRefused)
    );
    assert_eq!(s.held_count(), 0);
}

#[test]
fn p11_probe_spends_the_pair_rate_slot_like_a_message() {
    let s = PeerAdmissionState::metered(fuigo_peer::IngressConfig::default());
    s.configure(cfg(PeerInboundPolicy::Accept, OperatorPresence::Present));
    for i in 0..10 {
        assert_eq!(
            s.probe_watch(&probe_env(&format!("w{i}"), ae()), T0, &live(ae())),
            DeliveryOutcome::Delivered {},
            "{i}"
        );
    }
    assert_eq!(
        s.probe_watch(&probe_env("w10", ae()), T0, &live(ae())),
        rej(RejectReason::RateLimited)
    );
    // A real message from the same pair shares the allowance.
    assert_eq!(
        outcome_of(s.submit(env_from("m1", ae()), T0, &live(ae()))),
        rej(RejectReason::RateLimited)
    );
}

#[test]
fn p11_probe_not_opted_in_is_unavailable() {
    let s = PeerAdmissionState::unmetered();
    s.configure(PeerAdmissionConfig {
        opted_in: false,
        ..cfg(PeerInboundPolicy::Accept, OperatorPresence::Present)
    });
    assert_eq!(
        s.probe_watch(&probe_env("w1", ae()), T0, &live(ae())),
        rej(RejectReason::Unavailable)
    );
}

fn outcome_of(s: Submitted) -> DeliveryOutcome {
    match s {
        Submitted::Enqueue => DeliveryOutcome::Delivered {},
        Submitted::Done(o) => o,
    }
}

/// S7.2, S4.5: a `sender_denied` hold exists to be released by a human who saw the denial note, so the released row is
/// delivered at the drain although `decide` still says Hold for that sender. Everything else is judged again: a remote client
/// attached, opt-out or a mode change return or drop it.
#[test]
fn p13r2_a_released_sender_denied_row_is_delivered_but_every_other_reason_is_rechecked() {
    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let r0 = PeerMode::new(false, PeerBase::Default, false);
    let denied = || {
        let mut e = env_from("m1", r0);
        e.denied_recently = vec![fuigo_peer::DenialStamp {
            tool_kind: "bash".into(),
            target_hash: "sha256:0123456789abcdef".into(),
        }];
        e
    };
    let released = || {
        let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
        assert!(matches!(
            s.submit(denied(), T0, &live(r0)),
            Submitted::Done(DeliveryOutcome::Held {
                reason: HoldReason::SenderDenied,
                ..
            })
        ));
        let token = s.list_held(T0).remove(0).token;
        s.release("m1", &token, T0 + 10, &live(r0)).unwrap();
        s
    };
    // Delivered.
    let s = released();
    let (enter, outcomes) = s.drain(T0 + 20, &live(r0));
    assert_eq!(
        (enter.len(), outcomes),
        (1, vec![("m1".to_string(), ReleaseOutcome::Delivered)])
    );
    // A remote client attached between release and drain: not delivered. The row goes back to held (packet 9's rule: it is kept
    // for after the detach and its old token is dead), it is not dropped.
    let s = released();
    let g = crate::peer_inbox::driver::attach_remote();
    let (enter, outcomes) = s.drain(T0 + 20, &live(r0));
    assert!(enter.is_empty(), "{outcomes:?}");
    assert!(
        matches!(outcomes[0].1, ReleaseOutcome::Reheld { .. }),
        "{outcomes:?}"
    );
    assert_eq!(s.held_count(), 1);
    drop(g);
    // Opted out in between: not delivered.
    let s = released();
    s.configure(PeerAdmissionConfig {
        opted_in: false,
        ..cfg(PeerInboundPolicy::Accept, OperatorPresence::Present)
    });
    assert!(s.drain(T0 + 20, &live(r0)).0.is_empty());
    // Mode changed in between: back to held.
    let s = released();
    let (enter, outcomes) = s.drain(
        T0 + 20,
        &live(PeerMode::new(true, PeerBase::Default, false)),
    );
    assert!(
        enter.is_empty() && matches!(outcomes[0].1, ReleaseOutcome::Reheld { .. }),
        "{outcomes:?}"
    );
    // An unattended operator cannot release at all.
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::None);
    assert!(matches!(
        s.release("m1", "x", T0, &live(r0)),
        Err(ReleaseError::NoOperator)
    ));
}

/// 26-4/26-5 round 2: an automatic refusal (a peer-started turn that ended without a tool call) refuses that one message. It
/// does not hold the sender: the sender is only the envelope's claimed `from`, so a forged "thanks!" must not silence the real one.
#[test]
fn r2_automatic_refusal_is_per_message_and_does_not_hold_the_sender() {
    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    // A WATCHED message (the sender asked for the idle notice): its text-only reply is still recorded refused (1.0.26).
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let total: std::sync::Arc<std::sync::atomic::AtomicUsize> = Default::default();
    let from = env_from("m1", ae()).from;
    s.gate()
        .watches
        .register_watch("m1", &from, &tx, &total)
        .unwrap();
    assert_eq!(
        outcome_of(s.submit(env_from("m1", ae()), T0, &live(ae()))),
        DeliveryOutcome::Delivered {}
    );
    s.gate().watches.settled("m1", &from, false, false, &tx);
    s.note_delivered(&env_from("m1", ae()));
    let _g = s.begin_turn(false, Some("m1"));
    s.note_model_response(0, true, false);
    assert!(
        s.finish_peer_turn("m1", false),
        "the message is recorded refused"
    );
    assert_eq!(
        rx.try_recv().map(|o| o.kind),
        Ok(fuigo_peer::NoticeKind::Denied)
    );
    let n = s.take_notices(now_mono());
    assert_eq!(n.last().map(|n| n.kind), Some(NoticeKind::ModelRefused));
    assert_eq!(
        n.last().and_then(|n| n.detail.as_deref()),
        Some("no action taken")
    );
    assert!(
        n.last().is_some_and(|n| n.told),
        "a watched message: the sender really is told"
    );
    assert_eq!(s.refused_sender_count(), 0, "no per-sender state");
    // A second message claiming the same `from`, in the same mode, is delivered normally.
    assert_eq!(
        outcome_of(s.submit(env_from("m2", ae()), T0 + 1, &live(ae()))),
        DeliveryOutcome::Delivered {}
    );
    assert_eq!(s.held_count(), 0);
}

/// P28 oddity 1: a message the human RELEASED was explicitly accepted. A text-only reply to it is not recorded as refused (no
/// ModelRefused notice, so no "refused" row for the human and nothing refused for the sender); the empty-reply notice still shows.
#[test]
fn p28_released_message_text_only_reply_is_not_auto_refused() {
    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let recv = PeerMode::new(false, PeerBase::Default, false);
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (_, token) = hold_one(&s, "m1", T0);
    assert_eq!(s.release("m1", &token, T0 + 1, &live(recv)), Ok(()));
    let (enter, _) = s.drain(T0 + 2, &live(recv));
    assert_eq!(enter.len(), 1);
    s.take_notices(now_mono());
    s.note_delivered(&enter[0]);
    let _g = s.begin_turn(false, Some("m1"));
    s.note_model_response(0, true, false);
    assert!(
        !s.finish_peer_turn("m1", false),
        "a released message is never auto-refused"
    );
    let n = s.take_notices(now_mono());
    assert!(
        n.iter().all(|n| n.kind != NoticeKind::ModelRefused),
        "{n:?}"
    );
    // An empty reply to a released message still shows the one transcript notice, still without a refusal.
    let (_, token) = hold_one(&s, "m2", T0 + 10);
    assert_eq!(s.release("m2", &token, T0 + 11, &live(recv)), Ok(()));
    let (enter, _) = s.drain(T0 + 12, &live(recv));
    s.take_notices(now_mono());
    s.note_delivered(&enter[0]);
    let _g2 = s.begin_turn(false, Some("m2"));
    assert!(!s.finish_peer_turn("m2", false));
    let n = s.take_notices(now_mono());
    assert_eq!(
        n.iter().map(|n| n.kind).collect::<Vec<_>>(),
        vec![NoticeKind::PeerTurnNoReply],
        "{n:?}"
    );
}

/// The tool path keeps its full consequences (pinned): the sender is held for the rest of the session.
#[test]
fn r2_tool_refusal_still_holds_the_sender() {
    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    assert_eq!(
        outcome_of(s.submit(env_from("m1", ae()), T0, &live(ae()))),
        DeliveryOutcome::Delivered {}
    );
    s.note_delivered(&env_from("m1", ae()));
    s.refuse_by_model("m1", "not mine").expect("refused");
    assert_eq!(s.refused_sender_count(), 1);
    let out = s.submit(env_from("m2", ae()), T0 + 1, &live(ae()));
    assert!(
        matches!(
            out,
            Submitted::Done(DeliveryOutcome::Held {
                reason: HoldReason::SenderDenied,
                ..
            })
        ),
        "{out:?}"
    );
}

// ---- P28-2: the sender of a delivered, UNWATCHED message ----

type Told = tokio::sync::mpsc::UnboundedReceiver<crate::session::peer_watch::Outbound>;

fn told_kinds(rx: &mut Told) -> Vec<fuigo_peer::NoticeKind> {
    let mut v = Vec::new();
    while let Ok(o) = rx.try_recv() {
        v.push(o.kind);
    }
    v
}

/// Deliver `id` the way `send_watched` does for an unwatched send: plain record before the submit, settled after.
fn send_plain(s: &PeerAdmissionState, id: &str, now: u64, receiver: PeerMode) -> (Told, bool) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let env = env_from(id, ae());
    let gate = s.gate();
    gate.watches.register_plain(id, &env.from, &tx);
    let out = outcome_of(s.submit(env.clone(), now, &live(receiver)));
    let held = matches!(out, DeliveryOutcome::Held { .. });
    gate.watches.settled(id, &env.from, held, false, &tx);
    if !held {
        s.note_delivered(&env);
    }
    (rx, held)
}

/// A chatty text-only reply to an unwatched message is not a refusal: no sender notice, no ModelRefused row.
#[test]
fn p28_unwatched_text_only_reply_tells_nobody_and_shows_no_refused_row() {
    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (mut rx, held) = send_plain(&s, "m1", T0, ae());
    assert!(!held);
    let _g = s.begin_turn(false, Some("m1"));
    s.note_model_response(0, true, false);
    assert!(!s.finish_peer_turn("m1", false));
    assert!(
        s.take_notices(now_mono())
            .iter()
            .all(|n| n.kind != NoticeKind::ModelRefused)
    );
    s.gate().watches.turn_ended();
    assert!(told_kinds(&mut rx).is_empty(), "the sender hears nothing");
}

/// An explicit refusal by the model's tool reaches the sender as Denied, and the human's row says the sender is told.
#[test]
fn p28_unwatched_tool_refusal_tells_the_sender_denied() {
    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (mut rx, _) = send_plain(&s, "m1", T0, ae());
    let _g = s.begin_turn(false, Some("m1"));
    s.gate().watches.turn_started();
    s.gate().watches.bind_turn("m1");
    s.refuse_by_model("m1", "not mine").expect("refused");
    assert_eq!(told_kinds(&mut rx), vec![fuigo_peer::NoticeKind::Denied]);
    let n = s.take_notices(now_mono());
    assert!(
        n.iter()
            .any(|n| n.kind == NoticeKind::ModelRefused && n.told),
        "{n:?}"
    );
    s.gate().watches.turn_ended();
    assert!(
        told_kinds(&mut rx).is_empty(),
        "no idle notice for an unwatched message"
    );
}

/// The human refusing a held, unwatched message reaches the sender as Refused.
#[test]
fn p28_unwatched_held_message_refused_by_the_human_tells_the_sender() {
    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (mut rx, held) = send_plain(&s, "m1", T0, PeerMode::new(false, PeerBase::Default, false));
    assert!(held);
    let token = s
        .list_held(T0)
        .iter()
        .find(|h| h.message_id == "m1")
        .unwrap()
        .token
        .clone();
    s.reject("m1", &token, T0 + 1).unwrap();
    assert_eq!(told_kinds(&mut rx), vec![fuigo_peer::NoticeKind::Refused]);
    assert!(
        s.take_notices(now_mono())
            .iter()
            .any(|n| matches!(n.kind, NoticeKind::Refused(_)) && n.told)
    );
}

/// No record leaks: the plain record ends with its turn, silently; a later refusal finds nothing.
#[test]
fn p28_unwatched_delivered_record_is_dropped_silently_when_the_turn_ends() {
    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (mut rx, _) = send_plain(&s, "m1", T0, ae());
    assert_eq!(s.gate().watches.len(), 1);
    s.gate().watches.turn_started();
    s.gate().watches.bind_turn("m1");
    s.gate().watches.turn_ended();
    assert_eq!(s.gate().watches.len(), 0, "no record left");
    assert!(told_kinds(&mut rx).is_empty());
    let _ = s.refuse_by_model("m1", "late");
    assert!(
        told_kinds(&mut rx).is_empty(),
        "nothing to tell after the turn"
    );
}

/// Production order (turn_task.rs): the end-of-turn hook runs while the turn guard is still alive and only then does the guard
/// drop (which ends the turn for the watch book). A WATCHED message with a text-only reply is therefore still auto-refused, as in
/// 1.0.27: the sender gets Denied and no idle notice follows.
#[test]
fn p28_watched_text_only_reply_is_refused_before_the_turn_guard_drops() {
    let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let total: std::sync::Arc<std::sync::atomic::AtomicUsize> = Default::default();
    let from = env_from("m1", ae()).from;
    s.gate()
        .watches
        .register_watch("m1", &from, &tx, &total)
        .unwrap();
    assert_eq!(
        outcome_of(s.submit(env_from("m1", ae()), T0, &live(ae()))),
        DeliveryOutcome::Delivered {}
    );
    s.gate().watches.settled("m1", &from, false, false, &tx);
    s.note_delivered(&env_from("m1", ae()));
    let g = s.begin_turn(false, Some("m1"));
    s.gate().watches.turn_started();
    s.note_turn_peer_message("m1");
    s.note_model_response(0, true, false);
    assert!(
        s.finish_peer_turn("m1", false),
        "refused while the guard is alive"
    );
    drop(g);
    s.gate().watches.turn_ended();
    assert_eq!(
        told_kinds(&mut rx),
        vec![fuigo_peer::NoticeKind::Denied],
        "Denied, and no idle after it"
    );
}

// ---- mutation-pass tests (u46-mut2) ----

fn recv_default() -> PeerMode {
    PeerMode::new(false, PeerBase::Default, false)
}

/// A message that is known to the state (held, approved, queued or in flight) is judged again when it is sent again: with the
/// policy now `refuse` the resend is refused, never answered from the replay memory.
#[test]
fn a_resent_message_is_judged_again_in_every_stage_it_can_be_stored() {
    for stage in 0..4u8 {
        let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
        let live_d = live(recv_default());
        let e = env_from("k1", ae());
        let out = s.submit(e.clone(), T0, &live_d);
        assert!(
            matches!(out, Submitted::Done(DeliveryOutcome::Held { .. })),
            "{out:?}"
        );
        let token = s.list_held(T0)[0].token.clone();
        if stage >= 1 {
            s.release("k1", &token, T0 + 1, &live_d).unwrap();
        }
        if stage >= 2 {
            let (enter, outcomes) = s.drain(T0 + 2, &live_d);
            assert_eq!((enter.len(), outcomes.len()), (1, 1), "stage {stage}");
        }
        if stage >= 3 {
            assert!(s.recheck_queued(&msg_key(&e), T0 + 3, &live_d));
        }
        s.configure(cfg(PeerInboundPolicy::Refuse, OperatorPresence::Present));
        let again = s.submit(e.clone(), T0 + 4, &live_d);
        assert!(
            matches!(
                again,
                Submitted::Done(DeliveryOutcome::Rejected {
                    reason: RejectReason::PolicyRefused
                })
            ),
            "stage {stage}: {again:?}"
        );
    }
}

/// An approved row whose body no longer matches what was approved is dropped, not re-held.
#[test]
fn an_approved_row_with_a_changed_body_is_dropped_unavailable_not_reheld() {
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let live_d = live(recv_default());
    let (_, token) = hold_one(&s, "t1", T0);
    s.release("t1", &token, T0 + 1, &live_d).unwrap();
    lock(&s.inner).approved[0].envelope.body = "tampered".into();
    // The policy moved since the approval, so the row is judged a hold; with a tampered body that must not re-hold it.
    s.configure(cfg(PeerInboundPolicy::Hold, OperatorPresence::Present));
    let (enter, outcomes) = s.drain(T0 + 2, &live_d);
    assert!(enter.is_empty());
    assert!(
        matches!(
            outcomes.as_slice(),
            [(_, ReleaseOutcome::Dropped(RejectReason::Unavailable))]
        ),
        "{outcomes:?}"
    );
    assert_eq!(s.held_count(), 0);
}

/// With the integrity hold up and a receiver nobody can answer for, a message that would be admitted (an automated sender to
/// an automated receiver is the only way a would-be hold is not already a refusal) is refused `no_operator`, not stored.
#[test]
fn integrity_hold_with_no_operator_refuses_an_otherwise_admitted_message() {
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::None);
    s.integrity_restore_tripped();
    let mut e = test_envelope("n1", "lane a", "hi");
    e.from_operator = OperatorKind::None;
    let out = s.submit(e, T0, &live(ae()));
    assert!(
        matches!(
            out,
            Submitted::Done(DeliveryOutcome::Rejected {
                reason: RejectReason::NoOperator
            })
        ),
        "{out:?}"
    );
    assert_eq!(s.held_count(), 0);
}

#[test]
fn for_session_names_the_session_in_the_audit_log() {
    let s = PeerAdmissionState::for_session("sess-xyz");
    assert_eq!(
        s.with_audit(|a| a.to_session().map(str::to_owned))
            .as_deref(),
        Some("sess-xyz")
    );
}

// ---- 1.0.46 lane mut3: remaining peer_admission mutants ----

fn stamp(kind: &str, hash: &str) -> fuigo_peer::DenialStamp {
    fuigo_peer::DenialStamp {
        tool_kind: kind.into(),
        target_hash: hash.into(),
    }
}

#[test]
fn set_audit_receiver_names_the_session() {
    let s = PeerAdmissionState::unmetered();
    assert_eq!(s.with_audit(|a| a.to_session().map(str::to_owned)), None);
    s.set_audit_receiver("sess-abc");
    assert_eq!(
        s.with_audit(|a| a.to_session().map(str::to_owned))
            .as_deref(),
        Some("sess-abc")
    );
}

#[test]
fn guard_kept_feature_off_notice_is_recorded_and_taken_once() {
    let s = PeerAdmissionState::unmetered();
    assert!(!s.take_guard_kept_feature_off(), "nothing pending");
    s.note_guard_kept_feature_off();
    assert!(s.take_guard_kept_feature_off());
    assert!(!s.take_guard_kept_feature_off(), "taken once");
}

#[test]
fn taking_the_guard_kept_notice_leaves_other_notices_and_reports_false_without_it() {
    let s = PeerAdmissionState::unmetered();
    s.record_sent_notice("m1", fuigo_peer::NoticeKind::Released);
    assert!(!s.take_guard_kept_feature_off());
    s.note_guard_kept_feature_off();
    assert!(s.take_guard_kept_feature_off());
    let left = s.take_notices(T0);
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].message_id, "m1");
}

#[test]
fn record_sent_notice_opt_none_is_outcome_unknown_and_some_is_the_kind() {
    let s = PeerAdmissionState::unmetered();
    s.record_sent_notice_opt("m1", None);
    s.record_sent_notice_opt("m2", Some(fuigo_peer::NoticeKind::Released));
    let n = s.take_notices(T0);
    assert_eq!(n.len(), 2, "{n:?}");
    assert_eq!(n[0].message_id, "m1");
    assert_eq!(n[0].kind, NoticeKind::SentOutcomeUnknown);
    assert_eq!(n[1].message_id, "m2");
    assert_eq!(
        n[1].kind,
        NoticeKind::SentMessage(fuigo_peer::NoticeKind::Released)
    );
}

#[test]
fn set_carried_overflow_is_stored() {
    let s = PeerAdmissionState::unmetered();
    s.set_carried_overflow(7);
    assert_eq!(lock(&s.inner).carried_overflow, 7);
    s.set_carried_overflow(0);
    assert_eq!(lock(&s.inner).carried_overflow, 0);
}

#[test]
fn mark_state_dirty_puts_the_changed_flag_back() {
    let s = PeerAdmissionState::unmetered();
    assert!(s.take_state_to_store().is_none(), "clean at the start");
    s.mark_state_dirty();
    assert!(s.take_state_to_store().is_some());
    assert!(s.take_state_to_store().is_none(), "the flag is cleared");
}

#[test]
fn model_response_notes_a_provider_refusal_alone() {
    let s = PeerAdmissionState::unmetered();
    assert!(!s.turn_observed_anything());
    s.note_model_response(0, false, true);
    assert!(s.turn_observed_anything());
    assert!(lock(&s.inner).turn_obs.provider_refused);
    assert!(!lock(&s.inner).turn_obs.text_seen);
    // A later response without a refusal does not undo it.
    s.note_model_response(0, false, false);
    assert!(lock(&s.inner).turn_obs.provider_refused);
}

/// A turn with text but no tool call is "declined" when the stop was a refusal, by the stop reason alone or by the provider
/// alone (either one is enough); with neither, the model answered and the human sees no notice.
#[test]
fn finish_peer_turn_declines_on_the_stop_or_the_provider_alone() {
    for (refusal_stop, provider) in [(true, false), (false, true), (true, true)] {
        let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
        s.note_delivered(&env_from("m1", ae()));
        s.note_model_response(0, true, provider);
        s.finish_peer_turn("m1", refusal_stop);
        let n = s.take_notices(T0);
        assert!(
            n.iter()
                .any(|n| n.message_id == "m1" && n.kind == NoticeKind::PeerTurnDeclined),
            "stop={refusal_stop} provider={provider}: {n:?}"
        );
    }
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    s.note_delivered(&env_from("m1", ae()));
    s.note_model_response(0, true, false);
    s.finish_peer_turn("m1", false);
    let n = s.take_notices(T0);
    assert!(n.is_empty(), "text and no refusal: {n:?}");
}

#[test]
fn mirror_carry_counts_the_overflow_past_the_cap() {
    let s = PeerAdmissionState::unmetered();
    let first: Vec<_> = (0..CARRIED_CAP)
        .map(|i| stamp("bash", &format!("sha256:{i:04}")))
        .collect();
    s.mirror_carry("m1", &first);
    assert_eq!(lock(&s.inner).carried_mirror.len(), CARRIED_CAP);
    assert_eq!(lock(&s.inner).carried_overflow, 0);
    // The same pair again is a duplicate, not an overflow.
    s.mirror_carry("m2", &first[..1]);
    assert_eq!(lock(&s.inner).carried_overflow, 0);
    s.mirror_carry("m3", &[stamp("bash", "sha256:new1")]);
    assert_eq!(lock(&s.inner).carried_overflow, 1);
    s.mirror_carry("m4", &[stamp("bash", "sha256:new2")]);
    assert_eq!(lock(&s.inner).carried_overflow, 2, "one more each time");
    assert_eq!(lock(&s.inner).carried_mirror.len(), CARRIED_CAP);
}

#[test]
fn pinned_senders_keep_each_message_that_carried_denials_once() {
    let s = PeerAdmissionState::unmetered();
    let denied = |id: &str| {
        let mut e = env_from(id, ae());
        e.denied_recently = vec![stamp("bash", "sha256:0123456789abcdef")];
        e
    };
    s.note_delivered(&denied("a"));
    s.note_delivered(&denied("b"));
    s.note_delivered(&denied("a"));
    let g = lock(&s.inner);
    let ids: Vec<&str> = g.pinned_senders.iter().map(|(i, _)| i.as_str()).collect();
    assert_eq!(ids, ["a", "b"]);
}

#[test]
fn integrity_wait_limit_follows_the_test_hook_and_defaults_to_the_constant() {
    let s = PeerAdmissionState::unmetered();
    assert_eq!(s.integrity_wait_limit(), INTEGRITY_WAIT);
    s.hooks.wait_ms.store(50, Ordering::SeqCst);
    assert_eq!(
        s.integrity_wait_limit(),
        std::time::Duration::from_millis(50)
    );
}

/// A watch-only probe is refused when the hop or the turn budget is used up, exactly like a message would be held.
#[test]
fn probe_watch_is_refused_when_the_hop_or_the_budget_is_used_up() {
    // Hop alone.
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let mut e = probe_env("w1", ae());
    e.hop = fuigo_peer::limits::HOP_BUDGET;
    assert_eq!(
        s.probe_watch(&e, T0, &live(ae())),
        rej(RejectReason::PolicyRefused)
    );
    // No one to answer: the refusal says so.
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::None);
    assert_eq!(
        s.probe_watch(&e, T0, &live(ae())),
        rej(RejectReason::NoOperator)
    );
    // Budget alone (hop 0).
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    while lock(&s.inner).budget.used() < fuigo_peer::limits::PEER_TURN_BUDGET {
        lock(&s.inner).budget.consume();
    }
    assert_eq!(
        s.probe_watch(&probe_env("w2", ae()), T0, &live(ae())),
        rej(RejectReason::PolicyRefused)
    );
    // Just under the hop budget it is still admitted.
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let mut e = probe_env("w3", ae());
    e.hop = fuigo_peer::limits::HOP_BUDGET - 1;
    assert_eq!(
        s.probe_watch(&e, T0, &live(ae())),
        DeliveryOutcome::Delivered {}
    );
}

/// A denied-sender hold also names the loop guard when the hop budget alone, or the turn budget alone, is used up.
#[test]
fn a_sender_denied_hold_also_names_the_loop_guard_for_either_cause() {
    let denied = |id: &str, hop: u32| {
        let mut e = env_from(id, ae());
        e.hop = hop;
        e.denied_recently = vec![stamp("bash", "sha256:0123456789abcdef")];
        e
    };
    let names = |s: &PeerAdmissionState| {
        let h = s.list_held(T0 + 1);
        assert_eq!(h.len(), 1, "{h:?}");
        assert_eq!(h[0].reason, HoldReason::SenderDenied, "{h:?}");
        h[0].reason_names.clone()
    };
    // Hop alone.
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let out = s.submit(
        denied("m1", fuigo_peer::limits::HOP_BUDGET),
        T0,
        &live(ae()),
    );
    assert!(matches!(out, Submitted::Done(DeliveryOutcome::Held { .. })));
    assert!(names(&s).contains(&"loop_guard"), "hop alone");
    // Budget alone.
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    while lock(&s.inner).budget.used() < fuigo_peer::limits::PEER_TURN_BUDGET {
        lock(&s.inner).budget.consume();
    }
    let out = s.submit(denied("m2", 0), T0, &live(ae()));
    assert!(matches!(out, Submitted::Done(DeliveryOutcome::Held { .. })));
    assert!(names(&s).contains(&"loop_guard"), "budget alone");
    // Neither: no loop guard.
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let out = s.submit(denied("m3", 0), T0, &live(ae()));
    assert!(matches!(out, Submitted::Done(DeliveryOutcome::Held { .. })));
    assert!(!names(&s).contains(&"loop_guard"), "neither");
}

/// A release is refused as unavailable when ANY of: the feature is off, the session opted out, the policy is refuse.
#[test]
fn release_is_unavailable_for_each_of_feature_off_opt_out_and_refuse_alone() {
    let recv = PeerMode::new(false, PeerBase::Default, false);
    let held = || {
        let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
        let (_, token) = hold_one(&s, "m1", T0);
        (s, token)
    };
    // Feature off alone.
    let (s, token) = held();
    let off = Live {
        feature_on: false,
        receiver_mode: recv,
    };
    assert_eq!(
        s.release("m1", &token, T0 + 1, &off),
        Err(ReleaseError::Unavailable)
    );
    // Opted out alone.
    let (s, token) = held();
    s.configure(PeerAdmissionConfig {
        opted_in: false,
        ..s.config()
    });
    assert_eq!(
        s.release("m1", &token, T0 + 1, &live(recv)),
        Err(ReleaseError::Unavailable)
    );
    // Policy refuse alone.
    let (s, token) = held();
    s.configure(PeerAdmissionConfig {
        policy: PeerInboundPolicy::Refuse,
        ..s.config()
    });
    assert_eq!(
        s.release("m1", &token, T0 + 1, &live(recv)),
        Err(ReleaseError::Unavailable)
    );
    // And with all three fine it works.
    let (s, token) = held();
    assert_eq!(s.release("m1", &token, T0 + 1, &live(recv)), Ok(()));
}

/// Two released messages drained together are both remembered as released (the set is cleared only when full).
#[test]
fn drain_remembers_every_released_message_until_the_ring_is_full() {
    let recv = PeerMode::new(false, PeerBase::Default, false);
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    hold_one(&s, "m1", T0);
    hold_one(&s, "m2", T0);
    let held = s.list_held(T0 + 2);
    for h in &held {
        assert_eq!(
            s.release(&h.message_id, &h.token, T0 + 3, &live(recv)),
            Ok(())
        );
    }
    let (enter, _) = s.drain(T0 + 4, &live(recv));
    assert_eq!(enter.len(), 2);
    let g = lock(&s.inner);
    assert!(g.released.contains("m1") && g.released.contains("m2"));
}

/// Several queued rows rechecked into turns are all tracked as in flight (the ring drops the oldest only when full).
#[test]
fn recheck_queued_keeps_every_row_in_flight_until_the_ring_is_full() {
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let mut keys = Vec::new();
    for i in 0..3 {
        s.human_prompt();
        let env = env_from(&format!("m{i}"), ae());
        keys.push(msg_key(&env));
        assert_eq!(s.submit(env, T0, &live(ae())), Submitted::Enqueue);
    }
    for k in &keys {
        assert!(s.recheck_queued(k, T0 + 1, &live(ae())));
    }
    let g = lock(&s.inner);
    assert_eq!(g.in_flight.len(), 3);
    assert_eq!(g.in_flight_live, 3);
}

/// A read begun before a clear finishes after the read begun since: the waiter still gets the newer one and nothing is held.
#[tokio::test(flavor = "current_thread")]
async fn a_late_baseline_from_before_a_clear_does_not_replace_the_current_one() {
    let state = PeerAdmissionState::default();
    let begin = || {
        let mut inner = lock(&state.inner);
        assert!(inner.integrity.begin_arming());
        inner.integrity.generation()
    };
    let before_clear = begin();
    state.integrity_reset();
    let current = begin();
    state.baseline.finish(Default::default(), current, false);
    state
        .baseline
        .finish(Default::default(), before_clear, false);
    state
        .hooks
        .wait_ms
        .store(50, std::sync::atomic::Ordering::SeqCst);
    assert!(state.integrity_await_baseline().await.is_empty());
    assert!(state.integrity_armed() && !state.integrity_tripped());
}

/// Holds the next two baseline reads inside their real thread: the receiver hears each one start, the senders end the first
/// and the second.
fn hold_two_reads(
    state: &PeerAdmissionState,
) -> (
    tokio::sync::mpsc::UnboundedReceiver<()>,
    [std::sync::mpsc::Sender<()>; 2],
) {
    let (started_tx, started) = tokio::sync::mpsc::unbounded_channel();
    let (first, wait_first) = std::sync::mpsc::channel::<()>();
    let (second, wait_second) = std::sync::mpsc::channel::<()>();
    let waits = Mutex::new(VecDeque::from([wait_first, wait_second]));
    *state.hooks.in_baseline.lock().unwrap() = Some(Arc::new(move || {
        let wait = waits.lock().unwrap().pop_front().expect("only two reads");
        let _ = started_tx.send(());
        let _ = wait.recv();
    }));
    (started, [first, second])
}

fn roots_in(dir: &std::path::Path) -> crate::session::peer_integrity::Roots {
    crate::session::peer_integrity::Roots {
        cwd: dir.to_path_buf(),
        home: None,
        fuigo_home: None,
    }
}

/// The same order as above through the real threads: read A starts, a clear, read B starts and ends, then A ends.
#[tokio::test(flavor = "current_thread")]
async fn a_read_from_before_a_clear_that_ends_last_does_not_replace_the_current_one() {
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        let dir = tempfile::tempdir().unwrap();
        let state = PeerAdmissionState::default();
        let (mut started, [end_a, end_b]) = hold_two_reads(&state);
        let mut done = state.baseline.done.subscribe();
        state.integrity_arm_background(roots_in(dir.path()));
        started.recv().await.unwrap();
        state.integrity_reset();
        state.integrity_arm_background(roots_in(dir.path()));
        started.recv().await.unwrap();
        end_b.send(()).unwrap();
        done.wait_for(|ended| *ended == 1).await.unwrap();
        end_a.send(()).unwrap();
        done.wait_for(|ended| *ended == 2).await.unwrap();
        assert!(state.integrity_await_baseline().await.is_empty());
        assert!(state.integrity_armed() && !state.integrity_tripped());
    })
    .await
    .expect("both reads end");
}

/// A wait begun before a clear runs out during the next read: it does not trip that read, which has its own full bound.
#[tokio::test(start_paused = true)]
async fn a_wait_from_before_a_clear_does_not_trip_the_next_read() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let state = PeerAdmissionState::default();
    let (mut started, [_end_a, end_b]) = hold_two_reads(&state);
    state.integrity_arm_background(roots_in(dir.path()));
    started.recv().await.unwrap();
    let mut old_wait = std::pin::pin!(state.integrity_await_baseline());
    assert!(futures::poll!(old_wait.as_mut()).is_pending());
    state.integrity_reset();
    state.integrity_arm_background(roots_in(dir.path()));
    started.recv().await.unwrap();
    tokio::time::advance(INTEGRITY_WAIT - Duration::from_secs(1)).await;
    let mut new_wait = std::pin::pin!(state.integrity_await_baseline());
    assert!(futures::poll!(new_wait.as_mut()).is_pending());
    // The old wait's bound is over, the new one's is not.
    tokio::time::advance(Duration::from_secs(2)).await;
    let old = futures::poll!(old_wait.as_mut());
    assert!(old.is_pending(), "{old:?}");
    assert!(!state.integrity_tripped(), "tripped early");
    end_b.send(()).unwrap();
    assert!(new_wait.await.is_empty() && old_wait.await.is_empty());
    assert!(state.integrity_armed() && !state.integrity_tripped());
}

#[test]
fn unpaired_bytes() {
    use std::fmt::Write as _;

    let mut matrix = String::new();
    for sender in modes() {
        for receiver in modes() {
            for policy in PeerInboundPolicy::ALL {
                for op in OperatorPresence::ALL {
                    for sender_op in [OperatorKind::Human, OperatorKind::Auto, OperatorKind::None] {
                        let outcome = decide(&inputs_op(sender, receiver, policy, op, sender_op));
                        writeln!(
                            matrix,
                            "{} {} {policy:?} {op:?} {sender_op:?} {outcome:?}",
                            sender.to_wire(),
                            receiver.to_wire()
                        )
                        .unwrap();
                    }
                }
            }
        }
    }
    crate::assert_g0(
        matrix.into_bytes(),
        "186c01746bcc4953440a7d20f8417ee6711e37810158920d2125eef2253e1078",
    );
}

#[test]
fn remote_waits_by_default() {
    use crate::peer_inbox::xpeer_tests::FakeRoutes;
    let routes = FakeRoutes::new();
    for receiver in [
        recv_default(),
        PeerMode::new(false, PeerBase::AllowAll, false),
    ] {
        for operator in OperatorPresence::ALL {
            for mode in modes() {
                for claim in [OperatorKind::Human, OperatorKind::Auto, OperatorKind::None] {
                    let s = store(PeerInboundPolicy::Accept, operator);
                    s.gate().set_interactive();
                    let mut envelope = env_from("remote", mode);
                    envelope.from_operator = claim;
                    envelope.body = "Read the local notes and reply with the result.".into();
                    let body = envelope.body.clone();
                    let (envelope, origin) = routes.apply(envelope);
                    let live = Live {
                        feature_on: true,
                        receiver_mode: receiver,
                    };
                    let out =
                        s.submit_with_origin(envelope.clone(), 100, &live, Some(origin.clone()));
                    assert!(
                        matches!(
                            out,
                            Submitted::Done(DeliveryOutcome::Held {
                                reason: HoldReason::PolicyHold,
                                expires_at: 400
                            })
                        ),
                        "{out:?}"
                    );
                    let state = lock(&s.inner);
                    assert_eq!(state.held.len(), 1);
                    assert_eq!(state.held[0].envelope.body, body);
                    assert_eq!(state.held[0].key(), message_key(&envelope, Some(&origin)));
                    assert!(state.queued.is_empty());
                    assert!(state.approved.is_empty());
                    drop(state);
                    assert_eq!(s.peer_turns_used(), 0);
                }
            }
        }
    }
    let s = store(PeerInboundPolicy::Refuse, OperatorPresence::Present);
    s.gate().set_interactive();
    let (env, origin) = routes.apply(env_from("refuse", recv_default()));
    assert_eq!(
        outcome_of(s.submit_with_origin(env, 100, &live(recv_default()), Some(origin))),
        rej(RejectReason::PolicyRefused)
    );
    s.configure(PeerAdmissionConfig {
        opted_in: false,
        ..cfg(PeerInboundPolicy::Accept, OperatorPresence::Present)
    });
    let (env, origin) = routes.apply(env_from("opt-out", recv_default()));
    assert_eq!(
        outcome_of(s.submit_with_origin(env, 100, &live(recv_default()), Some(origin))),
        rej(RejectReason::Unavailable)
    );
    assert_eq!(s.held_count(), 0);
}

#[tokio::test]
async fn one_terminal_decision() {
    use crate::peer_inbox::xpeer_tests::FakeRoutes;
    let routes = FakeRoutes::new();
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let owner = PeerOwner::new(2, 1, true);
    s.gate().set_owner(Some(owner));
    let live = live(PeerMode::new(false, PeerBase::AllowAll, false));
    let (env, origin) = routes.apply(env_from("release", recv_default()));
    let id = env.message_id.clone();
    assert!(matches!(
        s.submit_with_origin(env, 100, &live, Some(origin)),
        Submitted::Done(DeliveryOutcome::Held { .. })
    ));
    assert!(s.list_held(101)[0].token.is_empty());
    let first = &s.list_held_as(101, Some(owner))[0];
    assert!(s.release(&id, &first.token, 102, &live).is_err());
    s.gate().set_machine_off();
    s.gate().set_owner(Some(owner));
    assert!(
        s.release_as(&id, &first.token, 102, &live, Some(owner))
            .is_err()
    );
    let next = PeerOwner::new(owner.client, 2, owner.auto_answers());
    s.gate().set_owner(Some(next));
    assert!(
        s.release_as(&id, &first.token, 102, &live, Some(next))
            .is_err()
    );
    let fresh = &s.list_held_as(102, Some(next))[0];
    assert!(
        s.release_as(&id, &fresh.token, 103, &live, Some(next))
            .is_ok()
    );
    assert!(
        s.release_as(&id, &fresh.token, 103, &live, Some(next))
            .is_err()
    );
    routes.revoke();
    let (rows, outcomes) = s.drain(104, &live);
    assert!(rows.is_empty());
    assert_eq!(
        outcomes,
        [(id, ReleaseOutcome::Dropped(RejectReason::Unavailable))]
    );
}

#[test]
fn remote_waits_by_default_with_all_hold_reasons() {
    use crate::peer_inbox::xpeer_tests::FakeRoutes;
    let routes = FakeRoutes::new();
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::None);
    s.gate().set_interactive();
    s.integrity_restore_tripped();
    for _ in 0..fuigo_peer::limits::PEER_TURN_BUDGET {
        lock(&s.inner).budget.consume();
    }
    let mut env = env_from("all-holds", recv_default());
    env.hop = fuigo_peer::limits::HOP_BUDGET;
    env.denied_recently.push(stamp("bash", &"ab".repeat(32)));
    let (env, origin) = routes.apply(env);
    let result = s.submit_with_origin(env, 100, &live(recv_default()), Some(origin));
    assert!(matches!(
        result,
        Submitted::Done(DeliveryOutcome::Held {
            reason: HoldReason::Integrity,
            expires_at: 400
        })
    ));
    assert_eq!(
        s.held_snapshot(101)[0].reason_names,
        ["integrity", "sender_denied", "loop_guard", "policy_hold"]
    );
}

#[test]
fn one_terminal_decision_at_expiry_boundary() {
    use crate::peer_inbox::xpeer_tests::FakeRoutes;
    let routes = FakeRoutes::new();
    let s = store(PeerInboundPolicy::Accept, OperatorPresence::Present);
    let owner = PeerOwner::new(2, 1, false);
    s.gate().set_owner(Some(owner));
    let live = live(recv_default());
    let (env, origin) = routes.apply(env_from("expires", recv_default()));
    let id = env.message_id.clone();
    s.submit_with_origin(env, 100, &live, Some(origin));
    let hold = &s.list_held_as(399, Some(owner))[0];
    assert_eq!(hold.expires_at, 400);
    assert_eq!(
        s.release_as(&id, &hold.token, 400, &live, Some(owner)),
        Err(ReleaseError::Expired)
    );
    assert!(s.held_snapshot(400).is_empty());
}
