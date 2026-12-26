use super::*;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use parking_lot::Mutex;

fn test_cfg() -> ProactiveRefreshConfig {
    ProactiveRefreshConfig {
        enabled: true,
        fraction: 0.6,
        jitter_fraction: 0.2,
        safety_margin: Duration::from_secs(120),
        min_refresh_interval: Duration::from_secs(60),
    }
}

/// How long a test polls for something that SHOULD happen.
/// A poll returns the moment its condition holds, so a generous budget costs nothing on a quiet host, while a tight one turns host load into a failure: under a loaded box the timers, the IdP stub and the refresh task are all starved at once.
fn poll_budget(secs: u64) -> Duration {
    fuigo_test_support::scaled(Duration::from_secs(secs * 8))
}

fn identity(user_id: &str) -> AuthIdentity {
    AuthIdentity {
        user_id: user_id.to_owned(),
        principal_type: None,
        principal_id: None,
    }
}

fn secs_between(a: DateTime<Utc>, b: DateTime<Utc>) -> i64 {
    (b - a).num_seconds()
}

#[test]
fn steady_state_schedule_lands_in_jitter_window() {
    let now = Utc::now();
    let ttl = Duration::from_secs(3600);
    let exp = datetime_plus(now, ttl).unwrap();
    let cfg = test_cfg();

    let (at, jitter) = compute_success_refresh_at(now, Some(exp), Some(ttl), &cfg, 0.0);
    assert_eq!(secs_between(now, at), 2160);
    assert_eq!(jitter, 0.0);

    let (at, jitter) = compute_success_refresh_at(now, Some(exp), Some(ttl), &cfg, 1.0);
    assert_eq!(secs_between(now, at), 2880);
    assert!((jitter - 720.0).abs() < 0.001);

    let (at, jitter) = compute_success_refresh_at(now, Some(exp), Some(ttl), &cfg, -1.0);
    assert_eq!(secs_between(now, at), 1440);
    assert!((jitter + 720.0).abs() < 0.001);

    assert!(at <= datetime_minus(exp, cfg.safety_margin).unwrap());
    assert!(at >= datetime_plus(now, cfg.min_refresh_interval).unwrap());
}

#[test]
fn cold_start_schedule_uses_remaining_lifetime() {
    let now = Utc::now();
    let rem = Duration::from_secs(1000);
    let exp = datetime_plus(now, rem).unwrap();
    let cfg = test_cfg();

    let (at, jitter) = compute_success_refresh_at(now, Some(exp), None, &cfg, 0.0);
    assert_eq!(secs_between(now, at), 600);
    assert_eq!(jitter, 0.0);

    let (at, _) = compute_success_refresh_at(now, Some(exp), None, &cfg, 1.0);
    assert_eq!(secs_between(now, at), 800);

    let (at, _) = compute_success_refresh_at(now, Some(exp), None, &cfg, -1.0);
    assert_eq!(secs_between(now, at), 400);

    assert!(at <= datetime_minus(exp, cfg.safety_margin).unwrap());
    assert!(at >= datetime_plus(now, cfg.min_refresh_interval).unwrap());
}

#[test]
fn cold_start_expired_or_inside_safety_window_refreshes_now() {
    let now = Utc::now();
    let cfg = test_cfg();

    let expired = datetime_minus(now, Duration::from_secs(1)).unwrap();
    let (at, _) = compute_success_refresh_at(now, Some(expired), None, &cfg, 0.0);
    assert_eq!(at, now, "expired seed must not wait min_refresh_interval");

    let near = datetime_plus(now, Duration::from_secs(30)).unwrap();
    let (at, _) = compute_success_refresh_at(now, Some(near), None, &cfg, 1.0);
    assert_eq!(
        at, now,
        "seed inside the safety window must refresh immediately"
    );
}

#[test]
fn short_ttl_success_path_floored_to_min_interval() {
    let now = Utc::now();
    let ttl = Duration::from_secs(30);
    let exp = datetime_plus(now, ttl).unwrap();
    let cfg = test_cfg();
    let (at, _) = compute_success_refresh_at(now, Some(exp), Some(ttl), &cfg, 0.0);
    assert_eq!(secs_between(now, at), 60);
    let (again, _) = compute_success_refresh_at(at, Some(exp), Some(ttl), &cfg, 0.0);
    assert!(secs_between(at, again) >= 60);
}

#[test]
fn clipped_jitter_reports_effective_displacement() {
    let now = Utc::now();
    let ttl = Duration::from_secs(30);
    let exp = datetime_plus(now, ttl).unwrap();
    let cfg = test_cfg();
    let (at0, j0) = compute_success_refresh_at(now, Some(exp), Some(ttl), &cfg, 0.0);
    let (at1, j1) = compute_success_refresh_at(now, Some(exp), Some(ttl), &cfg, 1.0);
    let (atn, jn) = compute_success_refresh_at(now, Some(exp), Some(ttl), &cfg, -1.0);
    assert_eq!(secs_between(now, at0), 60);
    assert_eq!(at0, at1);
    assert_eq!(at0, atn);
    // Nominal is exp − 0.4·ttl = now+18 and the floor is now+60, so the reported jitter is +42s
    assert!((j0 - 42.0).abs() < 0.1);
    assert!((j0 - j1).abs() < 0.001);
    assert!((j0 - jn).abs() < 0.001);
}

#[test]
fn jitter_is_non_degenerate_over_many_draws() {
    let now = Utc::now();
    let ttl = Duration::from_secs(3600);
    let exp = datetime_plus(now, ttl).unwrap();
    let cfg = test_cfg();
    let mut seen = std::collections::BTreeSet::new();
    for i in 0..40 {
        let unit = (i as f64) / 20.0 - 1.0;
        let (at, _) = compute_success_refresh_at(now, Some(exp), Some(ttl), &cfg, unit);
        seen.insert(at.timestamp_millis());
        assert!(at <= datetime_minus(exp, cfg.safety_margin).unwrap());
        assert!(at >= datetime_plus(now, cfg.min_refresh_interval).unwrap());
    }
    assert!(
        seen.len() > 10,
        "jitter draws collapsed: {} unique targets",
        seen.len()
    );
}

