#![allow(
    clippy::disallowed_methods,
    reason = "fixture files are in the test's temporary Remote store"
)]

use std::sync::Mutex;

use uuid::Uuid;

use super::*;
use crate::phone::devices::Device;
use crate::phone::relay_server::{self as fixture, Identity, WSS, eventually, next, put};

const SECRET: &str = "c3ludGhldGljLWhvc3Q";
const SUB: Uuid = Uuid::from_u128(42);
const SESSION_ID: Uuid = Uuid::from_u128(43);
const WAIT: Duration = Duration::from_secs(10);

/// A synthetic identity in the access-token slot (design 11, "test-only providers").
struct Synthetic {
    secret: Mutex<String>,
    expiry: Mutex<u64>,
    /// `Some(true)`: Members Auth's named refusal; `Some(false)`: an uncertain renewal.
    fail: Mutex<Option<bool>>,
    calls: Mutex<Vec<Option<Session>>>,
    /// A local logout in some process: the saved login no longer matches.
    signed_out: std::sync::atomic::AtomicBool,
    /// The next unforced access waits this long first (a slow lock or network refresh inside the loop).
    stall: Mutex<Option<Duration>>,
}

impl Synthetic {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            secret: Mutex::new(SECRET.to_owned()),
            expiry: Mutex::new(now_ms() / 1000 + 3_600),
            fail: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
            signed_out: std::sync::atomic::AtomicBool::new(false),
            stall: Mutex::new(None),
        })
    }

    fn session(&self) -> Session {
        Session {
            sub: SUB,
            session_id: SESSION_ID,
            expiry: *self.expiry.lock().unwrap(),
            login_generation: 1,
        }
    }

    fn forced(&self) -> usize {
        self.calls.lock().unwrap().iter().flatten().count()
    }
}

impl Access for Synthetic {
    fn access(
        &self,
        expired: Option<Session>,
    ) -> impl Future<Output = Result<RelayAccess, AuthError>> + Send {
        let stall = expired
            .is_none()
            .then(|| self.stall.lock().unwrap().take())
            .flatten();
        self.calls.lock().unwrap().push(expired);
        let answer = match *self.fail.lock().unwrap() {
            Some(true) => Err(AuthError::SignedOut),
            Some(false) => Err(AuthError::Reconnecting),
            None => Ok(RelayAccess::synthetic(
                self.session(),
                &self.secret.lock().unwrap(),
            )),
        };
        async move {
            if let Some(stall) = stall {
                tokio::time::sleep(stall).await;
            }
            answer
        }
    }

    fn signed_in(&self, _: &Session) -> bool {
        !self.signed_out.load(std::sync::atomic::Ordering::SeqCst)
    }
}

fn identity() -> Identity {
    Identity {
        sub: SUB,
        session: crate::phone::keys::session_hash(SESSION_ID),
    }
}

/// A home with a host key and one confirmed phone at the relay's counter 1.
fn paired_home() -> (tempfile::TempDir, StaticKey) {
    let home = tempfile::tempdir().unwrap();
    let key = StaticKey::load_or_create(home.path()).unwrap();
    let mut counters = PairingCounters::default();
    assert_eq!(counters.observe(SUB, 1), CounterObservation::Increased);
    let phone = [7; 32];
    DeviceStore::new(home.path())
        .pair_confirmed(
            Device {
                sub: SUB,
                device_id: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key_id(&phone)),
                name: "Phone".to_owned(),
                x25519_pub: phone,
                pairing_counter: 1,
                paired_unix: 1,
                last_seen_unix: now_ms() / 1000,
                push: None,
                confirmation: String::new(),
            },
            &counters,
            &key,
        )
        .unwrap();
    (home, key)
}

async fn linked<A: Access>(
    relay: &fixture::Relay,
    access: Arc<A>,
    home: &Path,
    enabled: bool,
) -> Handle {
    Link::new(access, home, "Desk")
        .with_destination(Destination::fixture(WSS, relay.dial()), enabled)
        .spawn()
}

async fn status_becomes(handle: &mut Handle, wanted: Status) -> bool {
    tokio::time::timeout(WAIT, handle.status.wait_for(|status| *status == wanted))
        .await
        .is_ok_and(|seen| seen.is_ok())
}

#[test]
fn only_the_exact_pinned_destination_passes() {
    assert!(gate(RELAY_WSS, RELAY_WSS).is_ok());
    // Refused even when equal to their own pin: the structure is checked, not only the spelling.
    for url in [
        "ws://remote.murage.ai/v1/remote/ws",
        "http://remote.murage.ai/v1/remote/ws",
        "wss://user:secret@remote.murage.ai/v1/remote/ws",
        "wss://user@remote.murage.ai/v1/remote/ws",
        "wss://127.0.0.1/v1/remote/ws",
        "wss://[::1]/v1/remote/ws",
        "wss://localhost/v1/remote/ws",
        "wss://relay.localhost/v1/remote/ws",
        "wss://remote.murage.ai:8443/v1/remote/ws",
        "wss://remote.murage.ai:443/v1/remote/ws",
        "wss://remote.murage.ai/v1/remote/ws?token=x",
        "wss://remote.murage.ai/v1/remote/ws#x",
        "wss://remote.murage.ai/other/ws",
        "wss://REMOTE.murage.ai/v1/remote/ws",
        "wss://remote.murage.ai/v1/remote/%77s",
    ] {
        assert!(gate(url, url).is_err(), "{url}");
        assert!(gate(url, RELAY_WSS).is_err(), "{url}");
    }
    // Deceptive neighbours of the pin, and the fixture origin, never pass for the release pin.
    for url in [
        "wss://remote.murage.ai.example.test/v1/remote/ws",
        "wss://evilremote.murage.ai/v1/remote/ws",
        "wss://remote.murage.ai/v1/remote/ws/",
        "wss://remote.murage.ai/v1/remote/wss",
        WSS,
    ] {
        assert!(gate(url, RELAY_WSS).is_err(), "{url}");
    }
    let release = Destination {
        wss: RELAY_WSS,
        dial: None,
    };
    for name in CONTROLS {
        assert_eq!(
            release.control(name).unwrap().as_str(),
            format!("https://remote.murage.ai/v1/remote/{name}")
        );
    }
    for name in ["token", "ws", "renew?x=1", "../renew", "", "logout/"] {
        assert!(release.control(name).is_err(), "{name}");
    }
    // This build has no relay pin, so no release destination exists.
    assert!(super::super::RELAY_URL.is_none() && Destination::release().is_none());
}

