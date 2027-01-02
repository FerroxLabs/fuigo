#![cfg(unix)]
#![allow(clippy::disallowed_methods, reason = "test-owned fixture directory")]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use agent_client_protocol as acp;
use fuigo_mcp::servers::{DeferredStartCheck, McpState, ShareLaunch};
use fuigo_mcp::share_pool::{Lease, Reservation, ShareHost, SharePool};
use fuigo_mcp::share_types::{
    KeyInput, SessionIncarnation, ShareAccount, ShareError, ShareKey, ShareSandbox, ShareStatus,
    SourceRevision,
};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::sync::{Barrier, mpsc};
use tokio::time::{Instant, timeout};

const NAME: &str = "pool-fixture";
const WAIT: Duration = Duration::from_secs(10);
static CREDENTIAL: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    dir: tempfile::TempDir,
    revision: AtomicU64,
}

fn synthetic_key(salt: &[u8; 32], input: &KeyInput<'_>) -> ShareKey {
    let mut hash = Sha256::new();
    hash.update(salt);
    hash.update(input.named_definition_digest);
    hash.update(input.account.id.as_bytes());
    hash.update(input.account.endpoint.as_bytes());
    hash.update(input.account.tenant.as_deref().unwrap_or_default());
    hash.update(input.cwd.as_os_str().as_encoded_bytes());
    hash.update(input.sandbox.profile.as_bytes());
    for path in input
        .sandbox
        .read_roots
        .iter()
        .chain(&input.sandbox.write_roots)
    {
        hash.update(path.as_os_str().as_encoded_bytes());
    }
    for limit in &input.sandbox.network_limits {
        hash.update(limit);
    }
    let mut env = input.env.to_vec();
    env.sort();
    for (name, value) in env {
        hash.update(name.as_encoded_bytes());
        hash.update(value.as_encoded_bytes());
    }
    for value in input.argv {
        hash.update(value.as_encoded_bytes().len().to_le_bytes());
        hash.update(value.as_encoded_bytes());
    }
    ShareKey::from_synthetic_digest(hash.finalize().into())
}

impl Fixture {
    fn new() -> Arc<Self> {
        let dir = tempfile::tempdir().expect("fixture directory");
        std::fs::write(
            dir.path().join("server.py"),
            include_str!("fixtures/share_stdio.py"),
        )
        .expect("fixture script");
        Arc::new(Self {
            dir,
            revision: AtomicU64::new(1),
        })
    }

    fn server(&self) -> acp::McpServerStdio {
        acp::McpServerStdio::new(NAME, PathBuf::from("/usr/bin/python3")).args(vec![
            "-I".into(),
            "-S".into(),
            self.dir.path().join("server.py").to_string_lossy().into(),
            self.dir.path().to_string_lossy().into(),
            self.revision.load(Ordering::SeqCst).to_string(),
        ])
    }

    fn launch(&self, check: DeferredStartCheck) -> ShareLaunch {
        let mut server = self.server();
        if CREDENTIAL.load(Ordering::SeqCst) != 0 {
            server.args.pop();
            server.args.push("${FUIGO_API_KEY}".into());
            server
                .env
                .push(acp::EnvVariable::new("FIXTURE_REF", "${FUIGO_API_KEY}"));
        }
        ShareLaunch {
            server,
            named_definition_digest: NAME.into(),
            source: NAME.into(),
            revision: SourceRevision(self.revision.load(Ordering::SeqCst)),
            trusted_cwd: std::env::current_dir().expect("cwd"),
            account: Some(ShareAccount {
                id: "synthetic-account".into(),
                endpoint: "synthetic-endpoint".into(),
                tenant: None,
            }),
            sandbox: ShareSandbox {
                profile: "off".into(),
                read_roots: vec![],
                write_roots: vec![],
                network_limits: vec![],
            },
            environment_stable: true,
            wire_diagnostics: false,
            startup: WAIT,
            client: Default::default(),
            start_check: check,
        }
    }

    fn hold(&self, phase: &str) -> PathBuf {
        let path = self.dir.path().join(format!("hold-{phase}"));
        std::fs::write(&path, []).expect("hold barrier");
        path
    }