#[test]
fn retry_delay_not_floored_by_min_interval_and_bounded_by_expiry() {
    let now = Utc::now();
    let exp = datetime_plus(now, Duration::from_secs(5)).unwrap();
    let first = compute_retry_delay(0, now, Some(exp));
    assert_eq!(first, Duration::from_secs(1));
    assert!(first < Duration::from_secs(60));

    let capped_by_expiry = compute_retry_delay(10, now, Some(exp));
    assert_eq!(capped_by_expiry, Duration::from_secs(5));

    let past = datetime_plus(now, Duration::from_secs(10)).unwrap();
    assert_eq!(compute_retry_delay(0, past, Some(exp)), RETRY_CAP);
}

#[test]
fn retry_delay_grows_exponentially_to_cap() {
    let now = Utc::now();
    assert_eq!(compute_retry_delay(0, now, None), Duration::from_secs(1));
    assert_eq!(compute_retry_delay(1, now, None), Duration::from_secs(2));
    assert_eq!(compute_retry_delay(2, now, None), Duration::from_secs(4));
    assert_eq!(compute_retry_delay(5, now, None), RETRY_CAP);
}

#[test]
fn parse_retry_after_zero_or_past_is_absent() {
    assert_eq!(parse_retry_after_value("0"), None);
    assert_eq!(parse_retry_after_value("5"), Some(Duration::from_secs(5)));
    assert_eq!(
        parse_retry_after_value("Wed, 21 Oct 2015 07:28:00 GMT"),
        None
    );
    let future = (Utc::now() + chrono::TimeDelta::seconds(30)).to_rfc2822();
    let parsed = parse_retry_after_value(&future).expect("future HTTP-date");
    assert!(parsed > Duration::from_secs(20) && parsed <= Duration::from_secs(30));
}

#[test]
fn bound_retry_after_floors_zero_to_retry_base() {
    let inner = Inner {
        snapshot: arc_swap::ArcSwap::from_pointee(TokenSnapshot {
            access_token: Arc::from("tok"),
            expires_at: None,
            observed_ttl: None,
        }),
        issuer: "https://auth.example.com".into(),
        client_id: "client1".into(),
        identity: identity("user-9"),
        cfg: test_cfg(),
        on_refresh: None,
        persist: Arc::new(PersistGate {
            seq: std::sync::atomic::AtomicU64::new(0),
            lock: parking_lot::Mutex::new(()),
        }),
        disk: None,
    };
    assert_eq!(bound_retry_after(Duration::ZERO, &inner), RETRY_BASE);
    assert_eq!(
        bound_retry_after(Duration::from_secs(5), &inner),
        Duration::from_secs(5)
    );
}