/// With Remote off, or with no compiled relay, the link contacts nothing and asks for no credential.
#[tokio::test]
async fn remote_off_or_no_relay_attempts_no_connection() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let (home, _key) = paired_home();
    let access = Synthetic::new();
    let mut off = linked(&relay, access.clone(), home.path(), false).await;
    let mut unpinned = Link::new(access.clone(), home.path(), "Desk").spawn();
    for handle in [&mut off, &mut unpinned] {
        assert!(status_becomes(handle, Status::Off).await);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(relay.shared.seen.lock().unwrap().is_empty());
    assert!(access.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn host_registers_acknowledges_and_routes_after_ready() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    relay.shared.admit(
        "cGhvbmU",
        Identity {
            sub: SUB,
            session: [5; 32],
        },
    );
    let (home, key) = paired_home();
    let mut handle = linked(&relay, Synthetic::new(), home.path(), true).await;
    assert!(status_becomes(&mut handle, Status::Ready).await);
    let Some(Event::Ready(host_e)) = handle.events.recv().await else {
        panic!("no ready event");
    };
    assert_eq!(
        relay.shared.host_ready(SUB),
        Some((key_id(&key.public()), "Desk".to_owned()))
    );
    // Registration came before the acknowledgement, and nothing before both.
    let sent: Vec<u8> = relay
        .shared
        .from_hosts
        .lock()
        .unwrap()
        .iter()
        .map(|f| f[0])
        .collect();
    assert_eq!(sent, vec![2, 3]);
    let seen = relay.shared.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        (seen[0].method.as_str(), seen[0].target.as_str()),
        ("GET", "/v1/remote/ws")
    );
    assert_upgrade_headers(&seen[0], SECRET);
    let mut phone = relay.phone("cGhvbmU").await;
    let (_, _, phone_e, _) = next(&mut phone).await.unwrap();
    put(&mut phone, 5, [0; 8], [0; 8], b"\x05Phone").await;
    assert_eq!(next(&mut phone).await.unwrap().0, 6);
    put(&mut phone, 13, [0; 8], host_e, &[4; 64]).await;
    let Some(Event::Peer {
        kind,
        from,
        payload,
    }) = handle.events.recv().await
    else {
        panic!("no peer frame");
    };
    assert_eq!((kind, from, &payload[16..48]), (13, phone_e, &[5; 32][..]));
    handle
        .send
        .send(Outgoing {
            kind: 14,
            to: phone_e,
            payload: vec![6; 48],
        })
        .await
        .unwrap();
    assert_eq!(
        next(&mut phone).await.unwrap(),
        (14, host_e, phone_e, vec![6; 48])
    );
}

/// The host upgrade carries exactly the bearer and the WebSocket handshake: no Origin, subprotocol, cookie, API key,
/// identity header or query.
fn assert_upgrade_headers(seen: &fixture::Seen, bearer: &str) {
    for (name, value) in &seen.headers {
        match name.as_str() {
            "authorization" => assert_eq!(value, &format!("Bearer {bearer}")),
            "host" => assert_eq!(value, fixture::HOST),
            "connection" | "upgrade" | "sec-websocket-version" | "sec-websocket-key" => {}
            other => panic!("unexpected upgrade header {other}"),
        }
    }
}

#[tokio::test]
async fn the_designated_endpoint_renews_and_presents_a_replacement_once() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    relay.shared.admit("cmVwbGFjZW1lbnQ", identity());
    *relay.shared.lease.lock().unwrap() = (90_000, 200);
    let (home, _key) = paired_home();
    let access = Synthetic::new();
    // A token that is due for rotation in about two seconds: the link asks for the current one from then on.
    *access.expiry.lock().unwrap() = now_ms() / 1000 + 62;
    let mut handle = linked(&relay, access.clone(), home.path(), true).await;
    assert!(status_becomes(&mut handle, Status::Ready).await);
    let Some(Event::Ready(host_e)) = handle.events.recv().await else {
        panic!("no ready event");
    };
    assert!(eventually(WAIT, || !relay.shared.renewals().is_empty()).await);
    let endpoint = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(host_e);
    // No further assignment: the replacement token below is presented exactly once.
    *relay.shared.lease.lock().unwrap() = (90_000, 0);
    *access.secret.lock().unwrap() = "cmVwbGFjZW1lbnQ".to_owned();
    *access.expiry.lock().unwrap() = now_ms() / 1000 + 3_600;
    let replaced = || {
        relay
            .shared
            .renewals()
            .iter()
            .filter(|seen| {
                seen.headers.iter().any(|(name, value)| {
                    name == "authorization" && value == "Bearer cmVwbGFjZW1lbnQ"
                })
            })
            .count()
    };
    assert!(eventually(WAIT, || replaced() == 1).await);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(replaced(), 1);
    for seen in relay.shared.renewals() {
        assert_eq!(seen.method, "POST");
        let body: serde_json::Value = serde_json::from_slice(&seen.body).unwrap();
        assert_eq!(body, serde_json::json!({ "endpoint": endpoint }));
        assert!(
            seen.headers
                .iter()
                .all(|(name, _)| name != "cookie" && name != "origin" && name != "apikey")
        );
    }
    assert_eq!(*handle.status.borrow(), Status::Ready);
    assert_eq!(relay.shared.upgrades(), 1);
}

/// R-408, R-409, Amendment 4: a relay refusal or `retry` is "reconnecting"; only Members Auth's own answer signs out.
#[tokio::test]
async fn a_relay_refusal_reconnects_and_only_auth_signs_out() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let (home, _key) = paired_home();
    let access = Synthetic::new();
    *relay.shared.refuse.lock().unwrap() = Some((503, "retry"));
    let mut handle = linked(&relay, access.clone(), home.path(), true).await;
    assert!(eventually(WAIT, || relay.shared.upgrades() >= 3).await);
    // The client shows Connecting while an attempt is in flight, and the relay counts the upgrade before the client has the
    // refusal, so the status is only Reconnecting once that refusal has been read: wait for it, never read it at the count.
    assert!(status_becomes(&mut handle, Status::Reconnecting).await);
    assert_eq!(access.forced(), 0, "retry never asks for a checked renewal");
    for (status, name) in [(401, "unauthorized"), (403, "forbidden")] {
        *relay.shared.refuse.lock().unwrap() = Some((status, name));
        let forced = access.forced();
        assert!(eventually(WAIT, || access.forced() > forced + 1).await);
        assert_ne!(*handle.status.borrow(), Status::SignedOut);
    }
    // A redirect is never followed.
    *relay.shared.refuse.lock().unwrap() = Some((307, "moved"));
    let upgrades = relay.shared.upgrades();
    assert!(eventually(WAIT, || relay.shared.upgrades() > upgrades + 1).await);
    assert!(
        relay
            .shared
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|seen| seen.target == "/v1/remote/ws")
    );
    *access.fail.lock().unwrap() = Some(true);
    assert!(status_becomes(&mut handle, Status::SignedOut).await);
    let upgrades = relay.shared.upgrades();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        relay.shared.upgrades(),
        upgrades,
        "signed out: no further contact"
    );
}