    fn count(&self, field: &str, value: &str) -> usize {
        std::fs::read_to_string(self.dir.path().join("trace.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|row| row[field] == value)
            .count()
    }

    async fn saw(&self, field: &str, value: &str, count: usize) {
        timeout(WAIT, async {
            while self.count(field, value) < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("fixture did not reach barrier");
    }

    fn endpoint(&self) -> mpsc::Sender<()> {
        let (tx, mut rx) = mpsc::channel(1);
        tokio::spawn(async move {
            rx.recv().await;
        });
        tx
    }

    async fn prepare(&self, pool: &SharePool) -> fuigo_mcp::share_types::Prepared {
        pool.prepare_with(self.launch(Arc::new(|_| None)), synthetic_key)
            .await
            .expect("prepare")
    }

    async fn reserve(self: &Arc<Self>, pool: &SharePool, id: u64, budget: Duration) -> Reservation {
        pool.attach(
            self.prepare(pool).await,
            SessionIncarnation(id),
            self.endpoint(),
            budget,
            true,
        )
        .await
        .expect("reserve")
    }
}

async fn publish(reservation: Reservation) -> Lease {
    let view = reservation.ready().await.expect("ready");
    reservation.publish(&view).expect("publish")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn equal_attaches_from_two_runtimes_share_one_owner() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let fixture = Fixture::new();
    let hold = fixture.hold("initialize");
    let barrier = Arc::new(Barrier::new(33));

    let side = |fixture: Arc<Fixture>, pool: SharePool, barrier: Arc<Barrier>, base: u64| async move {
        futures::future::join_all((base..base + 16).map(|id| {
            let fixture = fixture.clone();
            let pool = pool.clone();
            let barrier = barrier.clone();
            async move {
                barrier.wait().await;
                publish(fixture.reserve(&pool, id, WAIT).await).await
            }
        }))
        .await
    };

    let (tx, rx) = tokio::sync::oneshot::channel();
    let other = side(fixture.clone(), pool.clone(), barrier.clone(), 17);
    let thread = std::thread::spawn(|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("session runtime");
        let clients = runtime
            .block_on(other)
            .into_iter()
            .map(|lease| lease.current().expect("view").change.generation)
            .collect::<Vec<_>>();
        drop(runtime);
        let _ = tx.send(clients);
    });
    let local = tokio::spawn(side(fixture.clone(), pool.clone(), barrier.clone(), 1));
    barrier.wait().await;
    fixture.saw("method", "initialize", 1).await;
    std::fs::remove_file(hold).expect("release initialization");

    let leases = local.await.expect("local attaches");
    let other_clients = rx.await.expect("other attaches");
    thread.join().expect("session runtime exited");
    let lease = leases.first().expect("lease");
    let client = lease.current().expect("view").change.generation;
    assert!(
        leases
            .iter()
            .all(|lease| lease.current().expect("view").change.generation == client)
    );
    assert!(other_clients.iter().all(|other| *other == client));
    assert_eq!(fixture.count("event", "start"), 1);
    assert_eq!(fixture.count("method", "initialize"), 1);
    lease
        .call_tool("echo", serde_json::json!({}), Instant::now() + WAIT)
        .await
        .expect("call after first runtime exit");
    host.close()
        .await
        .expect("confirmed reap with stale leases");
    assert!(
        lease
            .call_tool("echo", serde_json::json!({}), Instant::now() + WAIT)
            .await
            .is_err()
    );
    assert_eq!(fixture.count("event", "effect"), 1);
    assert_eq!(fixture.count("event", "eof"), 1);
}

#[tokio::test]
async fn timed_out_winner_and_abandoned_waiters_do_not_strand_the_owner() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let fixture = Fixture::new();
    let _hold = fixture.hold("initialize");
    let first = fixture.reserve(&pool, 1, Duration::from_millis(500)).await;
    let second = fixture.reserve(&pool, 2, WAIT).await;
    fixture.saw("method", "initialize", 1).await;
    assert!(matches!(first.ready().await, Err(ShareError::Timeout)));
    drop(second);
    host.close().await.expect("abandoned handshake was reaped");
    assert_eq!(fixture.count("event", "start"), 1);
}

#[tokio::test]
async fn clear_replace_and_drop_release_only_the_local_membership() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let fixture = Fixture::new();
    let b = publish(fixture.reserve(&pool, 2, WAIT).await).await;
    let stale = b.current().expect("B active").change.generation;

    for action in 0..4 {
        let reservation = fixture.reserve(&pool, 1, WAIT).await;
        let view = reservation.ready().await.expect("A ready");
        let mut a = McpState::new(vec![acp::McpServer::Stdio(fixture.server())]);
        a.publish_shared(
            a.server_id(NAME).expect("configured"),
            NAME.to_owned(),
            reservation,
            &view,
            Arc::new(|_| None),
        )
        .expect("publish A");
        assert!(a.get_client(NAME).is_none());
        assert!(!a.shared_clients.contains_key(NAME));
        assert!(!a.owned_clients.contains_key(NAME));
        let call = a
            .shared_lease(NAME)
            .expect("lease")
            .begin_call(&view, Instant::now() + WAIT)
            .expect("admit A");
        match action {
            0 => {
                a.update_configs_diff(Vec::new()).expect("removed A");
            }
            1 => {
                let edited = fixture.server().args(vec!["edited".into()]);
                a.update_configs_diff(vec![acp::McpServer::Stdio(edited)])
                    .expect("replaced A's config");
            }
            2 => a.clear_shared(),
            _ => (),
        }
        drop(a);
        assert!(!call.is_live());
        drop(call);
        assert_eq!(stale, b.current().expect("B survives").change.generation);
        b.call_tool("echo", serde_json::json!({}), Instant::now() + WAIT)
            .await
            .expect("B stays callable");
    }
    assert_eq!(fixture.count("event", "start"), 1);
    assert_eq!(fixture.count("event", "effect"), 4);
    b.release();
    host.close().await.expect("last release reaped");
    assert_eq!(fixture.count("event", "eof"), 1);
}

#[tokio::test]
async fn rotation_drains_two_members_and_requires_each_sessions_own_fresh_consent() {
    if std::env::var_os("SHARE_ROTATION_TEST").is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "rotation_drains_two_members_and_requires_each_sessions_own_fresh_consent",
            ])
            .env("SHARE_ROTATION_TEST", "1")
            .env_remove(fuigo_config::FIRST_PARTY_KEY_ENV_VAR)
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    fuigo_config::install_credential_env_resolver(|_| {
        Some(format!(
            "synthetic-{}-$PATH",
            CREDENTIAL.load(Ordering::SeqCst)
        ))
    });
    CREDENTIAL.store(1, Ordering::SeqCst);
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let fixture = Fixture::new();
    let a = publish(fixture.reserve(&pool, 1, WAIT).await).await;
    let b = publish(fixture.reserve(&pool, 2, WAIT).await).await;
    let original = a.current().unwrap();
    let stale = fixture.prepare(&pool).await;
    CREDENTIAL.store(2, Ordering::SeqCst);
    assert!(matches!(
        pool.attach(stale, SessionIncarnation(1), fixture.endpoint(), WAIT, true)
            .await,
        Err(ShareError::Stale)
    ));
    let stale = fixture.prepare(&pool).await;
    assert!(matches!(
        pool.attach(stale, SessionIncarnation(1), fixture.endpoint(), WAIT, true)
            .await,
        Err(ShareError::Stale)
    ));
    let stale = fixture.prepare(&pool).await;
    let call = a.begin_call(&original, Instant::now() + WAIT).unwrap();
    let other = b.begin_call(&original, Instant::now() + WAIT).unwrap();
    let mut changes = a.changes();
    fixture.revision.store(2, Ordering::SeqCst);
    let next = tokio::spawn({
        let fixture = fixture.clone();
        let pool = pool.clone();
        async move { publish(fixture.reserve(&pool, 2, WAIT).await).await }
    });
    timeout(
        WAIT,
        changes.wait_for(|c| c.status == ShareStatus::Draining),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(a.current().is_err() && b.current().is_err());
    assert!(call.is_live() && other.is_live());
    drop(call);
    assert_eq!(fixture.count("event", "start"), 1);
    drop(other);
    let fresh = next.await.unwrap();
    assert_ne!(
        original.change.generation,
        fresh.current().unwrap().change.generation
    );
    assert!(matches!(
        pool.attach(stale, SessionIncarnation(1), fixture.endpoint(), WAIT, true)
            .await,
        Err(ShareError::Stale)
    ));
    let trace = std::fs::read_to_string(fixture.dir.path().join("trace.jsonl")).unwrap();
    let starts = trace
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["event"] == "start");
    let name = "FIXTURE_REF"
        .bytes()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    for (index, row) in starts.enumerate() {
        let digest =
            fuigo_mcp::tool_cache::sha256_hex(format!("synthetic-{}-$PATH", index + 1).as_bytes());
        assert!(row["argv"].as_array().unwrap().last().unwrap() == &digest);
        assert!(row["env"][&name] == digest);
    }
    let denied = pool
        .prepare_with(
            fixture.launch(Arc::new(|_| Some("refused".into()))),
            synthetic_key,
        )
        .await
        .unwrap();
    assert!(matches!(
        pool.attach(
            denied,
            SessionIncarnation(1),
            fixture.endpoint(),
            WAIT,
            true
        )
        .await,
        Err(ShareError::Stale)
    ));
    assert!(
        a.call_tool("echo", serde_json::json!({}), Instant::now() + WAIT)
            .await
            .is_err()
    );
    fresh
        .call_tool("echo", serde_json::json!({}), Instant::now() + WAIT)
        .await
        .unwrap();
    assert_eq!(fixture.count("event", "effect"), 1);
    assert_eq!(fixture.count("event", "start"), 2);
    assert_eq!(fixture.count("event", "eof"), 1);
    host.close().await.unwrap();
}