fn provider_params(issuer: String, expires_at: Option<DateTime<Utc>>) -> ProactiveOidcParams {
    ProactiveOidcParams {
        access_token: "stale-access".into(),
        refresh_token: "refresh-tok".into(),
        issuer,
        client_id: "client1".into(),
        identity: identity("user-9"),
        expires_at,
        refresh: ProactiveRefreshConfig {
            enabled: true,
            fraction: 0.6,
            jitter_fraction: 0.0,
            safety_margin: Duration::from_secs(2),
            min_refresh_interval: Duration::ZERO,
        },
        on_refresh: None,
        disk: None,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn current_never_blocks_or_touches_network() {
    let provider = ProactiveOidcAuthProvider::new(provider_params(
        "http://127.0.0.1:1".into(),
        Some(Utc::now() - chrono::TimeDelta::hours(1)),
    ));
    let start = Instant::now();
    let cred = provider.current();
    assert!(
        start.elapsed() < Duration::from_millis(50),
        "current() stalled for {:?}",
        start.elapsed()
    );
    match cred {
        AuthCredential::Bearer { token } => assert_eq!(token, "stale-access"),
        other => panic!("expected Bearer, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn principal_key_is_stable_across_rotation() {
    let provider = ProactiveOidcAuthProvider::new(provider_params(
        "https://auth.example.com".into(),
        Some(Utc::now() + chrono::TimeDelta::hours(1)),
    ));
    let k1 = provider.principal_key();
    provider.swap_access_token("rotated-access");
    let k2 = provider.principal_key();
    assert_eq!(k1, k2);
    assert_ne!(k1, AuthCredential::bearer("rotated-access").principal_key());
    assert_ne!(k1, AuthCredential::bearer("stale-access").principal_key());
    match provider.current() {
        AuthCredential::Bearer { token } => assert_eq!(token, "rotated-access"),
        other => panic!("expected Bearer, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn principal_key_includes_empty_user_id() {
    let mut params = provider_params("https://auth.example.com".into(), None);
    params.identity.user_id.clear();
    let empty = ProactiveOidcAuthProvider::new(params).principal_key();
    let with_user =
        ProactiveOidcAuthProvider::new(provider_params("https://auth.example.com".into(), None))
            .principal_key();
    assert_ne!(
        empty, with_user,
        "empty user_id must still be part of the fingerprint"
    );
}

#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn disabled_flag_does_not_refresh_or_spawn() {
    let _metrics = lock_metrics();
    let skipped_before = refresh_count(OUTCOME_SKIPPED_DISABLED);
    let ok_before = refresh_count(OUTCOME_OK);
    let hits = Arc::new(AtomicU32::new(0));
    let base = spawn_mock_idp(
        serde_json::json!({
            "access_token": "fresh-access",
            "refresh_token": "fresh-refresh",
            "expires_in": 5
        }),
        axum::http::StatusCode::OK,
        hits.clone(),
    )
    .await;

    let mut params = provider_params(base, Some(Utc::now() + chrono::TimeDelta::seconds(2)));
    params.refresh.enabled = false;
    params.refresh.min_refresh_interval = Duration::ZERO;
    let provider = ProactiveOidcAuthProvider::new(params);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "disabled must not hit the IdP"
    );
    assert_eq!(refresh_count(OUTCOME_SKIPPED_DISABLED), skipped_before + 1);
    assert_eq!(refresh_count(OUTCOME_OK), ok_before);
    match provider.current() {
        AuthCredential::Bearer { token } => assert_eq!(token, "stale-access"),
        other => panic!("expected stale Bearer, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn debug_does_not_leak_tokens() {
    let provider =
        ProactiveOidcAuthProvider::new(provider_params("https://auth.example.com".into(), None));
    let debug = format!("{provider:?}");
    assert!(!debug.contains("stale-access"));
    assert!(!debug.contains("refresh-tok"));
}
async fn spawn_mock_idp(
    token_body: serde_json::Value,
    status: axum::http::StatusCode,
    hits: Arc<AtomicU32>,
) -> String {
    use axum::Router;
    use axum::routing::{get, post};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let token_endpoint = format!("{base}/token");
    let app =
        Router::new()
            .route(
                "/.well-known/openid-configuration",
                get({
                    let token_endpoint = token_endpoint.clone();
                    move || {
                        let token_endpoint = token_endpoint.clone();
                        async move {
                            axum::Json(serde_json::json!({ "token_endpoint": token_endpoint }))
                        }
                    }
                }),
            )
            .route(
                "/token",
                post({
                    let hits = hits.clone();
                    let token_body = token_body.clone();
                    move || {
                        let hits = hits.clone();
                        let token_body = token_body.clone();
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            (status, axum::Json(token_body))
                        }
                    }
                }),
            );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::task::yield_now().await;
    base
}

fn write_auth_json(dir: &std::path::Path) -> PathBuf {
    let path = dir.join("auth.json");
    let mut f = std::fs::File::create(&path).unwrap();
    f.write_all(
        br#"{
            "oidc": {
                "key": "stale-access",
                "user_id": "u1",
                "refresh_token": "refresh-tok",
                "oidc_issuer": "https://auth.example.com",
                "oidc_client_id": "client1"
            }
        }"#,
    )
    .unwrap();
    path
}

async fn wait_auth_json_field(
    path: &std::path::Path,
    field: &str,
    expected: &str,
) -> serde_json::Value {
    let deadline = Instant::now() + poll_budget(3);
    loop {
        if let Ok(raw) = std::fs::read_to_string(path)
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw)
            && value["oidc"][field].as_str() == Some(expected)
        {
            return value;
        }
        if Instant::now() >= deadline {
            panic!("auth.json {field} did not become {expected:?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_auth_json_changed(
    path: &std::path::Path,
    field: &str,
    not_eq: &str,
) -> serde_json::Value {
    let deadline = Instant::now() + poll_budget(3);
    loop {
        if let Ok(raw) = std::fs::read_to_string(path)
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw)
            && value["oidc"][field].as_str() != Some(not_eq)
        {
            return value;
        }
        if Instant::now() >= deadline {
            panic!("auth.json {field} stayed {not_eq:?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn background_refresh_updates_snapshot_against_mock_idp() {
    let _metrics = lock_metrics();
    let ok_before = refresh_count(OUTCOME_OK);
    let lead_before = lead_sample_count();
    let lead_sum_before = lead_sample_sum();
    let duration_before = duration_sample_count();
    let jitter_before = jitter_sample_count();

    let hits = Arc::new(AtomicU32::new(0));
    let base = spawn_mock_idp(
        serde_json::json!({
            "access_token": "fresh-access",
            "refresh_token": "fresh-refresh",
            // Long-lived, so the loop's next refresh is far off and this test sees exactly one lead sample
            "expires_in": 3600
        }),
        axum::http::StatusCode::OK,
        hits.clone(),
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let auth_path = write_auth_json(dir.path());
    let persist_path = auth_path.clone();
    let seed_expiry = Utc::now() + chrono::TimeDelta::seconds(5);
    let mut params = provider_params(base, Some(seed_expiry));
    params.on_refresh = Some(Arc::new(move |event: &RefreshEvent| {
        crate::hub_auth::write_refreshed_token(&persist_path, "oidc", event).unwrap();
    }));
    let provider = ProactiveOidcAuthProvider::new(params);

    match provider.current() {
        AuthCredential::Bearer { token } => assert_eq!(token, "stale-access"),
        other => panic!("expected Bearer, got {other:?}"),
    }

    let deadline = Instant::now() + poll_budget(8);
    loop {
        match provider.current() {
            AuthCredential::Bearer { token } if token == "fresh-access" => break,
            _ if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            _ => panic!("background refresh did not update the snapshot"),
        }
    }

    // The refresh happened before this instant, so the old token's remaining life at refresh is at least `seed_expiry - observed_at`.
    let observed_at = Utc::now();
    let updated = wait_auth_json_field(&auth_path, "refresh_token", "fresh-refresh").await;
    assert_eq!(updated["oidc"]["key"], "fresh-access");
    assert_eq!(updated["oidc"]["refresh_token"], "fresh-refresh");
    assert!(hits.load(Ordering::SeqCst) >= 1);
    assert!(refresh_count(OUTCOME_OK) > ok_before);
    let new_leads = lead_sample_count() - lead_before;
    assert_eq!(new_leads, 1);
    let lead = (lead_sample_sum() - lead_sum_before) / new_leads as f64;
    // The lead is the old token's remaining lifetime when the refresh ran, not the new expires_in.
    // Bounds: below, what was left when we first saw the refresh landed (negative on a starved host, which keeps the sign check honest); above, short of the new TTL.
    let floor = (seed_expiry - observed_at).num_milliseconds() as f64 / 1000.0 - 1.0;
    assert!(
        (floor..4.5).contains(&lead),
        "lead={lead} looks like the new TTL rather than old remaining"
    );
    assert!(duration_sample_count() > duration_before);
    assert!(jitter_sample_count() >= jitter_before);
}

fn lead_cumulative_le(bound: f64) -> u64 {
    prometheus::gather()
        .iter()
        .find(|mf| mf.name() == "fuigo_workspace_oidc_refresh_lead_seconds")
        .into_iter()
        .flat_map(|mf| mf.get_metric())
        .flat_map(|m| m.get_histogram().get_bucket())
        .find(|b| b.upper_bound() == bound)
        .map_or(0, |b| b.cumulative_count())
}

#[test]
fn lead_histogram_separates_negative_from_small_positive() {
    let _metrics = lock_metrics();
    let _ = &*REFRESH_LEAD;
    let le0_before = lead_cumulative_le(0.0);
    let le10_before = lead_cumulative_le(10.0);
    let count_before = lead_sample_count();

    REFRESH_LEAD.observe(-5.0);
    REFRESH_LEAD.observe(5.0);

    assert_eq!(
        lead_sample_count() - count_before,
        2,
        "both observations must be recorded"
    );
    assert_eq!(
        lead_cumulative_le(0.0) - le0_before,
        1,
        "only the negative lead may land in le +0"
    );
    assert_eq!(
        lead_cumulative_le(10.0) - le10_before,
        2,
        "both observations land in le +10; a missing zero bucket would hide the negative"
    );
}

/// A mock IdP whose token endpoint always 500s, recording when each attempt lands.
async fn spawn_failing_idp(hits: Arc<AtomicU32>, times: Arc<Mutex<Vec<Instant>>>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let token_endpoint = format!("{base}/token");
    let app = axum::Router::new()
        .route(
            "/.well-known/openid-configuration",
            axum::routing::get(move || {
                let token_endpoint = token_endpoint.clone();
                async move { axum::Json(serde_json::json!({ "token_endpoint": token_endpoint })) }
            }),
        )
        .route(
            "/token",
            axum::routing::post(move || {
                let times = times.clone();
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    times.lock().push(Instant::now());
                    (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        axum::Json(serde_json::json!({"error": "temporarily_unavailable"})),
                    )
                }
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::task::yield_now().await;
    base
}

// These two tests replace one that seeded a 3 s token lifetime and needed BOTH the first failed
// attempt to finish before expiry (else the next retry is `RETRY_CAP` = 30 s away, by design) AND
// exhaustion to follow within seconds. On a loaded full-workspace run the first attempt (client
// build + discovery + token POST) took over 2 s, so only one attempt landed inside the window.
// Each property now gets a window that does not depend on how long an attempt takes.

/// Before expiry, a failed refresh retries on the capped exponential backoff, NOT on
/// `min_refresh_interval` (set to an hour here so flooring would be unmistakable).
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn failed_refresh_retries_faster_than_min_interval() {
    let _metrics = lock_metrics();
    let retry_before = refresh_count(OUTCOME_FAILED_RETRY);
    let hits = Arc::new(AtomicU32::new(0));
    let times = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let base = spawn_failing_idp(hits.clone(), times.clone()).await;

    // 120 s lifetime, 119 s safety margin: the first refresh is due ~1 s in, and an attempt has
    // ~2 minutes before a failure lands past expiry.
    let mut params = provider_params(base, Some(Utc::now() + chrono::TimeDelta::seconds(120)));
    params.refresh.safety_margin = Duration::from_secs(119);
    params.refresh.min_refresh_interval = Duration::from_secs(3600);
    let provider = ProactiveOidcAuthProvider::new(params);

    let deadline = Instant::now() + Duration::from_secs(60);
    while hits.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let recorded = times.lock().clone();
    assert!(
        recorded.len() >= 2,
        "expected at least two attempts, got {}",
        recorded.len()
    );
    let gap = recorded[1].saturating_duration_since(recorded[0]);
    assert!(
        gap < Duration::from_secs(60),
        "failure retry was floored to the success-path interval: {gap:?}"
    );
    assert!(refresh_count(OUTCOME_FAILED_RETRY) > retry_before);
    match provider.current() {
        AuthCredential::Bearer { token } => assert_eq!(token, "stale-access"),
        other => panic!("expected stale Bearer, got {other:?}"),
    }
}

/// A failure at or after expiry records `failed_exhausted` and keeps serving the stale token.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn failed_refresh_past_expiry_exhausts() {
    let _metrics = lock_metrics();
    let exhausted_before = refresh_count(OUTCOME_FAILED_EXHAUSTED);
    let hits = Arc::new(AtomicU32::new(0));
    let times = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let base = spawn_failing_idp(hits.clone(), times).await;

    // Already expired: the refresh is due immediately and any failure lands past expiry.
    let provider = ProactiveOidcAuthProvider::new(provider_params(
        base,
        Some(Utc::now() - chrono::TimeDelta::seconds(1)),
    ));

    let deadline = Instant::now() + Duration::from_secs(60);
    while refresh_count(OUTCOME_FAILED_EXHAUSTED) == exhausted_before && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        hits.load(Ordering::SeqCst) >= 1,
        "the refresh must have been attempted"
    );
    assert!(
        refresh_count(OUTCOME_FAILED_EXHAUSTED) > exhausted_before,
        "failed_exhausted was not recorded"
    );
    match provider.current() {
        AuthCredential::Bearer { token } => assert_eq!(token, "stale-access"),
        other => panic!("expected stale Bearer, got {other:?}"),
    }
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn huge_expires_in_is_a_refresh_failure() {
    let _metrics = lock_metrics();
    let retry_before = refresh_count(OUTCOME_FAILED_RETRY);
    let exhausted_before = refresh_count(OUTCOME_FAILED_EXHAUSTED);
    let ok_before = refresh_count(OUTCOME_OK);

    let hits = Arc::new(AtomicU32::new(0));
    let base = spawn_mock_idp(
        serde_json::json!({
            "access_token": "fresh-access",
            "refresh_token": "fresh-refresh",
            "expires_in": u64::MAX
        }),
        axum::http::StatusCode::OK,
        hits.clone(),
    )
    .await;

    let provider = ProactiveOidcAuthProvider::new(provider_params(
        base,
        Some(Utc::now() + chrono::TimeDelta::seconds(4)),
    ));

    let deadline = Instant::now() + poll_budget(8);
    while hits.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        hits.load(Ordering::SeqCst) >= 1,
        "refresh never reached IdP"
    );

    let fail_deadline = Instant::now() + poll_budget(3);
    while refresh_count(OUTCOME_FAILED_RETRY) == retry_before
        && refresh_count(OUTCOME_FAILED_EXHAUSTED) == exhausted_before
        && Instant::now() < fail_deadline
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        refresh_count(OUTCOME_FAILED_RETRY) > retry_before
            || refresh_count(OUTCOME_FAILED_EXHAUSTED) > exhausted_before,
        "out-of-range expires_in was not treated as a refresh failure"
    );
    assert_eq!(refresh_count(OUTCOME_OK), ok_before);
    match provider.current() {
        AuthCredential::Bearer { token } => assert_eq!(token, "stale-access"),
        other => panic!("expected stale Bearer, got {other:?}"),
    }
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn invalid_expires_in_keeps_rotated_refresh_token() {
    let _metrics = lock_metrics();
    let presented = Arc::new(Mutex::new(Vec::<String>::new()));
    let spent_old = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let token_endpoint = format!("{base}/token");
    let presented_h = presented.clone();
    let spent_old_h = spent_old.clone();
    let app =
        axum::Router::new()
            .route(
                "/.well-known/openid-configuration",
                axum::routing::get({
                    let token_endpoint = token_endpoint.clone();
                    move || {
                        let token_endpoint = token_endpoint.clone();
                        async move {
                            axum::Json(serde_json::json!({ "token_endpoint": token_endpoint }))
                        }
                    }
                }),
            )
            .route(
                "/token",
                axum::routing::post(move |body: String| {
                    let presented = presented_h.clone();
                    let spent_old = spent_old_h.clone();
                    async move {
                        let rt = body
                            .split('&')
                            .find_map(|part| part.strip_prefix("refresh_token="))
                            .unwrap_or_default()
                            .to_owned();
                        presented.lock().push(rt.clone());
                        match rt.as_str() {
                            "refresh-tok" => {
                                if spent_old.swap(true, Ordering::SeqCst) {
                                    (
                                        axum::http::StatusCode::BAD_REQUEST,
                                        axum::Json(serde_json::json!({"error": "invalid_grant"})),
                                    )
                                } else {
                                    (
                                        axum::http::StatusCode::OK,
                                        axum::Json(serde_json::json!({
                                            "access_token": "interim-access",
                                            "refresh_token": "rotated-rt",
                                            "expires_in": u64::MAX
                                        })),
                                    )
                                }
                            }
                            "rotated-rt" => (
                                axum::http::StatusCode::OK,
                                axum::Json(serde_json::json!({
                                    "access_token": "fresh-2",
                                    "refresh_token": "rt-2",
                                    "expires_in": 3600
                                })),
                            ),
                            _ => (
                                axum::http::StatusCode::BAD_REQUEST,
                                axum::Json(serde_json::json!({"error": "invalid_grant"})),
                            ),
                        }
                    }
                }),
            );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::task::yield_now().await;

    let dir = tempfile::tempdir().unwrap();
    let auth_path = write_auth_json(dir.path());
    let persist_path = auth_path.clone();
    let mut params = provider_params(base, Some(Utc::now() + chrono::TimeDelta::seconds(3)));
    params.on_refresh = Some(Arc::new(move |event: &RefreshEvent| {
        crate::hub_auth::write_refreshed_token(&persist_path, "oidc", event).unwrap();
    }));
    let provider = ProactiveOidcAuthProvider::new(params);

    let deadline = Instant::now() + poll_budget(8);
    loop {
        match provider.current() {
            AuthCredential::Bearer { token } if token == "fresh-2" => break,
            _ if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            _ => panic!(
                "did not recover with rotated refresh token; presented={:?}",
                presented.lock().clone()
            ),
        }
    }

    let seen = presented.lock().clone();
    assert_eq!(
        seen.iter().filter(|t| t.as_str() == "refresh-tok").count(),
        1,
        "old refresh token reused after rotation: {seen:?}"
    );
    assert!(
        seen.iter().any(|t| t == "rotated-rt"),
        "rotated refresh token was never presented: {seen:?}"
    );
    let updated = wait_auth_json_changed(&auth_path, "refresh_token", "refresh-tok").await;
    assert_ne!(updated["oidc"]["refresh_token"], "refresh-tok");
}

#[tokio::test]
async fn drop_aborts_background_task() {
    let hits = Arc::new(AtomicU32::new(0));
    let base = spawn_mock_idp(
        serde_json::json!({"error": "no"}),
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        hits.clone(),
    )
    .await;
    let params = provider_params(base, Some(Utc::now() + chrono::TimeDelta::seconds(2)));
    let provider = ProactiveOidcAuthProvider::new(params);

    let deadline = Instant::now() + poll_budget(5);
    while hits.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        hits.load(Ordering::SeqCst) >= 1,
        "task never issued a refresh"
    );
    let at_drop = hits.load(Ordering::SeqCst);
    drop(provider);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = hits.load(Ordering::SeqCst);
    assert!(
        after <= at_drop + 1,
        "task kept refreshing after drop: {at_drop} → {after}"
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        hits.load(Ordering::SeqCst),
        after,
        "task continued after abort window"
    );
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn expired_seed_refreshes_without_min_interval_delay() {
    let _metrics = lock_metrics();
    let hits = Arc::new(AtomicU32::new(0));
    let base = spawn_mock_idp(
        serde_json::json!({
            "access_token": "fresh-access",
            "refresh_token": "fresh-refresh",
            "expires_in": 3600
        }),
        axum::http::StatusCode::OK,
        hits.clone(),
    )
    .await;

    let mut params = provider_params(base, Some(Utc::now() - chrono::TimeDelta::seconds(1)));
    params.refresh = ProactiveRefreshConfig {
        enabled: true,
        ..ProactiveRefreshConfig::default()
    };
    let provider = ProactiveOidcAuthProvider::new(params);

    // Deliberately NOT scaled: the regression is a wait of the 60 s default minimum, so the bound must stay below it whatever the scale.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match provider.current() {
            AuthCredential::Bearer { token } if token == "fresh-access" => break,
            _ if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            _ => panic!("expired seed was not refreshed promptly (default min is 60s)"),
        }
    }
    assert!(hits.load(Ordering::SeqCst) >= 1);
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn invalid_grant_stops_the_loop() {
    let _metrics = lock_metrics();
    let terminal_before = refresh_count(OUTCOME_FAILED_TERMINAL);
    let hits = Arc::new(AtomicU32::new(0));
    let base = spawn_mock_idp(
        serde_json::json!({"error": "invalid_grant"}),
        axum::http::StatusCode::BAD_REQUEST,
        hits.clone(),
    )
    .await;

    let mut params = provider_params(base, Some(Utc::now() - chrono::TimeDelta::seconds(1)));
    params.refresh = ProactiveRefreshConfig {
        enabled: true,
        ..ProactiveRefreshConfig::default()
    };
    let _provider = ProactiveOidcAuthProvider::new(params);

    let deadline = Instant::now() + poll_budget(3);
    while hits.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        hits.load(Ordering::SeqCst) >= 1,
        "terminal 400 never reached the IdP"
    );
    let at_first = hits.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        hits.load(Ordering::SeqCst),
        at_first,
        "invalid_grant must stop the loop, not retry at RETRY_CAP"
    );
    assert!(refresh_count(OUTCOME_FAILED_TERMINAL) > terminal_before);
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn rate_limit_429_retries_and_honors_retry_after() {
    let _metrics = lock_metrics();
    let terminal_before = refresh_count(OUTCOME_FAILED_TERMINAL);
    let retry_before = refresh_count(OUTCOME_FAILED_RETRY);
    let hits = Arc::new(AtomicU32::new(0));
    let base = spawn_rate_limited_idp(hits.clone(), "1").await;

    let mut params = provider_params(base, Some(Utc::now() + chrono::TimeDelta::seconds(30)));
    params.refresh = ProactiveRefreshConfig {
        enabled: true,
        min_refresh_interval: Duration::from_secs(60),
        ..ProactiveRefreshConfig::default()
    };
    let _provider = ProactiveOidcAuthProvider::new(params);

    let deadline = Instant::now() + poll_budget(4);
    while hits.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        hits.load(Ordering::SeqCst) >= 2,
        "429 must retry, not stop the loop (hits={})",
        hits.load(Ordering::SeqCst)
    );
    assert_eq!(
        refresh_count(OUTCOME_FAILED_TERMINAL),
        terminal_before,
        "429 must not be classified as terminal"
    );
    assert!(refresh_count(OUTCOME_FAILED_RETRY) > retry_before);
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn rate_limit_429_zero_retry_after_uses_backoff() {
    let _metrics = lock_metrics();
    let hits = Arc::new(AtomicU32::new(0));
    let base = spawn_rate_limited_idp(hits.clone(), "0").await;

    let mut params = provider_params(base, Some(Utc::now() + chrono::TimeDelta::seconds(30)));
    params.refresh = ProactiveRefreshConfig {
        enabled: true,
        min_refresh_interval: Duration::from_secs(60),
        ..ProactiveRefreshConfig::default()
    };
    let _provider = ProactiveOidcAuthProvider::new(params);

    // Wait for the first attempt (however late a loaded host starts it), then watch a fixed window for a hot loop.
    let deadline = Instant::now() + poll_budget(4);
    while hits.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(700)).await;
    let n = hits.load(Ordering::SeqCst);
    assert!(n >= 1, "first 429 attempt should still run (hits={n})");
    assert!(
        n <= 2,
        "Retry-After: 0 must not hot-loop the IdP (hits={n})"
    );
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn stale_persist_does_not_clobber_newer_token() {
    // A DISABLED provider bumps the process-global `skipped_disabled` counter at construction,
    // so this test must hold the metrics lock like every other test that builds one. Without it,
    // it races `disabled_flag_does_not_refresh_or_spawn`, which asserts that counter moved by
    // exactly one (observed as `left: 2, right: 1` once unrelated slow tests shifted scheduling).
    let _metrics = lock_metrics();
    let dir = tempfile::tempdir().unwrap();
    let auth_path = write_auth_json(dir.path());
    let mut params = provider_params("https://auth.example.com".into(), None);
    params.refresh.enabled = false;
    // Production wiring: persist_on_refresh writes synchronously so the PersistGate seq check covers the actual auth.json write
    params.on_refresh = Some(crate::hub_auth::persist_on_refresh(
        auth_path.clone(),
        crate::hub_auth::StoredLogin {
            scope_key: "oidc".into(),
            generation: None,
            chain: None,
        },
    ));
    let provider = ProactiveOidcAuthProvider::new(params);

    provider.persist_for_test(
        "old-access",
        Some("old-rt".into()),
        None,
        Duration::from_millis(150),
    );
    provider.persist_for_test("new-access", Some("new-rt".into()), None, Duration::ZERO);

    let updated = wait_auth_json_field(&auth_path, "refresh_token", "new-rt").await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
    assert_eq!(after["oidc"]["key"], "new-access");
    assert_eq!(after["oidc"]["refresh_token"], "new-rt");
    assert_eq!(updated["oidc"]["key"], "new-access");
}

async fn spawn_rate_limited_idp(hits: Arc<AtomicU32>, retry_after: &'static str) -> String {
    use axum::Router;
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use axum::routing::{get, post};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let token_endpoint = format!("{base}/token");
    let app =
        Router::new()
            .route(
                "/.well-known/openid-configuration",
                get({
                    let token_endpoint = token_endpoint.clone();
                    move || {
                        let token_endpoint = token_endpoint.clone();
                        async move {
                            axum::Json(serde_json::json!({ "token_endpoint": token_endpoint }))
                        }
                    }
                }),
            )
            .route(
                "/token",
                post(move || {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let mut headers = HeaderMap::new();
                        headers.insert(
                            axum::http::header::RETRY_AFTER,
                            HeaderValue::from_static(retry_after),
                        );
                        (
                            StatusCode::TOO_MANY_REQUESTS,
                            headers,
                            axum::Json(serde_json::json!({"error": "slow_down"})),
                        )
                    }
                }),
            );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::task::yield_now().await;
    base
}

/// CB-3: a discovery document that names a token endpoint on another origin never receives the
/// refresh token. The refusal is a local policy denial (the loop stops and keeps the stored
/// credentials), the foreign origin is never contacted and the snapshot is unchanged.
#[tokio::test]
async fn discovered_token_endpoint_on_another_origin_is_a_policy_denial() {
    use axum::Router;
    use axum::routing::get;
    let collector = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    collector.set_nonblocking(true).unwrap();
    let foreign = format!("http://{}/token", collector.local_addr().unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/.well-known/openid-configuration",
        get(move || {
            let foreign = foreign.clone();
            async move { axum::Json(serde_json::json!({ "token_endpoint": foreign })) }
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let provider = ProactiveOidcAuthProvider::new(provider_params(
        base,
        Some(Utc::now() + chrono::TimeDelta::hours(1)),
    ));
    let error = match do_refresh(&provider.inner, "refresh-tok").await {
        Err(error) => error,
        Ok(_) => panic!("a foreign token endpoint must be refused"),
    };
    server.abort();
    assert!(error.is_policy_denial(), "{error}");
    assert!(!error.terminal);
    assert!(error.new_refresh_token.is_none());
    assert!(
        format!("{error:#}").contains("issuer's origin"),
        "{error:#}"
    );
    assert_eq!(
        collector.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "the foreign token endpoint was contacted"
    );
    match provider.current() {
        AuthCredential::Bearer { token } => assert_eq!(token, "stale-access"),
        other => panic!("expected Bearer, got {other:?}"),
    }
}

type IdpScript = Arc<dyn Fn(&str) -> (axum::http::StatusCode, serde_json::Value) + Send + Sync>;

/// A token endpoint that answers by the refresh token it was sent.
async fn spawn_scripted_idp(script: IdpScript) -> String {
    use axum::Router;
    use axum::routing::{get, post};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let token_endpoint = format!("{base}/token");
    let app = Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(move || {
                let token_endpoint = token_endpoint.clone();
                async move { axum::Json(serde_json::json!({ "token_endpoint": token_endpoint })) }
            }),
        )
        .route(
            "/token",
            post(move |body: axum::body::Bytes| {
                let sent = url::form_urlencoded::parse(&body)
                    .find(|(key, _)| key == "refresh_token")
                    .map(|(_, value)| value.into_owned())
                    .unwrap_or_default();
                let (status, json) = script(&sent);
                async move { (status, axum::Json(json)) }
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::task::yield_now().await;
    base
}

fn write_entry(
    path: &std::path::Path,
    issuer: &str,
    access: &str,
    refresh: &str,
    exp: DateTime<Utc>,
) {
    let entry = serde_json::json!({ "oidc": {
        "key": access,
        "user_id": "u1",
        "refresh_token": refresh,
        "oidc_issuer": issuer,
        "oidc_client_id": "client1",
        "expires_at": exp.to_rfc3339(),
    }});
    std::fs::write(path, entry.to_string()).unwrap();
}

/// A loop that refreshes once and then waits an hour, so a test sees exactly one exchange.
fn single_refresh_cfg() -> ProactiveRefreshConfig {
    ProactiveRefreshConfig {
        enabled: true,
        fraction: 0.6,
        jitter_fraction: 0.0,
        safety_margin: Duration::from_secs(2),
        min_refresh_interval: Duration::from_secs(3600),
    }
}

fn build_with(path: &std::path::Path, cfg: &ProactiveRefreshConfig) -> Arc<dyn AuthProvider> {
    let (scope, entry) = crate::hub_auth::read_auth_entry(path).unwrap();
    crate::hub_auth::build_oidc_provider(scope, &entry, path.to_path_buf(), cfg)
        .unwrap()
        .0
}

fn build_for(path: &std::path::Path) -> Arc<dyn AuthProvider> {
    build_with(path, &single_refresh_cfg())
}

async fn wait_for_access(provider: &dyn AuthProvider, expected: &str) {
    let deadline = Instant::now() + poll_budget(2);
    loop {
        if matches!(provider.current(), AuthCredential::Bearer { ref token } if token == expected) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "access token never became {expected:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A sibling that rotated the refresh token on disk must not leave this loop sending the spent one.
// Refreshes move process-global metrics that other tests assert on
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn refresh_uses_the_token_a_sibling_rotated_on_disk() {
    let _metrics = lock_metrics();
    let sent: Arc<Mutex<Vec<String>>> = Arc::default();
    let sent_by_idp = sent.clone();
    let base = spawn_scripted_idp(Arc::new(move |rt: &str| {
        sent_by_idp.lock().push(rt.to_owned());
        (
            axum::http::StatusCode::BAD_REQUEST,
            serde_json::json!({"error": "invalid_grant"}),
        )
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let now = Utc::now();
    write_entry(
        &path,
        &base,
        "stale-access",
        "orig-rt",
        now + chrono::TimeDelta::seconds(8),
    );
    let provider = build_for(&path);

    write_entry(
        &path,
        &base,
        "sibling-access",
        "sibling-rt",
        now + chrono::TimeDelta::hours(1),
    );

    wait_for_access(provider.as_ref(), "sibling-access").await;
    assert!(
        !sent.lock().iter().any(|rt| rt == "orig-rt"),
        "the spent token reached the IdP: {:?}",
        sent.lock()
    );
}

/// A 400 for a token that a sibling just replaced is not the end of the login: re-read the disk and retry once.
// Refreshes move process-global metrics that other tests assert on
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn rejected_refresh_retries_with_the_token_a_sibling_wrote() {
    let _metrics = lock_metrics();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let seed_exp = Utc::now() + chrono::TimeDelta::seconds(8);
    let (idp_path, idp_exp) = (path.clone(), seed_exp);
    let base = spawn_scripted_idp(Arc::new(move |rt: &str| match rt {
        "orig-rt" => {
            // The sibling rotated at the IdP, then saved; this loop learns of it only from the 400.
            write_entry(&idp_path, "https://auth.example.com", "sibling-access", "sibling-rt", idp_exp);
            (
                axum::http::StatusCode::BAD_REQUEST,
                serde_json::json!({"error": "invalid_grant"}),
            )
        }
        "sibling-rt" => (
            axum::http::StatusCode::OK,
            serde_json::json!({"access_token": "idp-access", "refresh_token": "idp-rt", "expires_in": 3600}),
        ),
        _ => (
            axum::http::StatusCode::BAD_REQUEST,
            serde_json::json!({"error": "invalid_grant"}),
        ),
    }))
    .await;
    write_entry(&path, &base, "stale-access", "orig-rt", seed_exp);
    let provider = build_for(&path);

    wait_for_access(provider.as_ref(), "idp-access").await;
}

/// The sibling's save can land a moment after the IdP has already rejected this loop's spent token: the rejection
/// waits briefly for it instead of ending the login.
// Refreshes move process-global metrics that other tests assert on
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn rejected_refresh_waits_for_a_sibling_save_that_lands_after_the_rejection() {
    let _metrics = lock_metrics();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let seed_exp = Utc::now() + chrono::TimeDelta::seconds(8);
    let (idp_path, idp_exp) = (path.clone(), seed_exp);
    let base = spawn_scripted_idp(Arc::new(move |rt: &str| match rt {
        "orig-rt" => {
            // The sibling rotated at the IdP; its save reaches the disk only after this loop got its 400.
            let (late_path, late_exp) = (idp_path.clone(), idp_exp);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                write_entry(&late_path, "https://auth.example.com", "sibling-access", "sibling-rt", late_exp);
            });
            (
                axum::http::StatusCode::BAD_REQUEST,
                serde_json::json!({"error": "invalid_grant"}),
            )
        }
        "sibling-rt" => (
            axum::http::StatusCode::OK,
            serde_json::json!({"access_token": "idp-access", "refresh_token": "idp-rt", "expires_in": 3600}),
        ),
        _ => (
            axum::http::StatusCode::BAD_REQUEST,
            serde_json::json!({"error": "invalid_grant"}),
        ),
    }))
    .await;
    write_entry(&path, &base, "stale-access", "orig-rt", seed_exp);
    let provider = build_for(&path);

    wait_for_access(provider.as_ref(), "idp-access").await;
}

/// A rotation whose access token expires sooner than the saved one is still the newest token and must be saved.
// Refreshes move process-global metrics that other tests assert on
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn rotation_with_a_shorter_lived_access_token_is_persisted() {
    let _metrics = lock_metrics();
    let base = spawn_scripted_idp(Arc::new(|_: &str| {
        (
            axum::http::StatusCode::OK,
            serde_json::json!({"access_token": "short-access", "refresh_token": "rt2", "expires_in": 1}),
        )
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    write_entry(
        &path,
        &base,
        "stale-access",
        "orig-rt",
        Utc::now() + chrono::TimeDelta::seconds(8),
    );
    // A wide safety margin makes the first refresh due at once; the next is a whole `min_refresh_interval` away
    let cfg = ProactiveRefreshConfig {
        safety_margin: Duration::from_secs(30),
        min_refresh_interval: Duration::from_secs(20),
        ..single_refresh_cfg()
    };
    let provider = build_with(&path, &cfg);

    wait_for_access(provider.as_ref(), "short-access").await;
    let deadline = Instant::now() + poll_budget(1);
    loop {
        let raw = std::fs::read_to_string(&path).unwrap();
        if serde_json::from_str::<serde_json::Value>(&raw).unwrap()["oidc"]["refresh_token"]
            == "rt2"
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the rotated refresh token was not saved: {raw}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// An `auth.json` put back from an older backup holds a spent token: once it is rejected the replaced one is tried.
// Refreshes move process-global metrics that other tests assert on
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn rejected_adopted_token_falls_back_to_the_one_it_replaced() {
    let _metrics = lock_metrics();
    let base = spawn_scripted_idp(Arc::new(|rt: &str| match rt {
        "orig-rt" => (
            axum::http::StatusCode::OK,
            serde_json::json!({"access_token": "idp-access", "refresh_token": "idp-rt", "expires_in": 3600}),
        ),
        _ => (
            axum::http::StatusCode::BAD_REQUEST,
            serde_json::json!({"error": "invalid_grant"}),
        ),
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let exp = Utc::now() + chrono::TimeDelta::seconds(8);
    write_entry(&path, &base, "stale-access", "orig-rt", exp);
    let provider = build_for(&path);
    // Restored before the loop first runs
    write_entry(&path, &base, "backup-access", "backup-rt", exp);

    wait_for_access(provider.as_ref(), "idp-access").await;
}

/// A store stopped in the middle of an in-place rewrite still shows the sibling's token.
// Refreshes move process-global metrics that other tests assert on
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn sibling_token_is_seen_in_a_store_half_rewritten_in_place() {
    let _metrics = lock_metrics();
    let base = spawn_scripted_idp(Arc::new(|rt: &str| match rt {
        "sibling-rt" => (
            axum::http::StatusCode::OK,
            serde_json::json!({"access_token": "idp-access", "refresh_token": "idp-rt", "expires_in": 3600}),
        ),
        _ => (
            axum::http::StatusCode::BAD_REQUEST,
            serde_json::json!({"error": "invalid_grant"}),
        ),
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let exp = Utc::now() + chrono::TimeDelta::seconds(8);
    write_entry(&path, &base, "sibling-access", "sibling-rt", exp);
    let record = std::fs::read(&path).unwrap();
    write_entry(&path, &base, "stale-access", "orig-rt", exp);
    let provider = build_for(&path);
    // The old content, then the new one as an appended record (start byte 2, end byte 3)
    let mut torn = std::fs::read(&path).unwrap();
    torn.push(2);
    torn.extend_from_slice(&record);
    torn.push(3);
    std::fs::write(&path, torn).unwrap();

    wait_for_access(provider.as_ref(), "idp-access").await;
}