#[tokio::test]
async fn an_uncertain_renewal_stays_reconnecting() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let (home, _key) = paired_home();
    let access = Synthetic::new();
    *access.fail.lock().unwrap() = Some(false);
    let mut handle = linked(&relay, access.clone(), home.path(), true).await;
    assert!(eventually(WAIT, || access.calls.lock().unwrap().len() >= 3).await);
    assert_eq!(*handle.status.borrow(), Status::Reconnecting);
    assert!(relay.shared.seen.lock().unwrap().is_empty());
    *access.fail.lock().unwrap() = None;
    assert!(status_becomes(&mut handle, Status::Ready).await);
}

/// 4001 asks Members Auth again; 4000 and a missing pong reconnect; 4002 reconnects at once and, with the counter
/// raised past every pairing, ends in "pair again" without acknowledging (Amendment 2).
#[tokio::test]
async fn closes_and_counter_changes_end_as_the_wire_says() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let (home, _key) = paired_home();
    let access = Synthetic::new();
    let mut handle = linked(&relay, access.clone(), home.path(), true).await;
    assert!(status_becomes(&mut handle, Status::Ready).await);
    relay.shared.close_all(SUB, 4001);
    assert!(eventually(WAIT, || access.forced() == 1).await);
    assert!(
        eventually(WAIT, || relay.shared.upgrades() == 2
            && relay.shared.host_ready(SUB).is_some())
        .await
    );
    relay.shared.close_all(SUB, 4000);
    assert!(
        eventually(WAIT, || relay.shared.upgrades() == 3
            && relay.shared.host_ready(SUB).is_some())
        .await
    );
    relay
        .shared
        .mute_pong
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(eventually(WAIT, || relay.shared.upgrades() >= 4).await);
    relay
        .shared
        .mute_pong
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(eventually(WAIT, || relay.shared.host_ready(SUB).is_some()).await);
    assert_eq!(access.forced(), 1);
    // A lower relay value is ignored and never acknowledged.
    relay.shared.set_counter(SUB, 0);
    let acks = || {
        relay
            .shared
            .from_hosts
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f[0] == 3)
            .map(|f| f[17..].to_vec())
            .collect::<Vec<_>>()
    };
    let before = relay.shared.upgrades();
    relay.shared.close_all(SUB, 4000);
    assert!(eventually(WAIT, || relay.shared.upgrades() >= before + 2).await);
    assert!(!acks().contains(&0u64.to_be_bytes().to_vec()));
    relay.shared.set_counter(SUB, 2);
    relay.shared.close_all(SUB, 4002);
    assert!(status_becomes(&mut handle, Status::PairAgain).await);
    assert!(!acks().contains(&2u64.to_be_bytes().to_vec()));
    // The raised mark is saved, so the stale pairing never qualifies again.
    let mut store = DeviceStore::new(home.path());
    let counters = PairingCounters::load(&mut store);
    assert!(counters.is_current(SUB, 2));
    let upgrades = relay.shared.upgrades();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(relay.shared.upgrades(), upgrades);
}

#[tokio::test]
async fn no_qualifying_pairing_means_pair_again_without_contact() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let home = tempfile::tempdir().unwrap();
    StaticKey::load_or_create(home.path()).unwrap();
    let access = Synthetic::new();
    let mut handle = linked(&relay, access, home.path(), true).await;
    assert!(status_becomes(&mut handle, Status::PairAgain).await);
    assert!(relay.shared.seen.lock().unwrap().is_empty());
}

/// Part 4 binding (1) and (2): with no pairing, the link runs only while the pager shows a live offer (the first
/// pairing of a machine), and its handle shows the pairing counter it observed before `Ready`.
#[tokio::test]
async fn a_live_offer_lets_a_machine_with_no_pairing_connect() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let home = tempfile::tempdir().unwrap();
    StaticKey::load_or_create(home.path()).unwrap();
    let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut handle = Link::new(Synthetic::new(), home.path(), "Desk")
        .with_destination(Destination::fixture(WSS, relay.dial()), true)
        .with_offer(live.clone())
        .spawn();
    assert!(status_becomes(&mut handle, Status::Ready).await);
    assert!(matches!(handle.events.recv().await, Some(Event::Ready(_))));
    assert_eq!(*handle.observed.borrow(), Some((SUB, 1)));
    drop(handle);

    // The offer ended: the same machine makes no contact.
    live.store(false, std::sync::atomic::Ordering::SeqCst);
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let mut handle = Link::new(Synthetic::new(), home.path(), "Desk")
        .with_destination(Destination::fixture(WSS, relay.dial()), true)
        .with_offer(live)
        .spawn();
    assert!(status_becomes(&mut handle, Status::PairAgain).await);
    assert!(relay.shared.seen.lock().unwrap().is_empty());
}

/// A KK1 from a session blocked in HOST_STATE never reaches the endpoint; a valid one does.
#[tokio::test]
async fn a_blocked_session_is_refused_at_kk1() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    relay.shared.admit(
        "YmxvY2tlZA",
        Identity {
            sub: SUB,
            session: [8; 32],
        },
    );
    relay.shared.admit(
        "YWxsb3dlZA",
        Identity {
            sub: SUB,
            session: [9; 32],
        },
    );
    let (home, _key) = paired_home();
    // The fixture admits the blocked phone anyway: an active relay lying about its block list.
    let mut handle = linked(&relay, Synthetic::new(), home.path(), true).await;
    assert!(status_becomes(&mut handle, Status::Ready).await);
    let Some(Event::Ready(host_e)) = handle.events.recv().await else {
        panic!()
    };
    let mut blocked = relay.phone("YmxvY2tlZA").await;
    let mut allowed = relay.phone("YWxsb3dlZA").await;
    for phone in [&mut blocked, &mut allowed] {
        next(phone).await.unwrap();
        put(phone, 5, [0; 8], [0; 8], b"\x05Phone").await;
        next(phone).await.unwrap();
    }
    let mut removed = vec![8; 32];
    let mut injected = vec![8u8];
    injected.extend([0; 8]);
    injected.extend(host_e);
    injected.append(&mut removed);
    relay.shared.inject(SUB, injected);
    tokio::time::sleep(Duration::from_millis(100)).await;
    put(&mut blocked, 13, [0; 8], host_e, &[1; 64]).await;
    put(&mut allowed, 13, [0; 8], host_e, &[2; 64]).await;
    let Some(Event::Peer { payload, .. }) = handle.events.recv().await else {
        panic!()
    };
    assert_eq!(&payload[16..48], &[9; 32]);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), handle.events.recv())
            .await
            .is_err()
    );
}