#[tokio::test]
async fn shutdown_wakes_waiters_even_when_a_session_stops_answering() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let fixture = Fixture::new();
    let a = publish(fixture.reserve(&pool, 1, WAIT).await).await;
    fixture.revision.store(2, Ordering::SeqCst);
    let prepared = pool
        .prepare_with(fixture.launch(Arc::new(|_| None)), synthetic_key)
        .await
        .expect("prepare");
    let (tx, _stuck) = mpsc::channel(1);
    let call = a
        .begin_call(&a.current().unwrap(), Instant::now() + WAIT)
        .unwrap();
    let mut changes = a.changes();
    let waiting = tokio::spawn(async move {
        pool.attach(prepared, SessionIncarnation(2), tx, WAIT, true)
            .await
    });
    timeout(
        WAIT,
        changes.wait_for(|c| c.status == ShareStatus::Draining),
    )
    .await
    .unwrap()
    .unwrap();
    host.close().await.expect("close without callback");
    assert!(!call.is_live());
    assert!(waiting.await.unwrap().is_err());
    assert!(a.current().is_err());
    assert_eq!(fixture.count("event", "start"), 1);
}

#[tokio::test]
async fn attach_after_last_release_waits_for_the_previous_reap() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let fixture = Fixture::new();
    let a = publish(fixture.reserve(&pool, 1, WAIT).await).await;
    a.release();
    let b = publish(fixture.reserve(&pool, 2, WAIT).await).await;
    assert_eq!(fixture.count("event", "start"), 2);
    assert_eq!(fixture.count("event", "eof"), 1);
    drop(b);
    host.close().await.expect("reap replacement");
}