/// SESSION_REMOVED ends the established tunnels of that session, not only its next handshake: the endpoint hears
/// it as lost and later DATA or KK1 from it on this socket never arrives. Other sessions keep their tunnels.
#[tokio::test]
async fn a_removed_session_ends_its_established_tunnels() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    for (secret, session) in [("cmVtb3ZlZA", [8; 32]), ("a2VwdA", [9; 32])] {
        relay.shared.admit(secret, Identity { sub: SUB, session });
    }
    let (home, _key) = paired_home();
    let mut handle = linked(&relay, Synthetic::new(), home.path(), true).await;
    assert!(status_becomes(&mut handle, Status::Ready).await);
    let Some(Event::Ready(host_e)) = handle.events.recv().await else {
        panic!()
    };
    let mut removed = relay.phone("cmVtb3ZlZA").await;
    let mut kept = relay.phone("a2VwdA").await;
    let mut from = Vec::new();
    for (phone, fill) in [(&mut removed, 1u8), (&mut kept, 2)] {
        next(phone).await.unwrap();
        put(phone, 5, [0; 8], [0; 8], b"\x05Phone").await;
        next(phone).await.unwrap();
        put(phone, 13, [0; 8], host_e, &[fill; 64]).await;
        let Some(Event::Peer {
            kind: 13, from: e, ..
        }) = handle.events.recv().await
        else {
            panic!()
        };
        put(phone, 15, [0; 8], host_e, &[fill; 32]).await;
        let Some(Event::Peer {
            kind: 15,
            from: data,
            ..
        }) = handle.events.recv().await
        else {
            panic!()
        };
        assert_eq!(e, data);
        from.push(e);
    }
    relay.shared.inject(SUB, raw(8, [0; 8], host_e, &[8; 32]));
    assert_eq!(
        tokio::time::timeout(WAIT, handle.events.recv())
            .await
            .unwrap(),
        Some(Event::Lost(from[0]))
    );
    put(&mut removed, 15, [0; 8], host_e, &[1; 32]).await;
    put(&mut removed, 13, [0; 8], host_e, &[1; 64]).await;
    put(&mut kept, 15, [0; 8], host_e, &[2; 32]).await;
    let Some(Event::Peer {
        kind: 15,
        from: data,
        ..
    }) = handle.events.recv().await
    else {
        panic!()
    };
    assert_eq!(data, from[1]);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), handle.events.recv())
            .await
            .is_err()
    );
}

/// Captured log output of every level, for the "nothing in logs" checks.
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The real sign-in code with made-up secrets (design 9, "Bearer lifetime"). The members access token goes only to
/// Members Auth and to the relay's upgrade, which the fixture refuses as a test relay must; that refusal is
/// "reconnecting" and asks Members Auth for a checked renewal. The refresh token, the public client key, the address
/// and the code reach Members Auth alone. No API key, cookie or other credential reaches the relay, and no secret
/// appears in logs, errors or the status line. A logout then ends the link as "signed out", with no further contact.
#[tokio::test]
async fn real_sign_in_sends_each_secret_only_where_it_belongs() {
    use crate::phone::auth::tests::{ADDRESS, CODE, PUBLIC_KEY, REFRESH, ROTATED, signed_in};
    let logs = Logs::default();
    use tracing_subscriber::{layer::SubscriberExt as _, util::SubscriberInitExt as _};
    // A global subscriber also routes the libraries' `log` lines, as in the app.
    let _ = tracing_subscriber::registry().try_init();
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::registry()
            .with(fuigo_telemetry::debug_log::acp_raw_wire_filter())
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer({
                        let logs = logs.clone();
                        move || logs.clone()
                    }),
            ),
    );
    let relay = fixture::start().await;
    let (home, _key) = paired_home();
    let (sessions, auth_seen) = signed_in(home.path()).await;
    let sessions = Arc::new(sessions);
    let mut handle = linked(&relay, sessions.clone(), home.path(), true).await;
    assert!(eventually(WAIT, || relay.shared.upgrades() >= 3 && auth_seen().0 >= 2).await);
    assert!(status_becomes(&mut handle, Status::Reconnecting).await);
    let mut bearers = Vec::new();
    for seen in relay.shared.seen.lock().unwrap().iter() {
        assert_eq!(
            (seen.method.as_str(), seen.target.as_str()),
            ("GET", "/v1/remote/ws")
        );
        for (name, value) in &seen.headers {
            match name.as_str() {
                "authorization" => {
                    let token = value.strip_prefix("Bearer ").unwrap();
                    // An issued members token: header, claims and signature, never a refresh token.
                    assert_eq!(token.split('.').count(), 3);
                    bearers.push(token.to_owned());
                }
                "host" => assert_eq!(value, fixture::HOST),
                "connection" | "upgrade" | "sec-websocket-version" | "sec-websocket-key" => {}
                other => panic!("unexpected upgrade header {other}"),
            }
        }
        let request = format!("{:?}{}", seen.headers, String::from_utf8_lossy(&seen.body));
        for secret in [REFRESH, ROTATED, PUBLIC_KEY, ADDRESS, CODE] {
            assert!(
                !request.contains(secret),
                "a sign-in secret reached the relay"
            );
        }
    }
    assert!(bearers.len() >= 3);
    // Every renewal sent the saved refresh token, to Members Auth only.
    let (renewals, refresh_tokens) = auth_seen();
    assert!(
        renewals >= 2
            && refresh_tokens
                .iter()
                .all(|token| token == REFRESH || token == ROTATED)
    );
    let logout = sessions.logout(false).await;
    // No relay pin in this build: signed out here, the server sign-out unconfirmed and never sent.
    assert_eq!(logout, Ok(crate::phone::auth::Logout::LocalOnly));
    assert!(status_becomes(&mut handle, Status::SignedOut).await);
    let upgrades = relay.shared.upgrades();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        relay.shared.upgrades(),
        upgrades,
        "signed out: no further contact"
    );
    let shown = format!(
        "{logout:?}{}{}",
        handle.status.borrow().message(),
        String::from_utf8_lossy(&logs.0.lock().unwrap())
    );
    for secret in bearers
        .iter()
        .map(String::as_str)
        .chain([REFRESH, ROTATED, PUBLIC_KEY, CODE])
    {
        assert!(
            !shown.contains(secret),
            "a secret appeared in logs, errors or the status line"
        );
    }
}