#[tokio::test]
async fn a_crash_after_an_effect_has_one_replacement_and_no_replay() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let fixture = Fixture::new();
    let a = publish(fixture.reserve(&pool, 1, WAIT).await).await;
    let b = publish(fixture.reserve(&pool, 2, WAIT).await).await;
    let first = a.current().expect("first generation");
    let late = a.begin_call(&first, Instant::now() + WAIT).unwrap();
    let stale = fixture.prepare(&pool).await;
    let crash = fixture.dir.path().join("exit-after-effect");
    std::fs::write(&crash, []).expect("crash after effect");

    let outcome = a
        .call_tool("echo", serde_json::json!({}), Instant::now() + WAIT)
        .await;
    assert!(outcome.is_err());
    std::fs::remove_file(crash).expect("normal successor");
    let mut changes = b.changes();
    timeout(WAIT, changes.wait_for(|c| c.status == ShareStatus::Closed))
        .await
        .unwrap()
        .unwrap();
    assert!(!late.is_live());
    assert!(a.current().is_err() && b.current().is_err());
    let (ra, rb) = tokio::join!(
        fixture.reserve(&pool, 1, WAIT),
        fixture.reserve(&pool, 2, WAIT)
    );
    let a2 = publish(ra).await;
    let b = publish(rb).await;
    let replacement = b.current().unwrap();
    assert_ne!(first.change.generation, replacement.change.generation);
    assert_eq!(
        a2.current().unwrap().change.generation,
        replacement.change.generation
    );
    let fresh_call = b.begin_call(&replacement, Instant::now() + WAIT).unwrap();
    drop(late);
    assert!(matches!(
        pool.attach(stale, SessionIncarnation(3), fixture.endpoint(), WAIT, true)
            .await,
        Err(ShareError::Stale)
    ));
    assert_eq!(fixture.count("event", "start"), 2);
    assert_eq!(fixture.count("event", "effect"), 1);
    drop(fresh_call);
    b.call_tool("echo", serde_json::json!({}), Instant::now() + WAIT)
        .await
        .expect("fresh call");
    assert_eq!(fixture.count("event", "effect"), 2);
    let mut changes = b.changes();
    b.retire();
    timeout(
        Duration::from_secs(2),
        changes.wait_for(|c| c.status == ShareStatus::Closed),
    )
    .await
    .expect("late drop stranded the successor")
    .unwrap();
    host.close().await.expect("reap successor");
}

#[tokio::test]
async fn a_new_source_revision_invalidates_the_prepared_winner_before_spawn() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let fixture = Fixture::new();
    let (entered, rx) = std::sync::mpsc::channel();
    let (tx, resume) = std::sync::mpsc::channel();
    let resume = std::sync::Mutex::new(resume);
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let check: DeferredStartCheck = Arc::new(move |_| {
        if calls.fetch_add(1, Ordering::SeqCst) == 1 {
            entered.send(()).unwrap();
            resume.lock().unwrap().recv_timeout(WAIT).unwrap();
        }
        None
    });
    let old = pool
        .prepare_with(fixture.launch(check), synthetic_key)
        .await
        .unwrap();
    fixture.revision.store(2, Ordering::SeqCst);
    let fresh = fixture.prepare(&pool).await;
    let winner = pool
        .reserve(
            old,
            SessionIncarnation(1),
            fixture.endpoint(),
            WAIT,
            false,
            false,
        )
        .await
        .unwrap();
    tokio::task::spawn_blocking(move || rx.recv_timeout(WAIT).unwrap())
        .await
        .unwrap();
    let mut changes = winner.changes();
    let next = tokio::spawn({
        let pool = pool.clone();
        let endpoint = fixture.endpoint();
        async move {
            pool.reserve(fresh, SessionIncarnation(2), endpoint, WAIT, false, false)
                .await
                .unwrap()
        }
    });
    timeout(
        WAIT,
        changes.wait_for(|c| c.status == ShareStatus::Draining),
    )
    .await
    .unwrap()
    .unwrap();
    tx.send(()).unwrap();
    assert!(matches!(winner.ready().await, Err(ShareError::Stale)));
    let next = next.await.unwrap();
    let next = publish(next).await;
    assert_eq!(fixture.count("event", "start"), 1);
    assert_eq!(fixture.count("method", "initialize"), 1);
    let trace = std::fs::read_to_string(fixture.dir.path().join("trace.jsonl")).expect("trace");
    let start: Value =
        serde_json::from_str(trace.lines().next().expect("start event")).expect("start row");
    assert!(
        start["argv"]
            .as_array()
            .and_then(|argv| argv.last())
            .is_some_and(|arg| arg == &fuigo_mcp::tool_cache::sha256_hex(b"2")),
        "stale command executed"
    );
    drop(next);
    host.close().await.expect("reap");
}

#[tokio::test]
async fn losing_the_session_callback_revokes_a_held_lease() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let fixture = Fixture::new();
    let prepared = pool
        .prepare_with(fixture.launch(Arc::new(|_| None)), synthetic_key)
        .await
        .expect("prepare");
    let (tx, endpoint) = mpsc::channel(1);
    let lease = publish(
        pool.attach(prepared, SessionIncarnation(1), tx, WAIT, true)
            .await
            .expect("reserve"),
    )
    .await;
    let mut changes = lease.changes();
    drop(endpoint);
    timeout(WAIT, async {
        while lease.current().is_ok() {
            changes.changed().await.expect("lease change");
        }
    })
    .await
    .expect("lost endpoint releases membership");
    assert!(matches!(lease.current(), Err(ShareError::Closed)));
    host.close().await.expect("retired generation");
}

#[tokio::test]
async fn expired_deadline_and_lost_endpoint_cannot_send_or_cancel() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let f = Fixture::new();
    let (tx, endpoint) = mpsc::channel(1);
    let a = publish(
        pool.attach(
            f.prepare(&pool).await,
            SessionIncarnation(1),
            tx,
            WAIT,
            true,
        )
        .await
        .unwrap(),
    )
    .await;
    let b = publish(f.reserve(&pool, 2, WAIT).await).await;
    let view = a.current().unwrap();
    assert!(matches!(
        a.begin_call(&view, Instant::now()),
        Err(ShareError::Timeout)
    ));
    assert!(
        a.call_tool("echo", serde_json::json!({}), Instant::now())
            .await
            .is_err()
    );
    drop(endpoint);
    assert!(
        a.call_tool("echo", serde_json::json!({}), Instant::now() + WAIT)
            .await
            .is_err()
    );
    b.call_tool("echo", serde_json::json!({}), Instant::now() + WAIT)
        .await
        .unwrap();
    host.close().await.unwrap();
    assert_eq!(f.count("event", "effect"), 1);
    assert_eq!(f.count("method", "notifications/cancelled"), 0);
}

#[tokio::test]
async fn a_watch_borrow_cannot_block_retirement_or_another_start() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let f = Fixture::new();
    let a = publish(f.reserve(&pool, 1, WAIT).await).await;
    let changes = a.changes();
    let (entered, rx) = tokio::sync::oneshot::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let _held = changes.borrow();
        entered.send(()).unwrap();
        resume.recv_timeout(WAIT).unwrap();
    });
    rx.await.unwrap();
    f.revision.store(2, Ordering::SeqCst);
    let next = timeout(Duration::from_secs(2), async {
        publish(f.reserve(&pool, 2, WAIT).await).await
    })
    .await
    .unwrap();
    assert!(a.current().is_err());
    assert!(next.current().is_ok());
    host.close().await.unwrap();
    release.send(()).unwrap();
    thread.join().unwrap();
}