/// The host's endpoint once the fixture has assigned it.
async fn host_endpoint(relay: &fixture::Relay) -> Endpoint {
    assert!(
        eventually(WAIT, || relay
            .shared
            .endpoints(crate::phone::wire::Role::Host)
            .len()
            == 1)
        .await
    );
    relay.shared.endpoints(crate::phone::wire::Role::Host)[0]
}

fn raw(kind: u8, from: Endpoint, to: Endpoint, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![kind];
    bytes.extend(from);
    bytes.extend(to);
    bytes.extend(payload);
    bytes
}

/// REM/R3 review note 5: `Down` reaches the pager even when its event queue is full as the socket closes.
#[tokio::test]
async fn down_is_delivered_when_the_event_queue_is_full() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let (home, _key) = paired_home();
    let mut handle = linked(&relay, Synthetic::new(), home.path(), true).await;
    let host = host_endpoint(&relay).await;
    assert!(matches!(
        tokio::time::timeout(WAIT, handle.events.recv()).await,
        Ok(Some(Event::Ready(_)))
    ));
    for n in 0..64u8 {
        relay.shared.inject(SUB, raw(9, [0; 8], host, &[n + 1; 8]));
    }
    assert!(eventually(WAIT, || handle.events.len() == 64).await);
    relay.shared.close_all(SUB, 1000);
    tokio::time::sleep(Duration::from_millis(500)).await;
    for _ in 0..64 {
        assert!(matches!(handle.events.recv().await, Some(Event::Lost(_))));
    }
    let next = tokio::time::timeout(WAIT, handle.events.recv()).await;
    assert!(matches!(next, Ok(Some(Event::Down))), "Down was lost");
}

/// REM/R2 review NOTE 1: a relay that closes with 4002 on every connection gets one immediate reconnect, then the
/// usual backoff, never a tight loop of handshakes and store reads.
#[tokio::test]
async fn repeated_4002_closes_back_off() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let (home, _key) = paired_home();
    *relay.shared.close_hosts.lock().unwrap() = Some(4002);
    let access = Synthetic::new();
    let mut handle = linked(&relay, access.clone(), home.path(), true).await;
    assert!(eventually(WAIT, || relay.shared.upgrades() >= 2).await);
    let start = relay.shared.upgrades();
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    // Test backoff is 20-200 ms: at most about a dozen attempts a second, against hundreds without it.
    let looped = relay.shared.upgrades() - start;
    assert!(looped <= 20, "{looped} reconnects in one second");
    // The account is still served once the relay stops closing.
    *relay.shared.close_hosts.lock().unwrap() = None;
    assert!(status_becomes(&mut handle, Status::Ready).await);
    assert_eq!(access.forced(), 0, "4002 is never a sign-out");
}

/// REM/R2 review NOTE 2: a logout in any process ends an open, ready link at the next ping, with no further contact.
#[tokio::test]
async fn a_local_logout_ends_an_open_link() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let (home, _key) = paired_home();
    let access = Synthetic::new();
    let mut handle = linked(&relay, access.clone(), home.path(), true).await;
    assert!(status_becomes(&mut handle, Status::Ready).await);
    access
        .signed_out
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(status_becomes(&mut handle, Status::SignedOut).await);
    assert!(
        eventually(WAIT, || relay
            .shared
            .endpoints(crate::phone::wire::Role::Host)
            .is_empty())
        .await
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(relay.shared.upgrades(), 1);
}

/// The product's answer to the same question reads the saved login, which a logout clears.
#[tokio::test]
async fn sessions_report_a_logout_to_the_link() {
    let home = tempfile::tempdir().unwrap();
    let (sessions, _) = crate::phone::auth::tests::signed_in(home.path()).await;
    let session = sessions.state().unwrap();
    assert!(Access::signed_in(&sessions, &session));
    sessions.logout(false).await.unwrap();
    assert!(!Access::signed_in(&sessions, &session));
}

/// REM/R2 review point 3: a build without Members Auth shows remote as off, never "Signed out", and contacts nothing.
#[tokio::test]
async fn a_build_without_members_auth_shows_off_not_signed_out() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let (home, _key) = paired_home();
    let sessions = Arc::new(crate::phone::auth::Sessions::without_members(home.path()));
    let mut handle = linked(&relay, sessions, home.path(), true).await;
    let end = tokio::time::timeout(WAIT, async {
        loop {
            let alive = handle.status.changed().await.is_ok();
            let now = *handle.status.borrow_and_update();
            if now != Status::Connecting || !alive {
                return now;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(end, Status::Off);
    assert_eq!(relay.shared.upgrades(), 0);
}

/// REM/R2 review NOTE 3: no message near the platform's 64 MiB default is buffered, and the block list is bounded.
#[tokio::test]
async fn messages_and_the_block_list_are_bounded() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let (socket, _xpeer) = connect(&Destination::fixture(WSS, relay.dial()), SECRET)
        .await
        .unwrap();
    assert_eq!(socket.get_config().max_message_size, Some(MAX_MESSAGE));
    assert_eq!(socket.get_config().max_frame_size, Some(MAX_MESSAGE));
    const { assert!(MAX_MESSAGE >= 17 + crate::phone::frame::MAX_CIPHERTEXT) };
    drop(socket);
    let (home, _key) = paired_home();
    let mut handle = linked(&relay, Synthetic::new(), home.path(), true).await;
    assert!(status_becomes(&mut handle, Status::Ready).await);
    let host = host_endpoint(&relay).await;
    let before = relay.shared.upgrades();
    for n in 0..=MAX_BLOCKED as u16 {
        let mut removed = [0u8; 32];
        removed[..2].copy_from_slice(&n.to_be_bytes());
        relay.shared.inject(SUB, raw(8, [0; 8], host, &removed));
    }
    // The 257th removal closes the link; it reconnects and reads the relay's real state.
    assert!(eventually(WAIT, || relay.shared.upgrades() > before).await);
}

/// REM/R2 review NOTE 4: a wait inside the loop longer than the ping interval is not a dead relay.
#[tokio::test]
async fn a_long_wait_inside_the_loop_keeps_a_healthy_link() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let (home, _key) = paired_home();
    let access = Synthetic::new();
    // Rotation is due one to two seconds after the start; that access waits over three ping intervals (300 ms here).
    *access.expiry.lock().unwrap() = now_ms() / 1000 + 62;
    let mut handle = linked(&relay, access.clone(), home.path(), true).await;
    assert!(status_becomes(&mut handle, Status::Ready).await);
    *access.stall.lock().unwrap() = Some(Duration::from_millis(1_000));
    assert!(eventually(WAIT, || access.stall.lock().unwrap().is_none()).await);
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    assert_eq!(relay.shared.upgrades(), 1, "the stall ended a healthy link");
    assert_eq!(*handle.status.borrow(), Status::Ready);
}

/// A hostile relay: a frame addressed to another endpoint closes the link; nothing reaches the endpoint.
#[tokio::test]
async fn a_frame_for_another_endpoint_closes_the_link() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let (home, _key) = paired_home();
    let mut handle = linked(&relay, Synthetic::new(), home.path(), true).await;
    assert!(status_becomes(&mut handle, Status::Ready).await);
    assert!(matches!(handle.events.recv().await, Some(Event::Ready(_))));
    let host = host_endpoint(&relay).await;
    let mut other = host;
    other[0] ^= 1;
    relay.shared.inject(SUB, raw(12, [3; 8], other, &[1; 24]));
    assert!(eventually(WAIT, || relay.shared.upgrades() == 2).await);
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(300), handle.events.recv()).await
    {
        assert!(
            !matches!(event, Event::Peer { .. }),
            "a misaddressed frame was delivered"
        );
    }
}