#[tokio::test]
async fn slow_shared_check_does_not_hold_up_a_private_spawn() {
    use fuigo_mcp::servers::{McpSpawnCtx, OauthInteractivity, start_mcp_server};
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let f = Fixture::new();
    let (tx, rx) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let resume = std::sync::Mutex::new(resume);
    let check = Arc::new(move |_: &str| {
        tx.send(()).unwrap();
        resume.lock().unwrap().recv_timeout(WAIT).unwrap();
        Some("refused".to_string())
    });
    let prepared = pool
        .prepare_with(f.launch(check), synthetic_key)
        .await
        .unwrap();
    let endpoint = f.endpoint();
    let blocked = tokio::spawn(async move {
        pool.attach(prepared, SessionIncarnation(1), endpoint, WAIT, true)
            .await
    });
    tokio::task::spawn_blocking(move || rx.recv_timeout(WAIT).unwrap())
        .await
        .unwrap();
    let events = fuigo_session_events::EventWriter::noop();
    let ctx =
        McpSpawnCtx::for_session("private", &events, OauthInteractivity::NonInteractive, None);
    let client = timeout(
        Duration::from_secs(2),
        start_mcp_server(acp::McpServer::Stdio(f.server()), None, None, None, &ctx),
    )
    .await
    .unwrap()
    .unwrap();
    f.saw("event", "start", 1).await;
    release.send(()).unwrap();
    assert!(matches!(blocked.await.unwrap(), Err(ShareError::Stale)));
    client
        .ensure_initialized()
        .await
        .unwrap()
        .cancellation_token()
        .cancel();
    f.saw("event", "eof", 1).await;
    host.close().await.unwrap();
}

#[tokio::test]
async fn broken_stdin_retires_even_with_stdout_open() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let f = Fixture::new();
    let marker = f.dir.path().join("break-stdin");
    std::fs::write(&marker, []).unwrap();
    let a = publish(f.reserve(&pool, 1, WAIT).await).await;
    f.saw("event", "broken", 1).await;
    let mut changes = a.changes();
    assert!(
        a.call_tool("echo", serde_json::json!({}), Instant::now() + WAIT)
            .await
            .is_err()
    );
    timeout(WAIT, changes.wait_for(|c| c.status == ShareStatus::Closed))
        .await
        .unwrap()
        .unwrap();
    assert!(a.current().is_err());
    std::fs::remove_file(marker).unwrap();
    let b = publish(f.reserve(&pool, 2, WAIT).await).await;
    b.call_tool("echo", serde_json::json!({}), Instant::now() + WAIT)
        .await
        .unwrap();
    assert_eq!(f.count("event", "start"), 2);
    assert_eq!(f.count("event", "effect"), 1);
    host.close().await.unwrap();
}

#[tokio::test]
async fn failed_handshakes_continue_the_ladder_until_reconnect() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let f = Fixture::new();
    let marker = f.dir.path().join("reject");
    std::fs::write(&marker, []).unwrap();
    for (index, seconds) in [0, 1, 4, 16].into_iter().enumerate() {
        let start = Instant::now();
        let r = f.reserve(&pool, 1, Duration::from_secs(25)).await;
        assert!(matches!(r.ready().await, Err(ShareError::Start)));
        assert!(start.elapsed() + Duration::from_millis(100) >= Duration::from_secs(seconds));
        assert_eq!(f.count("event", "start"), index + 1);
    }
    assert!(matches!(
        pool.attach(
            f.prepare(&pool).await,
            SessionIncarnation(1),
            f.endpoint(),
            WAIT,
            true,
        )
        .await,
        Err(ShareError::Unavailable)
    ));
    let hold = f.hold("initialize");
    let (a, b) = tokio::join!(
        pool.reserve(
            f.prepare(&pool).await,
            SessionIncarnation(1),
            f.endpoint(),
            WAIT,
            true,
            true
        ),
        pool.reserve(
            f.prepare(&pool).await,
            SessionIncarnation(2),
            f.endpoint(),
            WAIT,
            true,
            true
        ),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    f.saw("method", "initialize", 5).await;
    std::fs::remove_file(hold).unwrap();
    let (a, b) = tokio::join!(a.ready(), b.ready());
    assert!(matches!(a, Err(ShareError::Start)) && matches!(b, Err(ShareError::Start)));
    assert_eq!(f.count("event", "start"), 5);
    assert!(matches!(
        pool.attach(
            f.prepare(&pool).await,
            SessionIncarnation(1),
            f.endpoint(),
            WAIT,
            true
        )
        .await,
        Err(ShareError::Unavailable)
    ));

    std::fs::remove_file(marker).unwrap();
    let fresh = f.prepare(&pool).await;
    pool.reconnect(&fresh);
    let lease = publish(
        pool.attach(fresh, SessionIncarnation(1), f.endpoint(), WAIT, true)
            .await
            .unwrap(),
    )
    .await;
    assert!(lease.current().is_ok());
    assert_eq!(f.count("event", "start"), 6);
    host.close().await.unwrap();
}

/// Every event's fields as text. Wire frames of the dependency (`rmcp` at debug or trace) are left out: a host that
/// collects them keeps its servers private.
#[derive(Default, Clone)]
struct Captured(Arc<std::sync::Mutex<String>>);