/// A hostile relay: peer frames before HOST_READY are dropped, and only the same frame after it is delivered.
#[tokio::test]
async fn peer_frames_before_ready_are_dropped() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    relay
        .shared
        .hold_ready
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (home, _key) = paired_home();
    let mut handle = linked(&relay, Synthetic::new(), home.path(), true).await;
    let host = host_endpoint(&relay).await;
    // The acknowledgement went out; HOST_READY is withheld.
    assert!(
        eventually(WAIT, || relay
            .shared
            .from_hosts
            .lock()
            .unwrap()
            .iter()
            .any(|f| f[0] == 3))
        .await
    );
    for kind in [10u8, 12, 13, 15] {
        let size = match kind {
            10 => 16 + 96,
            13 => 16 + 32 + 48,
            _ => 24,
        };
        relay
            .shared
            .inject(SUB, raw(kind, [3; 8], host, &vec![1; size]));
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(400), handle.events.recv())
            .await
            .is_err(),
        "a peer frame arrived before ready"
    );
    assert_eq!(*handle.status.borrow(), Status::Connecting);
    relay.shared.inject(
        SUB,
        raw(4, [0; 8], host, &relay.shared.counter(SUB).to_be_bytes()),
    );
    assert!(status_becomes(&mut handle, Status::Ready).await);
    assert!(matches!(handle.events.recv().await, Some(Event::Ready(_))));
    relay.shared.inject(SUB, raw(12, [3; 8], host, &[1; 24]));
    assert!(matches!(
        tokio::time::timeout(WAIT, handle.events.recv()).await,
        Ok(Some(Event::Peer { kind: 12, .. }))
    ));
    assert_eq!(relay.shared.upgrades(), 1);
}

// --- Machines (W-XPEER §§2.3, 3.1): the second barrier, presence, loss and the per-message checks. ---

use crate::phone::devices::{PeerCounters, PeerRow, PeerStore};
use crate::phone::keys::PeerKey;
use crate::phone::link::{MachineEvent, MachineSeen};

/// What a phone-only host sends with its machine switch as given, with or without the relay's header.
async fn host_frames(home: &Path, xpeer: bool, machines: Option<bool>) -> Vec<Vec<u8>> {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    relay
        .shared
        .no_xpeer
        .store(!xpeer, std::sync::atomic::Ordering::SeqCst);
    let mut link = Link::new(Synthetic::new(), home, "Desk")
        .with_destination(Destination::fixture(WSS, relay.dial()), true);
    if let Some(on) = machines {
        link = link.with_machines(Arc::new(move || on));
    }
    let mut handle = link.spawn();
    assert!(status_becomes(&mut handle, Status::Ready).await);
    // A few pings: every chance to send what it would.
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    drop(handle);
    relay.shared.from_hosts.lock().unwrap().clone()
}

/// Machines off (the production switch) or on without a grant or pairing: the host's frames are byte for byte the
/// same with and without `Fuigo-XPeer: 1`, and none is of a machine kind.
#[tokio::test]
async fn a_phone_only_host_sends_the_same_bytes_whatever_the_relay_advertises() {
    let (home, _key) = paired_home();
    let plain = host_frames(home.path(), false, None).await;
    assert!(!plain.is_empty());
    for (xpeer, machines) in [(true, None), (true, Some(false)), (true, Some(true))] {
        let frames = host_frames(home.path(), xpeer, machines).await;
        assert_eq!(frames, plain, "header {xpeer}, switch {machines:?}");
        assert!(frames.iter().all(|frame| frame[0] < 17));
    }
}

/// The next machine event, skipping phone events.
async fn machine_event(handle: &mut Handle) -> MachineEvent {
    loop {
        match tokio::time::timeout(WAIT, handle.events.recv()).await {
            Ok(Some(Event::Machine(event))) => return event,
            Ok(Some(_)) => {}
            other => panic!("no machine event: {other:?}"),
        }
    }
}

/// The next machine frame, skipping presence and phone events.
async fn machine_frame(handle: &mut Handle) -> (u8, Endpoint, Vec<u8>) {
    loop {
        match machine_event(handle).await {
            MachineEvent::Frame {
                kind,
                from,
                payload,
            } => return (kind, from, payload),
            MachineEvent::Presence(_) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// The next machine event past presence must be the end of one sender's tunnel: its endpoint.
async fn refused(handle: &mut Handle) -> Endpoint {
    loop {
        match machine_event(handle).await {
            MachineEvent::Presence(_) => {}
            MachineEvent::Refused(from) => return from,
            other => panic!("expected a refused frame to end its tunnel, got {other:?}"),
        }
    }
}

struct Machine {
    handle: Handle,
    me: Endpoint,
    machine_id: [u8; 16],
    switch: Arc<std::sync::atomic::AtomicBool>,
    pairing: Arc<std::sync::atomic::AtomicBool>,
    _home: tempfile::TempDir,
}

/// A host with a phone and its machine switch and pairing flag on, through both barriers.
async fn machine(relay: &fixture::Relay, grant_for: Option<[u8; 16]>) -> Machine {
    let (home, key) = paired_home();
    machine_in(relay, home, key, grant_for, true).await
}

/// A host in `home` with its machine switch on and the pairing flag as given, through both barriers.
async fn machine_in(
    relay: &fixture::Relay,
    home: tempfile::TempDir,
    key: StaticKey,
    grant_for: Option<[u8; 16]>,
    pairing: bool,
) -> Machine {
    if let Some(machine_id) = grant_for {
        let mut counters = PeerCounters::default();
        assert_eq!(
            counters.observe(SUB, fixture::PEER_COUNTER),
            CounterObservation::Increased
        );
        PeerStore::new(home.path())
            .pair_confirmed(
                PeerRow {
                    machine_id,
                    peer_static_public: PeerKey::from_bytes([9; 32]).public(),
                    pair_ref: [1; 16],
                    label: "Desk".to_owned(),
                    peer_pairing_counter: fixture::PEER_COUNTER,
                    paired_unix: 1,
                    last_seen_unix: 1,
                    deliver_without_asking: false,
                    confirmation: String::new(),
                },
                SUB,
                &PeerKey::from_bytes([3; 32]),
                &counters,
                &key,
            )
            .unwrap();
    }
    let switch = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let pairing = Arc::new(std::sync::atomic::AtomicBool::new(pairing));
    let on = switch.clone();
    let mut handle = Link::new(Synthetic::new(), home.path(), "Desk")
        .with_destination(Destination::fixture(WSS, relay.dial()), true)
        .with_machines(Arc::new(move || {
            on.load(std::sync::atomic::Ordering::SeqCst)
        }))
        .with_machine_pairing(pairing.clone())
        .spawn();
    let me = match tokio::time::timeout(WAIT, handle.events.recv()).await {
        Ok(Some(Event::Ready(me))) => me,
        other => panic!("not ready: {other:?}"),
    };
    if !relay
        .shared
        .hold_peer_ready
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        assert_eq!(machine_event(&mut handle).await, MachineEvent::Ready(me));
    }
    Machine {
        handle,
        me,
        machine_id: key_id(&key.public()),
        switch,
        pairing,
        _home: home,
    }
}

/// REVIEW-2 item 1: a host with a machine grant and no phone stays up through HOST_STATE (kind 1) and both barriers;
/// it is never sent to "Pair again".
#[tokio::test]
async fn a_host_with_machines_and_no_phone_is_not_sent_to_pair_again() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let home = tempfile::tempdir().unwrap();
    let key = StaticKey::load_or_create(home.path()).unwrap();
    let only = machine_in(&relay, home, key, Some([0x42; 16]), false).await;
    assert_eq!(*only.handle.status.borrow(), Status::Ready);
    assert_eq!(relay.shared.machine_ready(SUB), [only.me]);
    // A later HOST_STATE (the next connection's first frame) keeps it up too.
    relay.shared.close_all(SUB, 4000);
    assert!(
        eventually(WAIT, || relay.shared.upgrades() >= 2
            && relay.shared.machine_ready(SUB).len() == 1)
        .await
    );
    assert_ne!(*only.handle.status.borrow(), Status::PairAgain);
}

/// REVIEW-2 item 2: a machine frame the relay forwards never vanishes. Refused after a revoke (before any ping
/// re-reads the grants), it ends its sender's tunnel at once; after a phone counter change (kind 1) the peer role
/// keeps running, so it is delivered.
#[tokio::test]
async fn machine_frames_are_never_dropped_silently() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let mut a = machine(&relay, Some([0x42; 16])).await;
    let mut b = machine(&relay, Some([0x43; 16])).await;
    // B's only grant is revoked; its pairing flag keeps the role joined. A's next 28 ends A's tunnel at B.
    PeerStore::new(b._home.path()).revoke([1; 16]).unwrap();
    send(&a, 28, &b, &[1; 24]).await;
    assert_eq!(refused(&mut b.handle).await, a.me);
    // Unpair all phones reaches A only (a new counter, no 4 for it): A's phone barrier is down, its machines keep the
    // link up, and B's frame still arrives.
    let mut state = 2u64.to_be_bytes().to_vec();
    state.extend(0u16.to_be_bytes());
    relay.shared.inject_to(a.me, raw(1, [0; 8], a.me, &state));
    assert!(
        eventually(WAIT, || relay
            .shared
            .from_hosts
            .lock()
            .unwrap()
            .iter()
            .any(|f| f[0] == 3 && f[17..] == 2u64.to_be_bytes()))
        .await
    );
    send(&b, 28, &a, &[2; 24]).await;
    assert_eq!(machine_frame(&mut a.handle).await, (28, b.me, vec![2; 24]));
}

async fn send(from: &Machine, kind: u8, to: &Machine, payload: &[u8]) {
    from.handle
        .send
        .send(Outgoing {
            kind,
            to: to.me,
            payload: payload.to_vec(),
        })
        .await
        .unwrap();
}

/// Two machines of one account: both barriers, presence with both, pairing frames only while pairing, tunnel frames
/// only with a grant, each checked per message; the switch turned off drops the next frame and ends the role, and
/// the other side hears the loss.
#[tokio::test]
async fn two_machines_pass_both_barriers_and_only_allowed_frames() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let mut a = machine(&relay, None).await;
    // B holds a machine grant (the link only asks that one qualifies; the tunnel layer checks whose it is).
    let mut b = machine(&relay, Some([0x42; 16])).await;
    assert_eq!(relay.shared.machine_ready(SUB).len(), 2);
    let both = loop {
        if let MachineEvent::Presence(rows) = machine_event(&mut a.handle).await
            && rows.len() == 2
        {
            break rows;
        }
    };
    let mut endpoints: Vec<_> = both.iter().map(|row: &MachineSeen| row.endpoint).collect();
    endpoints.sort();
    let mut expected = vec![a.me, b.me];
    expected.sort();
    assert_eq!(endpoints, expected, "presence lists both, self included");
    assert!(both.iter().any(|row| row.machine_id == a.machine_id));

    // Pairing data while pairing passes; tunnel data needs a grant: A has none, B has one.
    send(&a, 25, &b, &[3; 24]).await;
    assert_eq!(machine_frame(&mut b.handle).await, (25, a.me, vec![3; 24]));
    send(&b, 28, &a, &[4; 24]).await;
    send(&b, 25, &a, &[5; 24]).await;
    assert_eq!(
        refused(&mut a.handle).await,
        b.me,
        "28 without a grant is not delivered and ends B's tunnel at A"
    );
    assert_eq!(machine_frame(&mut a.handle).await, (25, b.me, vec![5; 24]));
    send(&a, 28, &b, &[6; 24]).await;
    assert_eq!(machine_frame(&mut b.handle).await, (28, a.me, vec![6; 24]));
    // The pairing ended at B: the next pairing frame is refused there, per message (B stays joined by its grant).
    b.pairing.store(false, std::sync::atomic::Ordering::SeqCst);
    send(&a, 25, &b, &[7; 24]).await;
    send(&a, 28, &b, &[8; 24]).await;
    assert_eq!(refused(&mut b.handle).await, a.me);
    assert_eq!(machine_frame(&mut b.handle).await, (28, a.me, vec![8; 24]));
    // B's switch goes off: nothing more is delivered there, its role ends, A hears the loss.
    b.switch.store(false, std::sync::atomic::Ordering::SeqCst);
    send(&a, 28, &b, &[9; 24]).await;
    loop {
        match machine_event(&mut b.handle).await {
            MachineEvent::Presence(_) => {}
            // The frame refused before the withdrawal, if it got there first.
            MachineEvent::Refused(from) => assert_eq!(from, a.me),
            event => {
                assert_eq!(event, MachineEvent::Down(Some(0)));
                break;
            }
        }
    }
    let lost = loop {
        if let MachineEvent::Lost(gone) = machine_event(&mut a.handle).await {
            break gone;
        }
    };
    assert_eq!(lost, b.me);
}