impl tracing::field::Visit for Captured {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let mut text = self.0.lock().unwrap();
        text.push_str(&format!("{}={value:?} ", field.name()));
    }
}

impl tracing::Subscriber for Captured {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        !(metadata.target().starts_with("rmcp") && *metadata.level() > tracing::Level::INFO)
    }
    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        span.record(&mut self.clone());
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        values.record(&mut self.clone());
    }
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut self.clone());
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn startup_asks_are_refused_without_advertising_ui() {
    let logs = Captured::default();
    let _logging = tracing::subscriber::set_default(logs.clone());
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let f = Fixture::new();
    std::fs::write(f.dir.path().join("ask"), []).unwrap();
    let lease = publish(f.reserve(&host.pool(), 1, WAIT).await).await;
    assert_eq!(f.count("event", "refused"), 1);
    assert!(lease.current().is_ok());
    host.close().await.unwrap();
    // Share-b NOTE 5: the refused ask's content is not logged.
    assert!(!logs.0.lock().unwrap().contains("synthetic ask"));
}

#[tokio::test]
async fn reverse_replies_and_cancellation_use_only_the_callers_wire_id() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let f = Fixture::new();
    let pool = host.pool();
    let a = publish(f.reserve(&pool, 1, WAIT).await).await;
    let b = publish(f.reserve(&pool, 2, WAIT).await).await;
    let args = |label| serde_json::json!({"label":label});
    let (first, second) = tokio::join!(
        a.call_tool("echo", args("first"), Instant::now() + WAIT),
        async {
            f.saw("label", "first", 1).await;
            b.call_tool("echo", args("second"), Instant::now() + WAIT)
                .await
        }
    );
    for (result, label) in [(first, "first"), (second, "second")] {
        assert!(serde_json::to_value(result.unwrap()).unwrap()["content"][0]["text"] == label);
    }
    let mut waiting = Box::pin(a.call_tool("echo", args("wait"), Instant::now() + WAIT));
    tokio::select! {
        _ = f.saw("label","wait",1) => (),
        _ = &mut waiting => panic!("reply before cancellation"),
    }
    drop(waiting);
    drop(a);
    f.saw("event", "cancel", 1).await;
    b.call_tool("echo", args("survivor"), Instant::now() + WAIT)
        .await
        .unwrap();
    host.close().await.unwrap();
    let trace = std::fs::read_to_string(f.dir.path().join("trace.jsonl")).unwrap();
    let rows = trace
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    let wire = |label: &str| &rows.iter().find(|row| row["label"] == label).unwrap()["wire"];
    assert_eq!(f.count("method", "notifications/cancelled"), 1);
    assert_ne!(wire("first"), wire("second"));
    assert_ne!(wire("wait"), wire("survivor"));
    assert_eq!(
        wire("wait"),
        &rows.iter().find(|r| r["event"] == "cancel").unwrap()["wire"]
    );
}