/// The kinds of the frames hosts sent the relay from index `from` on.
fn host_kinds_since(relay: &fixture::Relay, from: usize) -> Vec<u8> {
    relay.shared.from_hosts.lock().unwrap()[from..]
        .iter()
        .map(|frame| frame[0])
        .collect()
}

/// The 19s hosts sent, as K values.
fn acks(relay: &fixture::Relay) -> Vec<u64> {
    relay
        .shared
        .from_hosts
        .lock()
        .unwrap()
        .iter()
        .filter(|frame| frame[0] == 19)
        .map(|frame| u64::from_be_bytes(frame[17..].try_into().unwrap()))
        .collect()
}

/// For X1 9 (C1): the hub re-sends 18 with the current K on a wake to a host still joined, which may already have
/// acknowledged it. The host acknowledges an 18 equal to its mark again, every time, and becomes ready on the 20.
#[tokio::test]
async fn an_18_equal_to_the_saved_k_is_acknowledged_again() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    relay
        .shared
        .hold_peer_ready
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let mut a = machine(&relay, Some([0x42; 16])).await;
    let k = fixture::PEER_COUNTER;
    assert!(eventually(WAIT, || acks(&relay) == [k]).await);
    relay.shared.replay_peer_counter(SUB);
    assert!(
        eventually(WAIT, || acks(&relay) == [k, k]).await,
        "{:?}",
        acks(&relay)
    );
    relay
        .shared
        .hold_peer_ready
        .store(false, std::sync::atomic::Ordering::SeqCst);
    relay.shared.replay_peer_counter(SUB);
    assert_eq!(
        machine_event(&mut a.handle).await,
        MachineEvent::Ready(a.me)
    );
    assert_eq!(acks(&relay), [k, k, k]);
    assert_eq!(relay.shared.machine_ready(SUB), [a.me]);
}

/// Required cross-lane acceptance (MWEXT §5): `a machine-enabled host across new, base and new relay sends machine
/// kinds only while advertised`. The header is per connection; an identical repeated 21 starts no work.
#[tokio::test]
async fn a_machine_enabled_host_across_new_base_and_new_relay_sends_machine_kinds_only_while_advertised()
 {
    use std::sync::atomic::Ordering::SeqCst;
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let mut a = machine(&relay, Some([0x42; 16])).await;
    assert!(matches!(
        machine_event(&mut a.handle).await,
        MachineEvent::Presence(_)
    ));
    // The same 21 again (a wake): nothing is handed on; the next event is the loss behind it.
    relay.shared.machine_presence(SUB);
    relay
        .shared
        .inject_to(a.me, raw(22, [0; 8], a.me, &[0x55; 8]));
    assert_eq!(
        machine_event(&mut a.handle).await,
        MachineEvent::Lost([0x55; 8])
    );
    assert!(host_kinds_since(&relay, 0).contains(&17));

    // Base relay: no header on the next connection, so no 17 to 28 on it.
    relay.shared.no_xpeer.store(true, SeqCst);
    let mark = relay.shared.from_hosts.lock().unwrap().len();
    relay.shared.close_all(SUB, 4000);
    assert!(
        eventually(WAIT, || relay.shared.upgrades() >= 2
            && host_kinds_since(&relay, mark).contains(&3))
        .await
    );
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    let base = host_kinds_since(&relay, mark);
    assert!(base.iter().all(|kind| *kind < 17), "{base:?}");
    assert!(relay.shared.machine_ready(SUB).is_empty());

    // New relay again: the host opts in afresh and becomes machine-ready.
    relay.shared.no_xpeer.store(false, SeqCst);
    let mark = relay.shared.from_hosts.lock().unwrap().len();
    relay.shared.close_all(SUB, 4000);
    assert!(eventually(WAIT, || relay.shared.machine_ready(SUB).len() == 1).await);
    let new = host_kinds_since(&relay, mark);
    assert!(new.contains(&17) && new.contains(&19), "{new:?}");
    loop {
        if let MachineEvent::Ready(me) = machine_event(&mut a.handle).await {
            assert_eq!(relay.shared.machine_ready(SUB), [me]);
            break;
        }
    }
}

/// Required cross-lane acceptance (MWEXT §5): `a lower 18 is not acknowledged and no machine frame is sent`.
#[tokio::test]
async fn a_lower_18_is_not_acknowledged_and_no_machine_frame_is_sent() {
    let relay = fixture::start().await;
    relay.shared.admit(SECRET, identity());
    let mut a = machine(&relay, Some([0x42; 16])).await;
    let b = machine(&relay, Some([0x43; 16])).await;
    let k = fixture::PEER_COUNTER;
    let mark = relay.shared.from_hosts.lock().unwrap().len();
    relay
        .shared
        .inject_to(a.me, raw(18, [0; 8], a.me, &(k - 1).to_be_bytes()));
    loop {
        match machine_event(&mut a.handle).await {
            MachineEvent::Presence(_) => {}
            event => {
                assert_eq!(event, MachineEvent::Down(None));
                break;
            }
        }
    }
    send(&a, 28, &b, &[1; 24]).await;
    send(&a, 25, &b, &[2; 24]).await;
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    let after = host_kinds_since(&relay, mark);
    assert!(after.iter().all(|kind| *kind < 17), "{after:?}");
    assert!(!acks(&relay).contains(&(k - 1)));
}

#[path = "xpeer.rs"]
mod xpeer;

/// Review N4: the machine switch (config files on disk) is reread at most once per pin reread, not on every pass of
/// the link loop.
#[test]
fn the_machine_switch_is_reread_at_most_once_per_pin_reread() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    static READS: AtomicUsize = AtomicUsize::new(0);
    fn read() -> bool {
        READS.fetch_add(1, SeqCst);
        true
    }
    let switch = super::reread_every(super::PIN_REREAD, read);
    for _ in 0..100 {
        assert!(switch());
    }
    assert_eq!(READS.load(SeqCst), 1);
    let zero = super::reread_every(Duration::ZERO, read);
    assert!(zero() && zero());
    assert_eq!(READS.load(SeqCst), 3, "rereads once the period has passed");
}