#[tokio::test]
async fn eof_ignoring_descendant_does_not_survive_the_leader() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let f = Fixture::new();
    std::fs::write(f.dir.path().join("descendant"), []).unwrap();
    let lease = publish(f.reserve(&host.pool(), 1, WAIT).await).await;
    let path = f.dir.path().join("lock");
    timeout(WAIT, async {
        while std::fs::read_to_string(&path).unwrap_or_default() != "ready" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let lock = std::fs::File::open(path).unwrap();
    assert!(matches!(
        lock.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(lease);
    host.close().await.unwrap();
    assert_eq!(f.count("event", "eof"), 1);
    timeout(WAIT, async {
        while lock.try_lock().is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("descendant still holds its lock");
}

#[tokio::test]
async fn new_credential_denylist_entry_invalidates_spawn() {
    // Registration changes process-wide policy. Keep concurrent launches in the parent unaffected.
    if std::env::var_os("SHARE_DENYLIST_TEST").is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "new_credential_denylist_entry_invalidates_spawn"])
            .env("SHARE_DENYLIST_TEST", "1")
            .env("SYNTHETIC_LATE_CREDENTIAL", "fixture")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let f = Fixture::new();
    let checks = std::sync::atomic::AtomicUsize::new(0);
    let check = Arc::new(move |_: &str| {
        if checks.fetch_add(1, Ordering::SeqCst) == 1 {
            fuigo_secrets::child_env::register_credential_env_names(["SYNTHETIC_LATE_CREDENTIAL"]);
        }
        None
    });
    let prepared = pool
        .prepare_with(f.launch(check), synthetic_key)
        .await
        .unwrap();
    let r = pool
        .attach(prepared, SessionIncarnation(1), f.endpoint(), WAIT, true)
        .await
        .unwrap();
    assert!(matches!(r.ready().await, Err(ShareError::Stale)));
    assert_eq!(f.count("event", "start"), 0);
    host.close().await.unwrap();
}

#[tokio::test]
async fn stale_consent_at_spawn_does_not_refuse_an_independent_waiter() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let f = Fixture::new();
    let second = f.prepare(&pool).await;
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let check = Arc::new(move |_: &str| {
        (calls.fetch_add(1, Ordering::SeqCst) > 0).then(|| "refused".into())
    });
    let first = pool
        .prepare_with(f.launch(check), synthetic_key)
        .await
        .unwrap();
    let a = pool
        .attach(first, SessionIncarnation(1), f.endpoint(), WAIT, true)
        .await
        .unwrap();
    let b = pool
        .attach(second, SessionIncarnation(2), f.endpoint(), WAIT, true)
        .await
        .unwrap();
    assert!(matches!(a.ready().await, Err(ShareError::Stale)));
    let lease = publish(b).await;
    assert!(lease.current().is_ok());
    assert_eq!(f.count("event", "start"), 1);
    host.close().await.unwrap();
}

#[tokio::test]
async fn distinct_accounts_and_sandboxes_have_independent_children() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let f = Fixture::new();
    let a = publish(f.reserve(&pool, 1, WAIT).await).await;
    let mut account = f.launch(Arc::new(|_| None));
    account.account.as_mut().unwrap().id.push_str("-other");
    let mut sandbox = f.launch(Arc::new(|_| None));
    sandbox.sandbox.write_roots.push(f.dir.path().to_owned());
    let mut leases = vec![a];
    for launch in [account, sandbox] {
        let prepared = pool.prepare_with(launch, synthetic_key).await.unwrap();
        let lease = publish(
            pool.attach(
                prepared,
                SessionIncarnation(leases.len() as u64 + 1),
                f.endpoint(),
                WAIT,
                true,
            )
            .await
            .unwrap(),
        )
        .await;
        assert!(
            leases
                .iter()
                .all(|other| other.current().unwrap().change.generation
                    != lease.current().unwrap().change.generation)
        );
        leases.push(lease);
    }
    assert_eq!(f.count("event", "start"), 3);
    drop(host);
    assert!(leases.iter().all(|lease| lease.current().is_err()));
}

/// Share-a N2: no account, an empty or blank id, the placeholder "unknown" in any case or an empty endpoint never gets
/// a key; such a session runs privately.
#[tokio::test]
async fn an_unknown_or_placeholder_account_stays_private() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let f = Fixture::new();
    let accounts = [
        None,
        Some(("", "synthetic-endpoint")),
        Some(("   ", "synthetic-endpoint")),
        Some(("unknown", "synthetic-endpoint")),
        Some(("UNKNOWN", "synthetic-endpoint")),
        Some(("synthetic-account", "")),
    ];
    for account in accounts {
        let mut launch = f.launch(Arc::new(|_| None));
        launch.account = account.map(|(id, endpoint)| ShareAccount {
            id: id.into(),
            endpoint: endpoint.into(),
            tenant: None,
        });
        assert_eq!(
            pool.prepare_with(launch, synthetic_key).await.err(),
            Some(fuigo_mcp::share_types::PrivateReason::Account),
            "{account:?}"
        );
    }
    assert!(
        pool.prepare_with(f.launch(Arc::new(|_| None)), synthetic_key)
            .await
            .is_ok()
    );
    assert_eq!(f.count("event", "start"), 0, "nothing was started");
    host.close().await.ok();
}

/// Isolation gate, wire logging: with rmcp wire logging on, a launch never gets a key (one process would log every
/// session's frames into one log); the session runs its own child as today. Off, the same launch prepares.
#[tokio::test]
async fn wire_logging_keeps_a_launch_private() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let f = Fixture::new();
    let mut launch = f.launch(Arc::new(|_| None));
    launch.wire_diagnostics = true;
    assert_eq!(
        pool.prepare_with(launch, synthetic_key).await.err(),
        Some(fuigo_mcp::share_types::PrivateReason::WireDiagnostics)
    );
    assert!(
        pool.prepare_with(f.launch(Arc::new(|_| None)), synthetic_key)
            .await
            .is_ok()
    );
    assert_eq!(f.count("event", "start"), 0, "nothing was started");
    host.close().await.ok();
}

#[tokio::test]
async fn a_session_folder_other_than_the_process_folder_stays_private() {
    let host = ShareHost::new(tokio::runtime::Handle::current());
    let pool = host.pool();
    let fixture = Fixture::new();
    let mut launch = fixture.launch(Arc::new(|_| None));
    launch.trusted_cwd = fixture.dir.path().to_path_buf();
    let refused = pool.prepare_with(launch, synthetic_key).await;
    assert!(matches!(
        refused,
        Err(fuigo_mcp::share_types::PrivateReason::Folder)
    ));
}
