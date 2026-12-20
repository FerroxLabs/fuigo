//! Unit tests for [`super::manager::AuthManager`].
//! Extracted from `manager.rs` so the implementation reads top-to-bottom; wired in via `#[path = "manager_tests.rs"] mod tests;` in manager.rs.
use super::*;
use crate::auth::error::RefreshTokenError;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;
fn make_auth(expires_at: Option<DateTime<Utc>>, create_time: DateTime<Utc>) -> FuigoAuth {
    FuigoAuth {
        auth_mode: AuthMode::External,
        create_time,
        user_id: String::new(),
        expires_at,
        ..FuigoAuth::test_default()
    }
}
#[test]
fn expired_within_5min_buffer() {
    let auth = make_auth(Some(Utc::now() + Duration::minutes(4)), Utc::now());
    assert!(is_expired(&auth));
}
#[test]
fn fallback_ttl_when_no_expires_at() {
    let old = Utc::now() - Duration::days(30) + Duration::minutes(4);
    let auth = make_auth(None, old);
    assert!(is_expired(&auth));
    let recent = Utc::now() - Duration::days(29);
    let auth = make_auth(None, recent);
    assert!(!is_expired(&auth));
}
#[tokio::test]
async fn refresh_path_lock_acquire_attaches_the_heartbeat() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let outcome = mgr
        .acquire_refresh_lock_or_adopt(RefreshReason::PreRequest)
        .await
        .expect("uncontended refresh-lock acquire");
    let super::refresh_chain::LockOutcome::Held(guard) = outcome else {
        panic!("an empty auth dir has no sibling token to adopt");
    };
    assert!(
        guard.heartbeat.is_some(),
        "the refresh-path hold must carry the heartbeat that placates old binaries"
    );
}
#[cfg(unix)]
#[tokio::test]
async fn lock_loss_revalidation_adopts_the_sibling_token() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let guard = mgr
        .try_lock_auth_file_async(REFRESH_LOCK_TIMEOUT, lock::Heartbeat::Attach)
        .await
        .into_guard()
        .expect("initial acquire");
    let lock_path = dir.path().join("auth.json.lock");
    std::fs::remove_file(&lock_path).unwrap();
    std::fs::write(&lock_path, b"").unwrap();
    let fresh_disk = FuigoAuth {
        key: "fresh-key-from-sibling".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("new-rt".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    let mut store = AuthStore::new();
    store.insert(scope, fresh_disk);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    let outcome = mgr
        .revalidate_lock_or_reacquire(guard, RefreshReason::PreRequest)
        .await
        .expect("lock-loss revalidation must re-acquire on the live inode");
    let super::refresh_chain::LockOutcome::Adopted(adopted) = outcome else {
        panic!("a sibling token persisted during lock loss must be adopted");
    };
    assert_eq!(adopted.key, "fresh-key-from-sibling");
}
#[test]
fn has_usable_disk_token_reads_disk_independent_of_memory() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    assert!(!mgr.has_usable_disk_token());
    let valid = make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now());
    mgr.persist_and_swap(valid);
    mgr.clear_in_memory();
    assert!(mgr.current().is_none(), "in-memory cleared");
    assert!(
        mgr.has_usable_disk_token(),
        "a valid token on disk is usable even when in-memory is empty"
    );
    let expired = make_auth(Some(Utc::now() - Duration::hours(1)), Utc::now());
    mgr.persist_and_swap(expired);
    mgr.clear_in_memory();
    assert!(
        !mgr.has_usable_disk_token(),
        "an expired token on disk is not usable"
    );
}
#[test]
fn has_usable_token_covers_memory_and_disk() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    assert!(!mgr.has_usable_token(), "nothing in memory or on disk");
    mgr.hot_swap(make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now()));
    assert!(!mgr.has_usable_disk_token(), "disk still empty");
    assert!(mgr.has_usable_token(), "valid in-memory token is usable");
    mgr.persist_and_swap(make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now()));
    mgr.hot_swap(make_auth(Some(Utc::now() - Duration::hours(1)), Utc::now()));
    assert!(mgr.current().is_none(), "in-memory token is expired");
    assert!(mgr.has_usable_token(), "fresh disk token keeps it usable");
    mgr.persist_and_swap(make_auth(Some(Utc::now() - Duration::hours(1)), Utc::now()));
    assert!(
        !mgr.has_usable_token(),
        "expired in memory and on disk is not usable"
    );
}
#[test]
fn auth_scope_is_the_unconfigured_sentinel_by_default() {
    // Fuigo ships with no OAuth provider, so the shipped default has no real
    // scope. This previously asserted a compiled-in xAI issuer and an
    // obfuscated xAI client id, which is exactly what was removed.
    let cfg = FuigoComConfig::default();
    assert_eq!(cfg.auth_scope(), crate::auth::UNCONFIGURED_AUTH_SCOPE);
}

#[test]
fn auth_scope_uses_oauth2_when_configured() {
    let cfg = crate::auth::test_config_with_oauth2();
    let oauth2 = cfg.oauth2.as_ref().expect("configured");
    assert_eq!(
        cfg.auth_scope(),
        format!("{}::{}", oauth2.issuer, oauth2.client_id)
    );
}
#[test]
fn legacy_scope_fallback_reads_old_auth_json() {
    let dir = tempfile::tempdir().unwrap();
    let auth_path = dir.path().join("auth.json");
    let legacy_auth = make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now());
    let mut store = AuthStore::new();
    store.insert(LEGACY_SCOPE.to_string(), legacy_auth);
    write_auth_json(&auth_path, &store).unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let current = mgr.current();
    assert!(current.is_some(), "should fall back to legacy scope key");
    assert_eq!(current.unwrap().key, "test-key");
}
#[test]
fn new_scope_takes_precedence_over_legacy() {
    let dir = tempfile::tempdir().unwrap();
    let auth_path = dir.path().join("auth.json");
    let legacy_auth = FuigoAuth {
        key: "legacy-key".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    let new_auth = FuigoAuth {
        key: "new-key".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mut store = AuthStore::new();
    store.insert(LEGACY_SCOPE.to_string(), legacy_auth);
    store.insert(scope, new_auth);
    write_auth_json(&auth_path, &store).unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let current = mgr.current().expect("should find auth");
    assert_eq!(current.key, "new-key", "new scope should take precedence");
}
/// A token inside the 5-minute early-invalidation buffer must be invisible to `current()` (returns None) but visible to `expired_auth()`.
/// That lets callers attempt a silent refresh.
#[test]
fn near_expiry_token_invisible_to_current_visible_to_expired_auth() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let near_expiry = FuigoAuth {
        key: "near-expiry-key".into(),
        user_id: "user-1".into(),
        email: Some("user@test.com".into()),
        refresh_token: Some("rt-valid".into()),
        expires_at: Some(Utc::now() + Duration::minutes(3)),
        oidc_issuer: Some("https://idp.example.com".into()),
        oidc_client_id: Some("client-1".into()),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(near_expiry);
    assert!(
        mgr.current().is_none(),
        "current() should return None for token within 5-min buffer"
    );
    assert!(
        mgr.is_expired(),
        "is_expired() should be true for token within 5-min buffer"
    );
    let expired = mgr.expired_auth();
    assert!(
        expired.is_some(),
        "expired_auth() should return the near-expiry token"
    );
    assert_eq!(expired.as_ref().unwrap().key, "near-expiry-key");
    assert_eq!(
        expired.as_ref().unwrap().refresh_token.as_deref(),
        Some("rt-valid"),
        "refresh_token must be preserved for silent refresh"
    );
}
#[tokio::test]
async fn update_preserves_other_scope_entries() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg.clone()));
    let external = FuigoAuth {
        key: "external-key".into(),
        auth_mode: AuthMode::External,
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    {
        let mut map = AuthStore::new();
        map.insert("other-scope".into(), external);
        write_auth_json(&dir.path().join("auth.json"), &map).unwrap();
    }
    let new_auth = FuigoAuth {
        key: "oidc-token".into(),
        auth_mode: AuthMode::Oidc,
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    mgr.update(new_auth).await.unwrap();
    let store = read_auth_json(&dir.path().join("auth.json")).unwrap();
    assert!(store.contains_key("other-scope"));
    assert!(store.contains_key(&cfg.auth_scope()));
}
/// Regression: when auth.json contains corrupt JSON, update() must not clobber the file with a single-entry map.
/// Instead it should update in-memory only and leave the file untouched.
#[tokio::test]
async fn update_recovers_from_corrupt_auth_json_by_backing_up_old_file() {
    let dir = tempfile::tempdir().unwrap();
    let auth_path = dir.path().join("auth.json");
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg.clone()));
    let bad_content = b"NOT VALID JSON {{{";
    std::fs::write(&auth_path, bad_content).unwrap();
    let new_auth = FuigoAuth {
        key: "fresh-token".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("fresh-rt".into()),
        user_id: "fresh-user".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    let result = mgr.update(new_auth).await;
    assert!(
        result.is_ok(),
        "update must succeed and persist after corrupt recovery: {result:?}"
    );
    let current = mgr.current();
    assert_eq!(
        current.as_ref().map(|a| a.key.as_str()),
        Some("fresh-token")
    );
    let on_disk_raw = std::fs::read_to_string(&auth_path).unwrap();
    assert!(
        on_disk_raw.contains("fresh-token"),
        "auth.json must contain the new credential after recovery, got: {on_disk_raw}"
    );
    let on_disk: AuthStore =
        serde_json::from_str(&on_disk_raw).expect("auth.json must be valid JSON after recovery");
    assert!(on_disk.contains_key(&cfg.auth_scope()));
    let mut backup_found = None;
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("auth.json.corrupt.") {
            backup_found = Some(entry.path());
            break;
        }
    }
    let backup_path = backup_found.expect("a .corrupt.* backup file must have been created");
    let backup_content = std::fs::read_to_string(&backup_path).unwrap();
    assert!(
        backup_content.contains("NOT VALID JSON"),
        "backup must contain the original corrupt content, got: {backup_content}"
    );
}
/// Regression test: update() must preserve team fields from the OIDC flow when the proxy `/user` response does not include them.
#[tokio::test]
async fn update_preserves_team_fields_when_proxy_omits_them() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg).with_proxy_base_url("http://127.0.0.1:1"));
    let team_auth = FuigoAuth {
        key: "team-token".into(),
        auth_mode: AuthMode::Oidc,
        principal_type: Some("Team".into()),
        principal_id: Some("team-xyz".into()),
        team_id: Some("team-xyz".into()),
        team_name: None,
        team_role: None,
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    let saved = mgr.update(team_auth).await.unwrap();
    assert_eq!(
        saved.principal_type.as_deref(),
        Some("Team"),
        "principal_type must survive proxy fallback"
    );
    assert_eq!(
        saved.principal_id.as_deref(),
        Some("team-xyz"),
        "principal_id must survive proxy fallback"
    );
    assert_eq!(
        saved.team_id.as_deref(),
        Some("team-xyz"),
        "team_id must survive proxy fallback"
    );
    let store = read_auth_json(&dir.path().join("auth.json")).unwrap();
    let on_disk = store.values().next().unwrap();
    assert_eq!(on_disk.principal_type.as_deref(), Some("Team"));
    assert_eq!(on_disk.team_id.as_deref(), Some("team-xyz"));
}
/// Team tokens are stored under the base scope key (same as personal).
/// There is at most one OAuth entry per issuer/client pair.
#[tokio::test]
async fn update_stores_team_token_under_base_scope() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let base_scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg).with_proxy_base_url("http://127.0.0.1:1"));
    let team_auth = FuigoAuth {
        key: "team-token".into(),
        auth_mode: AuthMode::Oidc,
        principal_type: Some("Team".into()),
        principal_id: Some("team-abc".into()),
        team_id: Some("team-abc".into()),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    mgr.update(team_auth).await.unwrap();
    let store = read_auth_json(&dir.path().join("auth.json")).unwrap();
    assert!(
        store.contains_key(&base_scope),
        "team token must be stored under base scope '{}', found keys: {:?}",
        base_scope,
        store.keys().collect::<Vec<_>>()
    );
    assert_eq!(store.get(&base_scope).unwrap().key, "team-token");
}
/// Logging in as personal must evict any existing team token (at most one OAuth session per issuer/client pair).
#[tokio::test]
async fn team_login_then_personal_evicts_team_token() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let base_scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg).with_proxy_base_url("http://127.0.0.1:1"));
    let team_auth = FuigoAuth {
        key: "team-token".into(),
        principal_type: Some("Team".into()),
        principal_id: Some("team-abc".into()),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    mgr.update(team_auth).await.unwrap();
    let personal_auth = FuigoAuth {
        key: "personal-token".into(),
        principal_type: None,
        principal_id: None,
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    mgr.update(personal_auth).await.unwrap();
    let store = read_auth_json(&dir.path().join("auth.json")).unwrap();
    assert_eq!(
        store.len(),
        1,
        "only one OAuth entry should remain, found: {:?}",
        store.keys().collect::<Vec<_>>()
    );
    assert!(store.contains_key(&base_scope));
    assert_eq!(store.get(&base_scope).unwrap().key, "personal-token");
}
/// Regression test: clear() must only remove the current scope, not the legacy scope.
/// Previously, logging in with OAuth would also delete the legacy `https://accounts.x.ai/sign-in` entry from auth.json.
#[test]
fn clear_does_not_remove_legacy_scope() {
    let dir = tempfile::tempdir().unwrap();
    let auth_path = dir.path().join("auth.json");
    let legacy_auth = FuigoAuth {
        key: "legacy-key".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    let oauth_auth = FuigoAuth {
        key: "oauth-key".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mut store = AuthStore::new();
    store.insert(LEGACY_SCOPE.to_string(), legacy_auth);
    store.insert(scope, oauth_auth);
    write_auth_json(&auth_path, &store).unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    mgr.clear().unwrap();
    let on_disk = read_auth_json(&auth_path).unwrap();
    assert!(
        on_disk.contains_key(LEGACY_SCOPE),
        "legacy scope should be preserved after clear()"
    );
    assert!(
        !on_disk.contains_key(&mgr.scope),
        "current scope should be removed after clear()"
    );
}
#[test]
fn is_data_collection_disabled_matrix() {
    let cases: &[(&[&str], bool, bool)] = &[
        (&["BLOCKED_REASON_NO_LOGS"], false, true),
        (&["BLOCKED_REASON_NO_LOGS_MODERATED"], false, true),
        (&[], true, true),
        (&["BLOCKED_REASON_NO_LOGS"], true, true),
        (&[], false, false),
        (
            &["BLOCKED_REASON_BILLING", "BLOCKED_REASON_SUSPENDED"],
            false,
            false,
        ),
        (&["BLOCKED_REASON_BILLING"], true, true),
        (
            &["BLOCKED_REASON_BILLING", "BLOCKED_REASON_NO_LOGS"],
            false,
            true,
        ),
    ];
    for (reasons, opt_out, expected) in cases {
        let auth = FuigoAuth {
            team_blocked_reasons: reasons.iter().map(|s| (*s).into()).collect(),
            coding_data_retention_opt_out: *opt_out,
            ..FuigoAuth::test_default()
        };
        assert_eq!(
            auth.is_data_collection_disabled(),
            *expected,
            "reasons={reasons:?} opt_out={opt_out} expected={expected}",
        );
    }
}
/// Fail directions of the two `AuthManager` collection predicates.
/// `is_data_collection_disabled` fails open on missing credentials, the legacy behavior the telemetry and sync gates share.
/// `allows_data_collection` fails closed: nothing may leave the machine while privacy state is unknown, e.g. after a mid-session `/logout`.
#[test]
fn manager_collection_predicates_fail_directions() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    assert!(!mgr.is_data_collection_disabled());
    assert!(
        !mgr.allows_data_collection(),
        "missing credential must fail closed for collection"
    );
    mgr.hot_swap(FuigoAuth::test_default());
    assert!(!mgr.is_data_collection_disabled());
    assert!(mgr.allows_data_collection());
    mgr.hot_swap(FuigoAuth {
        coding_data_retention_opt_out: true,
        ..FuigoAuth::test_default()
    });
    assert!(mgr.is_data_collection_disabled());
    assert!(!mgr.allows_data_collection());
    mgr.hot_swap(FuigoAuth::test_default());
    assert!(mgr.allows_data_collection(), "precondition");
    mgr.clear_in_memory();
    assert!(
        !mgr.allows_data_collection(),
        "cleared credentials must close the collection gate"
    );
}
#[test]
fn token_fingerprint_matrix() {
    // P70: the auth logs record a fingerprint, never characters of the token (a short token used to be logged whole).
    for input in ["abcdefghijklmnop", "short", "123456789012"] {
        let fp = bearer_fingerprint(input);
        assert!(fp.starts_with("sha256:"), "input={input:?} fp={fp}");
        assert!(
            fp.ends_with(&format!("/len={}", input.chars().count())),
            "input={input:?} fp={fp}"
        );
        assert!(
            !fp.contains(&input[..4]) && !fp.contains(&input[input.len() - 4..]),
            "input={input:?} fp={fp}"
        );
    }
    assert_eq!(bearer_fingerprint(""), "sha256:e3b0/len=0");
}
#[test]
fn hot_swap_updates_in_memory_without_disk() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    assert!(mgr.current().is_none());
    let auth = FuigoAuth {
        key: "swapped".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    mgr.hot_swap(auth);
    assert_eq!(mgr.current().unwrap().key, "swapped");
    assert!(mgr.read_disk_auth().is_none());
}
#[test]
fn try_use_disk_token_accepts_valid_disk_token() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let valid_disk = FuigoAuth {
        key: "valid-disk".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    let result = mgr.try_use_disk_token(Some(&valid_disk), RefreshReason::PreRequest);
    assert_eq!(result.unwrap().key, "valid-disk");
    assert_eq!(mgr.current().unwrap().key, "valid-disk");
}
#[test]
fn try_use_disk_token_rejects_expired_disk_token() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let expired_disk = make_auth(Some(Utc::now() - Duration::hours(1)), Utc::now());
    assert_eq!(
        mgr.try_use_disk_token(Some(&expired_disk), RefreshReason::PreRequest)
            .err(),
        Some(DiskTokenDecline::Expired)
    );
}
#[test]
fn try_use_disk_token_rejects_same_key_on_server_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let auth = FuigoAuth {
        key: "same-key".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    mgr.hot_swap(auth.clone());
    assert_eq!(
        mgr.try_use_disk_token(Some(&auth), RefreshReason::ServerRejected)
            .err(),
        Some(DiskTokenDecline::SameKeyAsRejected)
    );
}
#[test]
fn try_use_disk_token_accepts_different_key_on_server_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let mem_auth = FuigoAuth {
        key: "old-key".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    mgr.hot_swap(mem_auth);
    let disk_auth = FuigoAuth {
        key: "new-key".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    let result = mgr.try_use_disk_token(Some(&disk_auth), RefreshReason::ServerRejected);
    assert_eq!(result.unwrap().key, "new-key");
}
/// Disk lagging memory (`update()` kept a mint after a failed disk write) is not a sibling rotation.
/// A valid disk token minted BEFORE the live in-memory one must not clobber it.
/// On ServerRejected that would restore the very bearer the caller is rejecting.
#[test]
fn try_use_disk_token_skips_disk_token_older_than_memory_mint() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let fresh_mint = FuigoAuth {
        key: "fresh-mint".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    mgr.hot_swap(fresh_mint);
    let lagging_disk = FuigoAuth {
        key: "stale-disk".into(),
        ..make_auth(
            Some(Utc::now() + Duration::minutes(30)),
            Utc::now() - Duration::hours(1),
        )
    };
    for reason in [RefreshReason::PreRequest, RefreshReason::ServerRejected] {
        assert_eq!(
            mgr.try_use_disk_token(Some(&lagging_disk), reason).err(),
            Some(DiskTokenDecline::LaggingMemoryMint),
            "an older disk token must not clobber the in-memory mint ({reason:?})"
        );
        assert_eq!(mgr.current().unwrap().key, "fresh-mint");
    }
}
/// The lagging-mint guard must hold when the in-memory bearer sits inside the early-invalidation buffer.
/// That is the exact state that routes a refresh into the adopt paths.
/// `current()` hides a buffered bearer, so a `current()`-gated guard was skipped in precisely that window.
/// A lagging disk token could then clobber the newest local mint.
#[test]
fn try_use_disk_token_lagging_guard_holds_for_buffered_in_memory_token() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let buffered_mint = FuigoAuth {
        key: "buffered-mint".into(),
        ..make_auth(Some(Utc::now() + Duration::minutes(2)), Utc::now())
    };
    mgr.hot_swap(buffered_mint);
    assert!(mgr.current().is_none(), "bearer is inside the buffer");
    let lagging_disk = FuigoAuth {
        key: "stale-disk".into(),
        ..make_auth(
            Some(Utc::now() + Duration::minutes(30)),
            Utc::now() - Duration::hours(1),
        )
    };
    for reason in [RefreshReason::PreRequest, RefreshReason::ServerRejected] {
        assert_eq!(
            mgr.try_use_disk_token(Some(&lagging_disk), reason).err(),
            Some(DiskTokenDecline::LaggingMemoryMint),
            "a buffered bearer is still the newest mint ({reason:?})"
        );
        assert_eq!(mgr.current_or_expired().unwrap().key, "buffered-mint");
    }
}
/// `pick_up_sibling_token` routes through the shared enforcement point.
/// It refuses a lagging disk token instead of replacing a newer in-memory mint.
/// Previously it checked only expiry and key and wrote state directly.
#[test]
fn pick_up_sibling_token_refuses_lagging_disk_token() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let fresh_mint = FuigoAuth {
        key: "fresh-mint".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    mgr.hot_swap(fresh_mint);
    let lagging_disk = FuigoAuth {
        key: "stale-disk".into(),
        ..make_auth(
            Some(Utc::now() + Duration::minutes(30)),
            Utc::now() - Duration::hours(1),
        )
    };
    let mut store = AuthStore::new();
    store.insert(scope, lagging_disk);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    assert!(
        !mgr.pick_up_sibling_token(),
        "a lagging disk token is not an adoption"
    );
    assert_eq!(mgr.current().unwrap().key, "fresh-mint");
}
/// An expired in-memory token while another process has already refreshed on disk.
/// The manager should pick up the valid disk token via try_use_disk_token instead of attempting its own refresh.
#[tokio::test]
async fn disk_refresh_wins_over_expired_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let expired = FuigoAuth {
        key: "expired-key".into(),
        refresh_token: Some("old-rt".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(expired);
    assert!(mgr.is_expired());
    assert!(mgr.current().is_none());
    let fresh_disk = FuigoAuth {
        key: "fresh-key-from-sibling".into(),
        refresh_token: Some("new-rt".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    let mut store = AuthStore::new();
    store.insert(scope, fresh_disk);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    let _lock = mgr
        .try_lock_auth_file_async(StdDuration::from_secs(1), lock::Heartbeat::Skip)
        .await
        .into_guard();
    assert!(_lock.is_some());
    let disk_auth = mgr.read_disk_auth();
    assert!(disk_auth.is_some());
    assert!(!is_expired(disk_auth.as_ref().unwrap()));
    let result = mgr.try_use_disk_token(disk_auth.as_ref(), RefreshReason::PreRequest);
    assert_eq!(result.unwrap().key, "fresh-key-from-sibling");
    assert_eq!(mgr.current().unwrap().key, "fresh-key-from-sibling");
}
struct CountingRefresher {
    call_count: Arc<AtomicU32>,
    delay: StdDuration,
}
#[async_trait::async_trait]
impl TokenRefresher for CountingRefresher {
    async fn refresh(&self, _reason: RefreshReason) -> crate::auth::refresh::RefreshOutcome {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        let fresh = FuigoAuth {
            key: "fresh-token".into(),
            expires_at: Some(Utc::now() + Duration::hours(1)),
            refresh_token: Some("rt-new".into()),
            ..FuigoAuth::test_default()
        };
        crate::auth::refresh::RefreshOutcome::Success(Box::new(fresh))
    }
}
struct FailingRefresher {
    call_count: Arc<AtomicU32>,
}
#[async_trait::async_trait]
impl TokenRefresher for FailingRefresher {
    async fn refresh(&self, _reason: RefreshReason) -> crate::auth::refresh::RefreshOutcome {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        crate::auth::refresh::RefreshOutcome::permanent(
            crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
            None,
        )
    }
}
/// Record a permanent failure scoped to the auth manager's current (or expired) credential key, mirroring what `refresh_chain` does in production.
fn record_permanent_failure(
    auth_manager: &AuthManager,
    reason: crate::auth::error::RefreshTokenFailedReason,
) {
    let key = auth_manager
        .current()
        .or_else(|| auth_manager.expired_auth())
        .map(|a| a.key)
        .unwrap_or_default();
    auth_manager.record_permanent_failure(key, reason.into());
}
/// A process whose sibling already rotated the token must adopt it BEFORE contending the flock.
/// With the flock held elsewhere for the whole call, `refresh_chain` still returns the sibling token promptly, with no IdP call.
#[tokio::test]
async fn refresh_chain_adopts_sibling_pre_lock_without_flock() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    mgr.hot_swap(FuigoAuth {
        key: "expired-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("old-rt".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    let fresh_disk = FuigoAuth {
        key: "fresh-key-from-sibling".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("new-rt".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    let mut store = AuthStore::new();
    store.insert(scope, fresh_disk);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    let calls = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: calls.clone(),
        delay: StdDuration::ZERO,
    }));
    let _held = mgr
        .try_lock_auth_file_async(REFRESH_LOCK_TIMEOUT, lock::Heartbeat::Attach)
        .await
        .into_guard()
        .expect("uncontended first acquisition");
    let adopted = tokio::time::timeout(
        StdDuration::from_secs(2),
        mgr.refresh_chain(TokenType::OidcSession, RefreshReason::PreRequest),
    )
    .await
    .expect("pre-lock adoption must not wait on the held flock")
    .expect("adoption returns the sibling token");
    assert_eq!(adopted.key, "fresh-key-from-sibling");
    assert_eq!(mgr.current().unwrap().key, "fresh-key-from-sibling");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "a pure adoption must not reach the IdP"
    );
}
/// ServerRejected with the disk token identical to the rejected one must NOT adopt pre-lock.
/// The caller needs a genuinely new credential, so it falls through to a locked mint.
#[tokio::test]
async fn refresh_chain_server_rejected_same_key_skips_pre_lock_adopt() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let rejected = FuigoAuth {
        key: "rejected-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-live".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(rejected.clone());
    let mut store = AuthStore::new();
    store.insert(scope, rejected);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    let calls = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: calls.clone(),
        delay: StdDuration::ZERO,
    }));
    let minted = mgr
        .refresh_chain(TokenType::OidcSession, RefreshReason::ServerRejected)
        .await
        .expect("locked mint");
    assert_eq!(minted.key, "fresh-token");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a same-key disk token must mint under the flock"
    );
}
/// A sibling token inside the expiry buffer is not adoptable: the pre-lock check declines and the chain mints under the flock.
/// Adoption can then never hand back a token the next request would immediately re-refresh.
#[tokio::test]
async fn refresh_chain_pre_lock_adopt_ignores_expired_disk_token() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    mgr.hot_swap(FuigoAuth {
        key: "expired-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("old-rt".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    let buffered_disk = FuigoAuth {
        key: "buffered-sibling-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-buffered".into()),
        expires_at: Some(Utc::now() + Duration::minutes(3)),
        ..FuigoAuth::test_default()
    };
    let mut store = AuthStore::new();
    store.insert(scope, buffered_disk);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    let calls = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: calls.clone(),
        delay: StdDuration::ZERO,
    }));
    let minted = mgr
        .refresh_chain(TokenType::OidcSession, RefreshReason::PreRequest)
        .await
        .expect("locked mint");
    assert_eq!(minted.key, "fresh-token");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a buffered-expired disk token must not be adopted"
    );
}
/// Disk lagging memory must not be "adopted" pre-lock.
/// Here a live mint sits in memory and an older still-valid token sits on disk (`update()`'s disk write failed).
/// `refresh_chain` returns the in-memory mint untouched instead of hot-swapping the older bearer back in.
#[tokio::test]
async fn refresh_chain_pre_lock_adopt_skips_disk_token_older_than_memory() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let lagging_disk = FuigoAuth {
        key: "stale-disk-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-old".into()),
        expires_at: Some(Utc::now() + Duration::minutes(30)),
        create_time: Utc::now() - Duration::hours(1),
        ..FuigoAuth::test_default()
    };
    let mut store = AuthStore::new();
    store.insert(scope, lagging_disk);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    mgr.hot_swap(FuigoAuth {
        key: "fresh-mint-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-new".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    let calls = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: calls.clone(),
        delay: StdDuration::ZERO,
    }));
    let auth = mgr
        .refresh_chain(TokenType::OidcSession, RefreshReason::PreRequest)
        .await
        .expect("in-memory mint is returned");
    assert_eq!(auth.key, "fresh-mint-key");
    assert_eq!(mgr.current().unwrap().key, "fresh-mint-key");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "neither adoption nor a mint may replace the fresher in-memory token"
    );
}
/// Same lagging-disk guard on the only path that reaches it with a live mint.
/// With a valid in-memory token `PreRequest` short-circuits at the recheck, so only `ServerRejected` carries a live mint into `AdoptBeforeLock`.
/// A different-key disk token minted well before the rejected one must not be adopted; the chain mints under the flock instead.
#[tokio::test]
async fn refresh_chain_server_rejected_skips_lagging_disk_token_pre_lock() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let lagging_disk = FuigoAuth {
        key: "stale-disk-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-old".into()),
        expires_at: Some(Utc::now() + Duration::minutes(30)),
        create_time: Utc::now() - Duration::minutes(10),
        ..FuigoAuth::test_default()
    };
    let mut store = AuthStore::new();
    store.insert(scope, lagging_disk);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    mgr.hot_swap(FuigoAuth {
        key: "rejected-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-live".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    let calls = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: calls.clone(),
        delay: StdDuration::ZERO,
    }));
    let minted = mgr
        .refresh_chain(TokenType::OidcSession, RefreshReason::ServerRejected)
        .await
        .expect("locked mint");
    assert_eq!(minted.key, "fresh-token");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a lagging disk token must not be adopted in place of the rejected mint"
    );
}
/// The bounded wrapper returns a transient error at the deadline WITHOUT dropping the mint.
/// The spawned chain finishes afterwards, hot-swaps the minted token, and persists it to disk.
/// The rotated refresh token is never abandoned and siblings can adopt it.
#[tokio::test]
async fn refresh_chain_bounded_times_out_without_dropping_mint() {
    /// Signals just before returning `Success`, so the test can await the mint's completion instead of polling on a scheduler-dependent clock.
    struct SlowSignallingRefresher {
        call_count: Arc<AtomicU32>,
        returning: Arc<tokio::sync::Notify>,
    }
    #[async_trait::async_trait]
    impl TokenRefresher for SlowSignallingRefresher {
        async fn refresh(&self, _reason: RefreshReason) -> crate::auth::refresh::RefreshOutcome {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(StdDuration::from_secs(5)).await;
            let fresh = FuigoAuth {
                key: "fresh-token".into(),
                expires_at: Some(Utc::now() + Duration::hours(1)),
                refresh_token: Some("rt-new".into()),
                ..FuigoAuth::test_default()
            };
            self.returning.notify_one();
            crate::auth::refresh::RefreshOutcome::Success(Box::new(fresh))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "expired-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("old-rt".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    let calls = Arc::new(AtomicU32::new(0));
    let returning = Arc::new(tokio::sync::Notify::new());
    mgr.set_refresher(Arc::new(SlowSignallingRefresher {
        call_count: calls.clone(),
        returning: returning.clone(),
    }));
    let started = Instant::now();
    let result = mgr
        .refresh_chain_bounded(
            TokenType::OidcSession,
            RefreshReason::PreRequest,
            StdDuration::from_millis(250),
        )
        .await;
    let err = result.expect_err("the deadline elapses before the slow mint");
    assert!(err.is_transient(), "the deadline maps to a retryable error");
    assert!(
        err.to_string().contains("bounded refresh deadline elapsed"),
        "timeout arm, not a refresh failure: {err}"
    );
    assert!(
        started.elapsed() < StdDuration::from_secs(5),
        "the caller returns at ~budget, not the refresher's sleep"
    );
    tokio::time::timeout(StdDuration::from_secs(30), returning.notified())
        .await
        .expect("the spawned refresh_chain must run the refresher to completion");
    let deadline = Instant::now() + StdDuration::from_secs(5);
    while mgr.current().map(|a| a.key).as_deref() != Some("fresh-token") {
        assert!(
            Instant::now() < deadline,
            "mint must be hot-swapped after the refresher returns"
        );
        tokio::time::sleep(StdDuration::from_millis(25)).await;
    }
    assert_eq!(
        mgr.read_disk_auth().map(|a| a.key).as_deref(),
        Some("fresh-token"),
        "mint must be persisted for sibling adoption, not only hot-swapped"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "exactly one IdP call: bounded return must not re-mint"
    );
}
/// With `inner == None` but a dead refresh token on disk, the refresher still exchanges that disk RT.
/// The verdict must be keyed on the credential actually tried (the disk RT).
/// Repeated reactive refreshes then short-circuit on it instead of hammering the IdP.
#[tokio::test]
async fn storm_cap_engages_with_empty_inner_and_dead_disk_refresh_token() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let dead = FuigoAuth {
        key: "disk-dead".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-dead".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    let mut store = read_auth_json(&dir.path().join("auth.json")).unwrap_or_default();
    store.insert(scope, dead);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    assert!(mgr.current_or_expired().is_none(), "inner must be empty");
    let calls = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(FailingRefresher {
        call_count: calls.clone(),
    }));
    for _ in 0..5 {
        let _ = mgr
            .refresh_chain(TokenType::OidcSession, RefreshReason::ServerRejected)
            .await;
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "storm cap must hold the IdP to one call even with empty inner + dead disk RT",
    );
}
/// Record/check consistency: in-mem and disk are DIFFERENT stale credentials.
/// The refresher reports the disk key as `tried_key`; `ClientRejected` retains credentials, so the verdict stays scoped to disk.
/// Swapping the in-mem bearer must not re-open the IdP (a verdict mis-keyed to the in-mem bearer would read absent after the swap).
/// The `tried_key == None` fallback (external-binary flow) is covered by `storm_cap_engages_with_empty_inner_and_dead_disk_refresh_token`.
#[tokio::test]
async fn verdict_not_keyed_on_in_mem_bearer() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    mgr.hot_swap(FuigoAuth {
        key: "mem-stale".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-mem".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    let disk = FuigoAuth {
        key: "disk-stale".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-disk".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    let mut store = read_auth_json(&dir.path().join("auth.json")).unwrap_or_default();
    store.insert(scope, disk);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    let calls = Arc::new(AtomicU32::new(0));
    struct TriedKeyClientRejected {
        tried_key: String,
        call_count: Arc<AtomicU32>,
    }
    #[async_trait::async_trait]
    impl TokenRefresher for TriedKeyClientRejected {
        async fn refresh(&self, _reason: RefreshReason) -> crate::auth::refresh::RefreshOutcome {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            crate::auth::refresh::RefreshOutcome::permanent(
                crate::auth::error::RefreshTokenFailedReason::ClientRejected,
                Some(self.tried_key.clone()),
            )
        }
    }
    mgr.set_refresher(Arc::new(TriedKeyClientRejected {
        tried_key: "disk-stale".into(),
        call_count: calls.clone(),
    }));
    let _ = mgr
        .refresh_chain(TokenType::OidcSession, RefreshReason::ServerRejected)
        .await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "first call hits the IdP once"
    );
    assert!(
        mgr.read_disk_auth().is_some(),
        "ClientRejected must retain the disk credential the verdict is keyed on",
    );
    mgr.hot_swap(FuigoAuth {
        key: "mem-stale-2".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-mem-2".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    let _ = mgr
        .refresh_chain(TokenType::OidcSession, RefreshReason::ServerRejected)
        .await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "verdict keyed on the tried disk credential must survive an in-mem swap",
    );
}
/// A refresh that obtains a fresh token but cannot write it to disk must return `Transient` AND still swap the in-memory bearer to the fresh token.
/// That is the "always update in-memory even if the disk write failed" invariant; without it a disk hiccup strands the session.
/// The write is failed deterministically (root-safe) via the path-scoped `inject_write_fault` in `storage.rs`.
/// The auth.json read (file absent) and the file lock still succeed.
#[tokio::test]
async fn refresh_persist_failure_is_transient_but_swaps_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "stale".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    let _fault = crate::auth::storage::inject_write_fault(&dir.path().join("auth.json"));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: Arc::new(AtomicU32::new(0)),
        delay: StdDuration::ZERO,
    }));
    let err = mgr
        .refresh_chain(TokenType::OidcSession, RefreshReason::ServerRejected)
        .await
        .expect_err("persist failure must surface an error");
    assert!(
        matches!(err, AuthError::Refresh(RefreshTokenError::Transient(_))),
        "persist failure must be transient (retryable), got {err:?}",
    );
    assert_eq!(
        mgr.current().map(|a| a.key),
        Some("fresh-token".to_string()),
        "in-memory bearer must hold the fresh token despite the failed disk write",
    );
}
#[tokio::test]
async fn auth_concurrent_refresh_deduplicates() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let expired = FuigoAuth {
        key: "expired-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-old".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(expired);
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: call_count.clone(),
        delay: StdDuration::from_millis(50),
    }));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let m = mgr.clone();
        handles.push(tokio::spawn(async move { m.auth().await }));
    }
    let mut results = Vec::new();
    for h in handles {
        results.push(h.await.unwrap());
    }
    for r in &results {
        assert_eq!(
            r.as_ref().unwrap().key,
            "fresh-token",
            "all tasks must get the fresh token"
        );
    }
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "refresher must be called exactly once despite 4 concurrent callers"
    );
}
#[tokio::test]
async fn auth_permanent_failure_stops_retries() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let expired = FuigoAuth {
        key: "expired-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-old".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(expired);
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(FailingRefresher {
        call_count: call_count.clone(),
    }));
    let err1 = mgr.auth().await.unwrap_err();
    assert!(
        matches!(err1, AuthError::Refresh(RefreshTokenError::Permanent(_))),
        "first call should return PermanentFailure, got: {err1:?}"
    );
    let err2 = mgr.auth().await.unwrap_err();
    assert!(
        matches!(err2, AuthError::Refresh(RefreshTokenError::Permanent(_))),
        "second call should return PermanentFailure, got: {err2:?}"
    );
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "refresher must be called exactly once"
    );
    let valid = FuigoAuth {
        key: "new-valid-key".into(),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(valid);
    assert_eq!(mgr.auth().await.unwrap().key, "new-valid-key");
}
/// auth() re-reads disk via pick_up_sibling_token and returns the sibling-written token when the in-memory token is stale.
#[tokio::test]
async fn auth_legacy_session_picks_up_sibling_disk_token() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    mgr.hot_swap(FuigoAuth {
        key: "stale-oidc".into(),
        auth_mode: AuthMode::Oidc,
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    let fresh = FuigoAuth {
        key: "fresh-from-sibling".into(),
        auth_mode: AuthMode::Oidc,
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    let mut store = AuthStore::new();
    store.insert(scope, fresh);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    let auth = mgr.auth().await.expect("should pick up sibling token");
    assert_eq!(auth.key, "fresh-from-sibling");
}
/// refresh_chain returns TransientFailure when the refresher reports one.
#[tokio::test]
async fn refresh_chain_surfaces_transient_failure() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "expired".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    struct TransientRefresher;
    #[async_trait::async_trait]
    impl TokenRefresher for TransientRefresher {
        async fn refresh(&self, _: RefreshReason) -> crate::auth::refresh::RefreshOutcome {
            crate::auth::refresh::RefreshOutcome::TransientFailure {
                message: "idp timeout".into(),
            }
        }
    }
    mgr.set_refresher(Arc::new(TransientRefresher));
    let err = mgr.auth().await.unwrap_err();
    assert!(
        matches!(err, AuthError::Refresh(RefreshTokenError::Transient(_))),
        "TransientFailure should surface as a transient refresh error, got {err:?}"
    );
}
/// Regression: `current()` and `auth()` must agree on whether an expired API key is usable.
/// Pre-fix, `current()` filtered with `!is_token_expired()` (returning None) while the `auth()` `TokenType::ApiKey` branch cloned the stale entry.
/// The UI saw "logged out" while downstream consumers (trace upload, MCP, embeddings) sent the stale key and hit 401.
#[tokio::test]
async fn auth_returns_expired_api_key_consistently_with_current() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let expired_key = FuigoAuth {
        key: "stale-api-key".into(),
        auth_mode: AuthMode::ApiKey,
        create_time: Utc::now() - Duration::days(60),
        expires_at: None,
        refresh_token: None,
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(expired_key);
    assert!(
        mgr.current().is_none(),
        "current() must hide the expired api_key (matches UI/login state)"
    );
    let err = mgr.auth().await.unwrap_err();
    assert!(
        matches!(err, AuthError::TokenExpiredNoRefresh),
        "auth() must report TokenExpiredNoRefresh for expired api_key, got: {err:?}",
    );
    assert!(
        mgr.get_valid_token().await.is_err(),
        "get_valid_token() must error rather than return the stale key"
    );
    let fresh_key = FuigoAuth {
        key: "fresh-api-key".into(),
        auth_mode: AuthMode::ApiKey,
        create_time: Utc::now(),
        expires_at: None,
        refresh_token: None,
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(fresh_key);
    assert_eq!(
        mgr.current().map(|a| a.key).as_deref(),
        Some("fresh-api-key")
    );
    assert_eq!(
        mgr.get_valid_token().await.ok().as_deref(),
        Some("fresh-api-key")
    );
}
/// Regression: after a permanent refresh failure (e.g. `invalid_grant`), the proactive refresh task must back off.
/// Pre-fix, an expired token with a cached PermanentFailure looped: `sleep_dur=0`, `auth()`, error, repeat.
///
/// Verified by observing the loop's iteration counter directly.
/// A 300ms window tolerates at most a few iterations (one initial failure-recording pass, then back-off).
/// Pre-fix the counter would have been in the thousands.
#[tokio::test]
async fn proactive_refresh_backs_off_on_permanent_failure() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let expired = FuigoAuth {
        key: "expired".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(expired);
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(FailingRefresher {
        call_count: call_count.clone(),
    }));
    let cancel = CancellationToken::new();
    mgr.start_proactive_refresh(cancel.clone());
    tokio::time::sleep(PROACTIVE_MIN_SLEEP + StdDuration::from_millis(500)).await;
    let iterations = mgr.proactive_iteration_count();
    let after_failure = call_count.load(Ordering::SeqCst);
    assert!(
        iterations <= 5,
        "proactive refresh busy-looped after permanent failure: \
         {iterations} iterations (refresher calls: {after_failure})",
    );
    assert!(
        after_failure <= 1,
        "refresher must be invoked at most once before the permanent \
         failure is recorded, got {after_failure} calls"
    );
    assert!(
        mgr.current_or_expired().is_none(),
        "permanent refresh failure must clear credentials",
    );
    assert!(
        mgr.manual_auth_last_emit().is_none(),
        "the proactive background loop must not emit a manual_auth event",
    );
    cancel.cancel();
}
/// Regression: `start_proactive_refresh` must be idempotent.
/// Without the guard a second call on the same `Arc<AuthManager>` would `tokio::spawn` two background tasks racing on the same in-memory state.
///
/// `proactive_iteration_count` is vacuous here: the ApiKey fixture (`expires_at: None`) makes every task sleep for `BACKOFF_INTERVAL` immediately.
/// `proactive_start_count()` is bumped inside the `compare_exchange` success branch, so it reads exactly 1 when the guard fires and N otherwise.
#[tokio::test]
async fn start_proactive_refresh_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let stale_api_key = FuigoAuth {
        key: "stale-api-key".into(),
        auth_mode: AuthMode::ApiKey,
        create_time: Utc::now() - Duration::days(60),
        expires_at: None,
        refresh_token: None,
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(stale_api_key);
    let cancel = CancellationToken::new();
    mgr.start_proactive_refresh(cancel.clone());
    mgr.start_proactive_refresh(cancel.clone());
    mgr.start_proactive_refresh(cancel.clone());
    assert_eq!(
        mgr.proactive_start_count(),
        1,
        "start_proactive_refresh idempotency guard failed; expected exactly \
         1 spawn after 3 calls",
    );
    cancel.cancel();
}
/// Proactive path: a near-expiry OIDC token makes the background task fire refresh_chain(PreRequest), and the consumer sees the fresh token.
#[tokio::test]
async fn proactive_refresh_and_consumer_see_fresh_token_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "soon-to-expire".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-original".into()),
        expires_at: Some(Utc::now() + Duration::seconds(2)),
        ..FuigoAuth::test_default()
    });
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: call_count.clone(),
        delay: StdDuration::from_millis(0),
    }));
    let cancel = CancellationToken::new();
    mgr.start_proactive_refresh(cancel.clone());
    tokio::time::sleep(PROACTIVE_MIN_SLEEP + StdDuration::from_millis(1000)).await;
    assert!(call_count.load(Ordering::SeqCst) >= 1);
    assert_eq!(mgr.get_valid_token().await.unwrap(), "fresh-token");
    cancel.cancel();
}
/// Reactive path: an expired OIDC token goes through try_recover_unauthorized, refresh_chain(ServerRejected), and the refresher.
/// The consumer sees the fresh token.
#[tokio::test]
async fn reactive_401_recovery_produces_fresh_token_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "expired-bearer".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-valid".into()),
        expires_at: Some(Utc::now() - Duration::minutes(10)),
        ..FuigoAuth::test_default()
    });
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: call_count.clone(),
        delay: StdDuration::from_millis(0),
    }));
    assert!(
        mgr.try_recover_unauthorized(crate::auth::recovery::RecoverySource::Background)
            .await
    );
    assert_eq!(call_count.load(Ordering::SeqCst), 1);
    assert_eq!(mgr.get_valid_token().await.unwrap(), "fresh-token");
}
/// A different refresh token on disk with an expired access token: demote to transient so a sibling's still-usable RT is not wiped by permanent clear.
#[tokio::test]
async fn refresh_chain_demotes_when_disk_rt_differs_even_if_at_expired() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let stale = FuigoAuth {
        key: "stale-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-old".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        oidc_issuer: Some("https://issuer.example".into()),
        oidc_client_id: Some("client-1".into()),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(stale);
    let sibling = FuigoAuth {
        key: "sibling-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-new".into()),
        expires_at: Some(Utc::now() - Duration::minutes(30)),
        oidc_issuer: Some("https://issuer.example".into()),
        oidc_client_id: Some("client-1".into()),
        ..FuigoAuth::test_default()
    };
    let mut store = AuthStore::new();
    store.insert(scope, sibling.clone());
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    struct FailingRefresher;
    #[async_trait::async_trait]
    impl crate::auth::refresh::TokenRefresher for FailingRefresher {
        async fn refresh(
            &self,
            _reason: crate::auth::manager::RefreshReason,
        ) -> crate::auth::refresh::RefreshOutcome {
            crate::auth::refresh::RefreshOutcome::permanent(
                crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
                None,
            )
        }
    }
    mgr.set_refresher(Arc::new(FailingRefresher));
    let err = mgr.auth().await.unwrap_err();
    assert!(
        matches!(err, AuthError::Refresh(RefreshTokenError::Transient(_))),
        "disk RT mismatch must demote even when sibling AT is expired, got: {err:?}",
    );
    assert_eq!(
        mgr.read_disk_auth().and_then(|a| a.refresh_token),
        Some("rt-new".into()),
        "sibling RT on disk must not be wiped when AT is only expired",
    );
    assert!(
        mgr.permanent_failure().is_none(),
        "demotion must not record a sticky permanent verdict",
    );
}
/// Regression test for the multi-process logout incident.
///
/// This is the shape `OidcRefresher` actually emits in production: `tried_key` *and* `tried_refresh_token` are both `Some`.
/// The pre-existing demotion tests all built the outcome with `tried_key = None` (the external-binary shape).
/// They passed while the OIDC path was gated behind `tried_key.is_none()` and could never demote.
///
/// Scenario: a sibling rotated the RT while our token exchange was in flight, so the IdP rejected the RT we spent.
/// That is a lost race, not a revoked session: it must demote to transient and leave the sibling's credential on disk untouched.
#[tokio::test]
async fn refresh_chain_demotes_when_attributed_tried_rt_differs_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let tried = FuigoAuth {
        key: "tried-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-spent".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        oidc_issuer: Some("https://issuer.example".into()),
        oidc_client_id: Some("client-1".into()),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(tried.clone());
    let sibling = FuigoAuth {
        key: "sibling-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-successor".into()),
        expires_at: Some(Utc::now() - Duration::minutes(30)),
        oidc_issuer: Some("https://issuer.example".into()),
        oidc_client_id: Some("client-1".into()),
        ..FuigoAuth::test_default()
    };
    let mut store = AuthStore::new();
    store.insert(scope, sibling);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    struct AttributedRejection(FuigoAuth);
    #[async_trait::async_trait]
    impl TokenRefresher for AttributedRejection {
        async fn refresh(
            &self,
            _reason: crate::auth::manager::RefreshReason,
        ) -> crate::auth::refresh::RefreshOutcome {
            crate::auth::refresh::RefreshOutcome::permanent_for(
                crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
                &self.0,
            )
        }
    }
    mgr.set_refresher(Arc::new(AttributedRejection(tried)));
    let err = mgr
        .refresh_chain(TokenType::OidcSession, RefreshReason::PreRequest)
        .await
        .unwrap_err();
    assert!(
        matches!(err, AuthError::Refresh(RefreshTokenError::Transient(_))),
        "a rejected RT that disk has already rotated past is a lost race, \
         not a revoked session; must demote to transient, got: {err:?}",
    );
    assert_eq!(
        mgr.read_disk_auth().and_then(|a| a.refresh_token),
        Some("rt-successor".into()),
        "the sibling's successor RT must survive our rejection",
    );
    assert!(
        mgr.permanent_failure().is_none(),
        "demotion must not record a sticky verdict that locks out every \
         sibling process until the user re-runs `fuigo login`",
    );
}
/// The demotion must *not* fire when disk still holds the very RT that was just rejected.
/// Nobody rotated, the session really is dead, and holding on to a known-revoked credential would loop forever.
#[tokio::test]
async fn refresh_chain_still_discards_when_attributed_tried_rt_matches_disk() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let tried = FuigoAuth {
        key: "only-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-revoked".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        oidc_issuer: Some("https://issuer.example".into()),
        oidc_client_id: Some("client-1".into()),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(tried.clone());
    let mut store = AuthStore::new();
    store.insert(scope, tried.clone());
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    struct AttributedRejection(FuigoAuth);
    #[async_trait::async_trait]
    impl TokenRefresher for AttributedRejection {
        async fn refresh(
            &self,
            _reason: crate::auth::manager::RefreshReason,
        ) -> crate::auth::refresh::RefreshOutcome {
            crate::auth::refresh::RefreshOutcome::permanent_for(
                crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
                &self.0,
            )
        }
    }
    mgr.set_refresher(Arc::new(AttributedRejection(tried)));
    let err = mgr
        .refresh_chain(TokenType::OidcSession, RefreshReason::PreRequest)
        .await
        .unwrap_err();
    assert!(
        matches!(err, AuthError::Refresh(RefreshTokenError::Permanent(_))),
        "an un-rotated rejected RT is a genuinely dead session, got: {err:?}",
    );
    assert!(
        mgr.permanent_failure().is_some(),
        "a genuine revocation must still record a verdict",
    );
}
/// Disk-first invalid_grant must not wipe an untried in-memory successor RT (memory ahead of disk after a failed persist of a successful rotation).
#[tokio::test]
async fn permanent_rtr_clears_only_the_tried_side_when_rts_diverge() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    mgr.hot_swap(FuigoAuth {
        key: "mem-successor".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-new".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        oidc_issuer: Some("https://issuer.example".into()),
        oidc_client_id: Some("client-1".into()),
        ..FuigoAuth::test_default()
    });
    let disk = FuigoAuth {
        key: "disk-predecessor".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-old".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        oidc_issuer: Some("https://issuer.example".into()),
        oidc_client_id: Some("client-1".into()),
        ..FuigoAuth::test_default()
    };
    let mut store = AuthStore::new();
    store.insert(scope, disk);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    let calls = Arc::new(AtomicU32::new(0));
    struct TriedDiskRtr(Arc<AtomicU32>);
    #[async_trait::async_trait]
    impl TokenRefresher for TriedDiskRtr {
        async fn refresh(
            &self,
            _reason: crate::auth::manager::RefreshReason,
        ) -> crate::auth::refresh::RefreshOutcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            crate::auth::refresh::RefreshOutcome::permanent(
                crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
                Some("disk-predecessor".into()),
            )
        }
    }
    mgr.set_refresher(Arc::new(TriedDiskRtr(calls.clone())));
    let err = mgr
        .refresh_chain(TokenType::OidcSession, RefreshReason::ServerRejected)
        .await
        .unwrap_err();
    assert!(
        matches!(err, AuthError::Refresh(RefreshTokenError::Permanent(_))),
        "must surface permanent for the tried disk RT, got: {err:?}",
    );
    assert!(
        mgr.read_disk_auth().is_none(),
        "rejected disk predecessor must be cleared",
    );
    assert_eq!(
        mgr.current_or_expired().and_then(|a| a.refresh_token),
        Some("rt-new".into()),
        "untried in-memory successor RT must not be wiped",
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
/// A permanent verdict that retains credentials (ClientRejected) still graces an AT inside the expiry buffer but valid on the wire.
#[tokio::test]
async fn client_rejected_graces_soft_expired_access_token() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "buffered-at".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(Utc::now() + Duration::seconds(30)),
        oidc_issuer: Some("https://issuer.example".into()),
        oidc_client_id: Some("client-1".into()),
        ..FuigoAuth::test_default()
    });
    struct AlwaysClientRejected;
    #[async_trait::async_trait]
    impl TokenRefresher for AlwaysClientRejected {
        async fn refresh(
            &self,
            _reason: crate::auth::manager::RefreshReason,
        ) -> crate::auth::refresh::RefreshOutcome {
            crate::auth::refresh::RefreshOutcome::permanent(
                crate::auth::error::RefreshTokenFailedReason::ClientRejected,
                Some("buffered-at".into()),
            )
        }
    }
    mgr.set_refresher(Arc::new(AlwaysClientRejected));
    let auth = mgr
        .auth()
        .await
        .expect("retain-path permanent must grace wire-valid AT");
    assert_eq!(auth.key, "buffered-at");
    assert!(
        mgr.current_or_expired().is_some(),
        "ClientRejected must retain credentials",
    );
}
/// Escalated permanent `Other` retains the AT and RT (only RefreshTokenRejected discards).
#[tokio::test]
async fn permanent_other_retains_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let session = FuigoAuth {
        key: "live-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-still-valid".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        oidc_issuer: Some("https://issuer.example".into()),
        oidc_client_id: Some("client-1".into()),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(session.clone());
    let mut store = AuthStore::new();
    store.insert(FuigoComConfig::default().auth_scope(), session);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    struct OtherPermanent;
    #[async_trait::async_trait]
    impl crate::auth::refresh::TokenRefresher for OtherPermanent {
        async fn refresh(
            &self,
            _reason: crate::auth::manager::RefreshReason,
        ) -> crate::auth::refresh::RefreshOutcome {
            crate::auth::refresh::RefreshOutcome::permanent(
                crate::auth::error::RefreshTokenFailedReason::Other,
                Some("live-key".into()),
            )
        }
    }
    mgr.set_refresher(Arc::new(OtherPermanent));
    let err = mgr.auth().await.unwrap_err();
    assert!(
        matches!(err, AuthError::Refresh(RefreshTokenError::Permanent(_))),
        "escalated Other must still surface permanent, got: {err:?}",
    );
    assert!(
        mgr.read_disk_auth().is_some(),
        "Other must not clear disk credentials",
    );
    assert_eq!(
        mgr.current_or_expired().and_then(|a| a.refresh_token),
        Some("rt-still-valid".into()),
        "Other must retain in-memory RT",
    );
}
/// Sticky permanent must not block a different credential key (sibling RT).
#[tokio::test]
async fn sticky_permanent_allows_refresh_when_attempted_key_differs() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    mgr.hot_swap(FuigoAuth {
        key: "dead-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-dead".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    record_permanent_failure(
        &mgr,
        crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
    );
    assert!(mgr.permanent_failure().is_some());
    let sibling = FuigoAuth {
        key: "sibling-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-sibling".into()),
        expires_at: Some(Utc::now() - Duration::minutes(30)),
        oidc_issuer: Some("https://issuer.example".into()),
        oidc_client_id: Some("client-1".into()),
        ..FuigoAuth::test_default()
    };
    let mut store = AuthStore::new();
    store.insert(scope, sibling.clone());
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    mgr.with_inner_write(|inner| *inner = Some(sibling));
    assert!(
        mgr.permanent_failure().is_none(),
        "sticky verdict must not apply to a different credential key",
    );
    let calls = Arc::new(AtomicU32::new(0));
    struct CountingOk(Arc<AtomicU32>);
    #[async_trait::async_trait]
    impl crate::auth::refresh::TokenRefresher for CountingOk {
        async fn refresh(
            &self,
            _reason: crate::auth::manager::RefreshReason,
        ) -> crate::auth::refresh::RefreshOutcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            crate::auth::refresh::RefreshOutcome::Success(Box::new(FuigoAuth {
                key: "fresh-from-sibling-rt".into(),
                auth_mode: AuthMode::Oidc,
                refresh_token: Some("rt-sibling".into()),
                expires_at: Some(Utc::now() + Duration::hours(1)),
                ..FuigoAuth::test_default()
            }))
        }
    }
    mgr.set_refresher(Arc::new(CountingOk(calls.clone())));
    let auth = mgr
        .auth()
        .await
        .expect("sibling key must reach refresh_chain");
    assert_eq!(auth.key, "fresh-from-sibling-rt");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
/// Different disk RT with valid AT: adopt the sibling's token directly.
#[tokio::test]
async fn refresh_chain_demotes_to_transient_when_disk_rt_differs_and_at_valid() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let stale = FuigoAuth {
        key: "stale-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-old".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        oidc_issuer: Some("https://issuer.example".into()),
        oidc_client_id: Some("client-1".into()),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(stale);
    let sibling = FuigoAuth {
        key: "sibling-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-new".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        oidc_issuer: Some("https://issuer.example".into()),
        oidc_client_id: Some("client-1".into()),
        ..FuigoAuth::test_default()
    };
    let mut store = AuthStore::new();
    store.insert(scope, sibling);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    let calls = Arc::new(AtomicU32::new(0));
    struct CountingFailRefresher(Arc<AtomicU32>);
    #[async_trait::async_trait]
    impl crate::auth::refresh::TokenRefresher for CountingFailRefresher {
        async fn refresh(
            &self,
            _reason: crate::auth::manager::RefreshReason,
        ) -> crate::auth::refresh::RefreshOutcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            crate::auth::refresh::RefreshOutcome::permanent(
                crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
                None,
            )
        }
    }
    mgr.set_refresher(Arc::new(CountingFailRefresher(calls.clone())));
    let result = mgr.auth().await;
    assert!(
        result.is_ok(),
        "should adopt valid sibling token: {result:?}"
    );
    assert_eq!(result.unwrap().key, "sibling-key");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "refresher must not be called when disk has a valid token"
    );
}
/// Regression: after `clear()` the verdict must *read as absent*.
/// Nothing drops it explicitly; it is scoped to the cleared credential and reads through as `None` once that credential is gone.
/// Subsequent `auth()` then reports the more useful `NotLoggedIn` rather than the stale `invalid_grant` from the just-cleared session.
#[tokio::test]
async fn permanent_failure_reads_absent_after_clear_so_auth_reports_not_logged_in() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let session = FuigoAuth {
        key: "broken-session".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-revoked".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(session);
    record_permanent_failure(
        &mgr,
        crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
    );
    assert!(mgr.permanent_failure().is_some());
    mgr.clear().unwrap();
    let err = mgr.auth().await.unwrap_err();
    assert!(
        matches!(err, AuthError::NotLoggedIn),
        "auth() after clear() must report NotLoggedIn, got: {err:?}",
    );
    assert!(
        mgr.permanent_failure().is_none(),
        "the credential-scoped verdict must read as absent after clear()",
    );
    let session = FuigoAuth {
        key: "broken-2".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-2".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(session);
    record_permanent_failure(
        &mgr,
        crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
    );
    mgr.clear_in_memory();
    let err = mgr.auth().await.unwrap_err();
    assert!(
        matches!(
            err,
            AuthError::Refresh(RefreshTokenError::Permanent(_)) | AuthError::NotLoggedIn
        ),
        "auth() after clear_in_memory must not re-hit a dead RT, got: {err:?}",
    );
}
/// `PERMANENT_FAILURE_TTL` means "5 *real* minutes", not "5 awake minutes".
/// A recoverable permanent failure cached just before a system suspend must expire while the machine sleeps.
/// The monotonic clock pauses across suspend, so expiry is judged on both clocks (see `ScopedRefreshFailure::recorded_at`).
/// This simulates the suspend by rewinding only the wall-clock arm and asserts the failure no longer short-circuits `auth()` on wake.
#[tokio::test]
async fn permanent_failure_expires_on_wall_clock_across_sleep() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "tok".into(),
        ..FuigoAuth::test_default()
    });
    record_permanent_failure(&mgr, crate::auth::error::RefreshTokenFailedReason::Other);
    assert!(
        mgr.permanent_failure().is_some(),
        "freshly recorded failure must be live on both clocks",
    );
    mgr.force_permanent_failure_wall_aged_out();
    assert!(
        mgr.permanent_failure().is_none(),
        "a slept-through TTL must expire the cached permanent failure on wake",
    );
    assert!(
        !mgr.has_permanent_failure(),
        "has_permanent_failure must agree with permanent_failure()",
    );
}
/// When a user has an OIDC session (auth.json) AND a model with api_key in config.toml, the OIDC token must still be refreshable.
/// auth() checks TokenType (from AuthManager), not the global auth_method_id.
#[tokio::test]
async fn oidc_refresh_not_blocked_by_model_api_key() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let expired_oidc = FuigoAuth {
        key: "expired-session-token".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("valid-rt".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(expired_oidc);
    assert_eq!(mgr.token_type(), TokenType::OidcSession);
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: call_count.clone(),
        delay: StdDuration::from_millis(10),
    }));
    let result = mgr.auth().await;
    assert!(result.is_ok(), "auth() should succeed via OIDC refresh");
    assert_eq!(result.unwrap().key, "fresh-token");
    assert_eq!(call_count.load(Ordering::SeqCst), 1);
}
/// A cached permanent failure backs off (at least BACKOFF_INTERVAL, plus jitter).
#[test]
fn compute_proactive_sleep_permanent_failure_returns_backoff() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let oidc = FuigoAuth {
        key: "x".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(oidc);
    record_permanent_failure(
        &mgr,
        crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
    );
    let sleep = compute_proactive_sleep(&mgr);
    assert!(
        sleep >= BACKOFF_INTERVAL && sleep < BACKOFF_INTERVAL + StdDuration::from_secs(60),
        "expected backoff + jitter, got {sleep:?}"
    );
}
/// Non-refreshable types (LegacySession, ApiKey, None) get BACKOFF_INTERVAL even when expires_at is past.
#[test]
fn compute_proactive_sleep_non_refreshable_returns_backoff() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: Arc::new(AtomicU32::new(0)),
        delay: StdDuration::from_millis(0),
    }));
    mgr.hot_swap(FuigoAuth {
        key: "legacy".into(),
        auth_mode: AuthMode::WebLogin,
        create_time: Utc::now() - Duration::hours(2),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    assert_eq!(mgr.token_type(), TokenType::LegacySession);
    assert_eq!(compute_proactive_sleep(&mgr), BACKOFF_INTERVAL);
    mgr.hot_swap(FuigoAuth {
        key: "api".into(),
        auth_mode: AuthMode::ApiKey,
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    assert_eq!(mgr.token_type(), TokenType::ApiKey);
    assert_eq!(compute_proactive_sleep(&mgr), BACKOFF_INTERVAL);
    mgr.clear_in_memory();
    assert_eq!(mgr.token_type(), TokenType::None);
    assert_eq!(compute_proactive_sleep(&mgr), BACKOFF_INTERVAL);
}
/// A raised sleep gate returns BACKOFF_INTERVAL even for a refreshable token past its expiry.
/// Without this gate `refresh_chain` defers every attempt while the proactive loop spins at `sleep_dur=0` (the busy-loop).
#[test]
fn compute_proactive_sleep_sleep_gated_returns_backoff() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: Arc::new(AtomicU32::new(0)),
        delay: StdDuration::from_millis(0),
    }));
    mgr.hot_swap(FuigoAuth {
        key: "oidc".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    assert_eq!(
        compute_proactive_sleep(&mgr),
        PROACTIVE_MIN_SLEEP,
        "precondition: ungated expired refreshable token yields the floor sleep"
    );
    mgr.set_system_sleep_imminent(true);
    assert_eq!(
        compute_proactive_sleep(&mgr),
        BACKOFF_INTERVAL,
        "sleep gate must back the proactive loop off instead of busy-looping"
    );
}
/// Dark wake returns BACKOFF_INTERVAL while a wire-valid token can still be served.
/// `refresh_chain` defers that case, so the loop must back off rather than spin at `sleep_dur=0` against the deferral.
/// Once nothing usable can be served the deferral stops and so does the backoff; both arms are asserted below.
#[test]
fn compute_proactive_sleep_dark_wake_returns_backoff() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: Arc::new(AtomicU32::new(0)),
        delay: StdDuration::from_millis(0),
    }));
    mgr.hot_swap(FuigoAuth {
        key: "oidc".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(Utc::now() + Duration::minutes(2)),
        ..FuigoAuth::test_default()
    });
    assert_eq!(
        compute_proactive_sleep(&mgr),
        PROACTIVE_MIN_SLEEP,
        "precondition: renewal due outside dark wake yields the floor sleep"
    );
    mgr.set_dark_wake_for_test(true);
    assert_eq!(
        compute_proactive_sleep(&mgr),
        BACKOFF_INTERVAL,
        "dark wake must back the proactive loop off instead of busy-looping"
    );
    mgr.hot_swap(FuigoAuth {
        key: "oidc".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    assert_eq!(
        compute_proactive_sleep(&mgr),
        PROACTIVE_MIN_SLEEP,
        "dark wake must not delay recovery when no usable token can be served"
    );
}
/// With no refresher configured the sleep is BACKOFF_INTERVAL even for refreshable types.
/// This is the startup-race guard.
#[test]
fn compute_proactive_sleep_no_refresher_returns_backoff() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "oidc".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    assert!(mgr.refresher.read().is_none());
    assert_eq!(compute_proactive_sleep(&mgr), BACKOFF_INTERVAL);
}
/// A refreshable type with no `expires_at` gets BACKOFF_INTERVAL (the "external binary that doesn't return expiry" case).
#[test]
fn compute_proactive_sleep_refreshable_no_expiry_returns_backoff() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: Arc::new(AtomicU32::new(0)),
        delay: StdDuration::from_millis(0),
    }));
    mgr.hot_swap(FuigoAuth {
        key: "external".into(),
        auth_mode: AuthMode::External,
        expires_at: None,
        ..FuigoAuth::test_default()
    });
    assert_eq!(mgr.token_type(), TokenType::ExternalBinary);
    assert_eq!(compute_proactive_sleep(&mgr), BACKOFF_INTERVAL);
}
/// A refreshable type with `Some(past)` and gates passing gets the floor sleep.
/// It refreshes on the next pass; the floor keeps the adopt/skip fast paths from spinning.
/// This is the "happy path" the gates don't block.
#[test]
fn compute_proactive_sleep_refreshable_past_expiry_returns_floor() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: Arc::new(AtomicU32::new(0)),
        delay: StdDuration::from_millis(0),
    }));
    mgr.hot_swap(FuigoAuth {
        key: "oidc".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    assert_eq!(mgr.token_type(), TokenType::OidcSession);
    assert_eq!(compute_proactive_sleep(&mgr), PROACTIVE_MIN_SLEEP);
}
/// A refreshable type with `Some(future)` and gates passing sleeps roughly `expires_at - buffer` (positive, at most the delta).
/// A 1-hour horizon and a sane-range assert absorb executor scheduling jitter rather than pinning an exact value.
#[test]
fn compute_proactive_sleep_refreshable_future_expiry_returns_delta() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: Arc::new(AtomicU32::new(0)),
        delay: StdDuration::from_millis(0),
    }));
    let expires_at = Utc::now() + Duration::hours(1);
    mgr.hot_swap(FuigoAuth {
        key: "oidc".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(expires_at),
        ..FuigoAuth::test_default()
    });
    let dur = compute_proactive_sleep(&mgr);
    assert!(
        dur >= StdDuration::from_secs(51 * 60) && dur <= StdDuration::from_secs(59 * 60),
        "expected ~55min, got {dur:?}",
    );
}
/// The `permanent_failure` cache auto-expires after `PERMANENT_FAILURE_TTL`.
/// A misclassified transient IdP error (e.g. `invalid_client` during an OAuth client rotation) then doesn't permanently log the user out.
#[tokio::test]
async fn permanent_failure_expires_after_ttl() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "tok".into(),
        ..FuigoAuth::test_default()
    });
    record_permanent_failure(
        &mgr,
        crate::auth::error::RefreshTokenFailedReason::ClientRejected,
    );
    assert!(
        mgr.permanent_failure().is_some(),
        "freshly recorded failure should be sticky"
    );
    mgr.force_permanent_failure_aged_out();
    assert!(
        mgr.permanent_failure().is_none(),
        "aged-out recoverable failure should auto-expire so a retry can succeed"
    );
    record_permanent_failure(
        &mgr,
        crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
    );
    mgr.force_permanent_failure_aged_out();
    assert!(
        mgr.permanent_failure().is_some(),
        "RefreshTokenRejected must stay sticky past the TTL",
    );
}
/// The sticky verdict is exempt from BOTH TTL clocks: the monotonic arm (awake time) AND the wall arm (real time across a suspend).
/// A revoked refresh token never self-heals with time: re-pinging the IdP with it can only fail again.
/// No amount of aging on either clock may expire the verdict.
/// Only a credential change heals it, the scoped read-through pinned by the `hot_swap` phase below.
/// The sticky/non-sticky split and the wall-clock arm landed separately, so this test pins their intersection.
#[tokio::test]
async fn sticky_verdict_survives_both_clocks_but_not_a_credential_change() {
    if std::time::Instant::now()
        .checked_sub(PERMANENT_FAILURE_TTL + StdDuration::from_secs(1))
        .is_none()
    {
        eprintln!(
            "skipping sticky_verdict_survives_both_clocks: host uptime < PERMANENT_FAILURE_TTL"
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "dead".into(),
        ..FuigoAuth::test_default()
    });
    record_permanent_failure(
        &mgr,
        crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
    );
    mgr.force_permanent_failure_aged_out();
    mgr.force_permanent_failure_wall_aged_out();
    match mgr.permanent_failure() {
        Some(AuthError::Refresh(RefreshTokenError::Permanent(e))) => {
            assert_eq!(
                e.reason,
                crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
                "the surviving verdict must carry the sticky reason",
            )
        }
        other => {
            panic!("sticky verdict must survive both clocks aging out, got {other:?}")
        }
    }
    mgr.hot_swap(FuigoAuth {
        key: "fresh".into(),
        ..FuigoAuth::test_default()
    });
    assert!(
        mgr.permanent_failure().is_none(),
        "stickiness must not outlive the credential it is scoped to",
    );
}
/// The verdict is scoped to the credential that produced it.
/// Swapping in a different credential makes it read through as absent, with no explicit clear.
#[tokio::test]
async fn permanent_failure_is_scoped_to_its_credential() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "dead".into(),
        ..FuigoAuth::test_default()
    });
    record_permanent_failure(
        &mgr,
        crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
    );
    assert!(mgr.permanent_failure().is_some());
    mgr.hot_swap(FuigoAuth {
        key: "fresh".into(),
        ..FuigoAuth::test_default()
    });
    assert!(
        mgr.permanent_failure().is_none(),
        "verdict must not apply to a different credential",
    );
}
/// The verdict is about the *refresh* token.
/// `auth()` must serve a buffer-expired but wire-valid access token despite a permanent verdict on that credential, without consulting the refresher.
/// Once the same credential passes real expiry, the bypass no longer applies and the permanent error surfaces.
#[tokio::test]
async fn auth_serves_wire_valid_token_despite_permanent_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.set_devbox_env_for_test(false);
    mgr.hot_swap(FuigoAuth {
        key: "wire-valid".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-dead".into()),
        expires_at: Some(Utc::now() + Duration::minutes(1)),
        ..FuigoAuth::test_default()
    });
    record_permanent_failure(
        &mgr,
        crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
    );
    assert!(
        mgr.permanent_failure().is_some(),
        "verdict must scope to the live credential",
    );
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: call_count.clone(),
        delay: StdDuration::ZERO,
    }));
    let served = mgr
        .auth()
        .await
        .expect("a wire-valid token must be served despite the verdict");
    assert_eq!(
        served.key, "wire-valid",
        "auth() must return the cached wire-valid bearer",
    );
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        0,
        "the verdict must gate the refresher; serving the cached token is free",
    );
    mgr.hot_swap(FuigoAuth {
        key: "wire-valid".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-dead".into()),
        expires_at: Some(Utc::now() - Duration::minutes(1)),
        ..FuigoAuth::test_default()
    });
    let err = mgr.auth().await.unwrap_err();
    assert!(
        matches!(err, AuthError::Refresh(RefreshTokenError::Permanent(_))),
        "past real expiry the verdict must surface, got: {err:?}",
    );
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        0,
        "the cached verdict must keep short-circuiting the refresher",
    );
}
/// Refresh-failure grace: the in-memory token is in the 5-min early-invalidation buffer AND `refresh_chain` fails.
/// `auth()` returns the cached token if it's still within its real `expires_at`.
/// The user doesn't see a chat-turn failure for an IdP blip during the buffer window.
#[tokio::test]
async fn auth_returns_cached_token_when_refresh_fails_within_real_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg).with_proxy_base_url("http://127.0.0.1:1"));
    let in_buffer = FuigoAuth {
        key: "still-valid-by-idp".into(),
        auth_mode: AuthMode::Oidc,
        create_time: Utc::now() - Duration::minutes(55),
        user_id: "user-42".into(),
        refresh_token: Some("rt".into()),
        expires_at: Some(Utc::now() + Duration::minutes(1)),
        oidc_issuer: Some("http://127.0.0.1:1".into()),
        oidc_client_id: Some("client".into()),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(in_buffer);
    let result = mgr.auth().await.expect("grace should return cached token");
    assert_eq!(
        result.key, "still-valid-by-idp",
        "auth() must return the cached token when refresh fails within real expiry"
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_writes_disk_before_user_enrichment() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "auth::manager::tests::update_writes_disk_before_user_enrichment",
    ) else {
        return;
    };
    let release = Arc::new(tokio::sync::Notify::new());
    let release_for_handler = Arc::clone(&release);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().route(
        "/user",
        axum::routing::get(move || {
            let r = Arc::clone(&release_for_handler);
            async move {
                r.notified().await;
                axum::Json(serde_json::json!({
                    "userId": "enriched-user-id",
                    "email": "enriched@example.com",
                    "teamId": "enriched-team",
                }))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(
        AuthManager::new(dir.path(), cfg)
            .with_proxy_base_url(&front.front(&format!("http://127.0.0.1:{port}"))),
    );
    let new_auth = FuigoAuth {
        key: "rotated-key".into(),
        refresh_token: Some("rotated-rt".into()),
        user_id: String::new(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    let returned = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        mgr.update(new_auth.clone()),
    )
    .await
    .expect("update() must not block on /user")
    .expect("update() must succeed");
    assert_eq!(returned.key, "rotated-key");
    let on_disk_before = read_auth_json(&dir.path().join("auth.json")).unwrap();
    let entry_before = on_disk_before.values().next().expect("entry written");
    assert_eq!(
        entry_before.key, "rotated-key",
        "rotated key must be on disk before /user lands"
    );
    assert_eq!(
        entry_before.refresh_token.as_deref(),
        Some("rotated-rt"),
        "rotated refresh_token must be on disk before /user lands"
    );
    assert_eq!(
        entry_before.team_id, None,
        "enrichment must not have landed yet"
    );
    release.notify_one();
    // Wait for the enrichment task to finish, not for a clock: how fast it lands on a loaded host is not the property.
    wait_enrichments(&mgr, 1).await;
    let auth_path = dir.path().join("auth.json");
    let enriched = read_auth_json(&auth_path)
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone();
    assert!(enriched.team_id.is_some(), "enrichment must land");
    assert_eq!(enriched.key, "rotated-key", "tokens preserved");
    assert_eq!(
        enriched.refresh_token.as_deref(),
        Some("rotated-rt"),
        "refresh_token preserved"
    );
    assert_eq!(enriched.team_id.as_deref(), Some("enriched-team"));
    assert_eq!(enriched.user_id, "enriched-user-id");
    server.abort();
}
/// Arm a one-shot [`enrichment::EnrichmentGate`] on `mgr`; returns (arrived, release).
fn arm_enrichment_gate(
    mgr: &AuthManager,
    point: enrichment::GatePoint,
) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *mgr.enrichment_gate.lock() = Some(enrichment::EnrichmentGate {
        point,
        arrived: arrived_tx,
        release: release_rx,
    });
    (arrived_rx, release_tx)
}

/// Wait (off the runtime) for a gated enrichment to park.
async fn wait_arrived(arrived: std::sync::mpsc::Receiver<()>) {
    tokio::task::spawn_blocking(move || {
        arrived
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("the gated enrichment must reach its gate")
    })
    .await
    .unwrap();
}

/// Wait for `n` spawned enrichments to finish: a completion count, not a clock, so host load only makes this slower.
/// The bound exists only so a lost task fails instead of hanging.
async fn wait_enrichments(mgr: &AuthManager, n: u32) {
    let waited = std::time::Instant::now();
    while mgr.enrichments_finished() < n {
        assert!(
            waited.elapsed() < std::time::Duration::from_secs(120),
            "{n} enrichment tasks must finish (finished {})",
            mgr.enrichments_finished()
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

fn user_info_server_app(delay_ms: u64) -> axum::Router {
    axum::Router::new().route(
        "/user",
        axum::routing::get(move || async move {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            axum::Json(serde_json::json!({
                "userId": "stable-user",
                "email": "user@corp.com",
                "teamId": "team-alpha",
            }))
        }),
    )
}

/// Regression: back-to-back `update()` calls with different `refresh_token`s must converge to the LATEST token on disk.
/// v1's enrichment is parked after it has read the entry and passed every staleness check, just before its write;
/// only then does `update(v2)` run. That is the interleaving that reverted v2: `update`'s callers (the login paths, and
/// this test) did not hold the `auth.json` file lock, so v2 landed inside v1's read-to-write window and v1's write-back
/// restored `key-v1`/`rt-v1` (seen under host load in full-suite runs). Now `update` takes the file lock itself, waits
/// for v1's merge to finish, and then replaces it; v2's own enrichment adds the profile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enrichment_task_preserves_interleaved_token_rotation() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "auth::manager::tests::enrichment_task_preserves_interleaved_token_rotation",
    ) else {
        return;
    };
    // Parks an enrichment holding the process-wide auth-state lock: alone in its own process, so that park can
    // never stall another test's `update` or in-memory write.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        axum::serve(listener, user_info_server_app(50))
            .await
            .unwrap()
    });
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(
        AuthManager::new(dir.path(), cfg)
            .with_proxy_base_url(&front.front(&format!("http://127.0.0.1:{port}"))),
    );
    let auth_v1 = FuigoAuth {
        key: "key-v1".into(),
        refresh_token: Some("rt-v1".into()),
        user_id: "stable-user".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    let auth_v2 = FuigoAuth {
        key: "key-v2".into(),
        refresh_token: Some("rt-v2".into()),
        user_id: "stable-user".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    let (arrived, release) = arm_enrichment_gate(&mgr, enrichment::GatePoint::BeforeWrite);
    mgr.update(auth_v1).await.unwrap();
    wait_arrived(arrived).await;
    // v1's merge has read v1 and is about to write it back. `update(v2)` must not land inside that window: release v1
    // only once v2 is provably blocked on the `auth.json` lock v1 holds (a recorded wait, not a sleep). Without that
    // lock around both the merge and `update`'s read-modify-write, v2 never waits, this wait fails, and so does the test.
    let waits_before = mgr.update_lock_waits();
    let writer = {
        let mgr = Arc::clone(&mgr);
        tokio::spawn(async move { mgr.update(auth_v2).await.unwrap() })
    };
    let waited = std::time::Instant::now();
    while mgr.update_lock_waits() == waits_before {
        assert!(
            waited.elapsed() < std::time::Duration::from_secs(120),
            "update(v2) must block on the auth.json lock held by v1's parked merge"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        !writer.is_finished(),
        "update(v2) must not complete while v1's merge holds the lock"
    );
    release.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(120), writer)
        .await
        .expect("update(v2) must finish once v1's merge is released")
        .unwrap();
    wait_enrichments(&mgr, 2).await;

    let auth_path = dir.path().join("auth.json");
    let final_state = read_auth_json(&auth_path)
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone();
    assert_eq!(
        final_state.refresh_token.as_deref(),
        Some("rt-v2"),
        "v2 refresh_token must survive v1's stale enrichment write"
    );
    assert_eq!(
        final_state.key, "key-v2",
        "v2 access token must survive v1's stale enrichment write"
    );
    assert_eq!(final_state.team_id.as_deref(), Some("team-alpha"));
    assert_eq!(final_state.user_id, "stable-user");
    let in_memory = mgr.current_or_expired().expect("in-memory credential");
    assert_eq!(
        (in_memory.key.as_str(), in_memory.refresh_token.as_deref()),
        ("key-v2", Some("rt-v2")),
        "memory must hold v2 too"
    );
    server.abort();
}
/// An enrichment whose credential was cleared from memory while its `/user` call was in flight must not put it back.
/// The disk still holds the credential (`clear_in_memory` does not touch disk), so the disk check alone passes; only the
/// in-memory check stops the merge from resurrecting a session the process dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enrichment_does_not_resurrect_a_credential_cleared_from_memory() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "auth::manager::tests::enrichment_does_not_resurrect_a_credential_cleared_from_memory",
    ) else {
        return;
    };
    // Parks an enrichment holding the process-wide auth-state lock: alone in its own process, so that park can
    // never stall another test's `update` or in-memory write.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        axum::serve(listener, user_info_server_app(0))
            .await
            .unwrap()
    });
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(
        AuthManager::new(dir.path(), cfg)
            .with_proxy_base_url(&front.front(&format!("http://127.0.0.1:{port}"))),
    );
    let auth = FuigoAuth {
        key: "key-cleared".into(),
        refresh_token: Some("rt-cleared".into()),
        user_id: "stable-user".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    let (arrived, release) = arm_enrichment_gate(&mgr, enrichment::GatePoint::BeforeMerge);
    mgr.update(auth).await.unwrap();
    wait_arrived(arrived).await;
    mgr.clear_in_memory();
    release.send(()).unwrap();
    wait_enrichments(&mgr, 1).await;

    assert!(
        mgr.current_or_expired().is_none(),
        "the merge must not restore a credential cleared from memory"
    );
    let disk = read_auth_json(&dir.path().join("auth.json")).unwrap();
    let entry = disk.values().next().unwrap();
    assert_eq!(
        entry.team_id, None,
        "and must not write its merge to disk either"
    );
    server.abort();
}
/// Regression for the user-switch abort path: disk's `user_id` changes during an in-flight `/user` call.
/// That happens when a different user signs in via a sibling process.
/// The spawned enrichment must abort cleanly rather than overlay a previous user's team/org/profile fields onto the new user's entry.
///
/// Event-driven: the enrichment is parked after its `/user` fetch and before it takes any lock, the intruder entry is
/// written, and only then is the merge released. The test then waits for the enrichment to finish (a completion
/// count, not a clock) and checks the outcome once. No timing assumption about how long `/user` takes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enrichment_aborts_when_disk_user_changes_mid_flight() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "auth::manager::tests::enrichment_aborts_when_disk_user_changes_mid_flight",
    ) else {
        return;
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().route(
        "/user",
        axum::routing::get(|| async {
            axum::Json(serde_json::json!({
                "userId": "fetched-user",
                "email": "fetched@corp.com",
                "teamId": "fetched-team",
            }))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(
        AuthManager::new(dir.path(), cfg.clone())
            .with_proxy_base_url(&front.front(&format!("http://127.0.0.1:{port}"))),
    );
    let initial = FuigoAuth {
        key: "initial-key".into(),
        refresh_token: Some("initial-rt".into()),
        user_id: "fetched-user".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    let (arrived, release) = arm_enrichment_gate(&mgr, enrichment::GatePoint::BeforeMerge);
    mgr.update(initial).await.unwrap();
    // The `/user` reply is in hand and the merge has not started: the intruder lands squarely mid-flight.
    wait_arrived(arrived).await;
    let intruder = FuigoAuth {
        key: "intruder-key".into(),
        refresh_token: Some("intruder-rt".into()),
        user_id: "intruder-user".into(),
        team_id: Some("intruder-team".into()),
        email: Some("intruder@corp.com".into()),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    let mut store = AuthStore::new();
    store.insert(scope.clone(), intruder);
    let auth_path = dir.path().join("auth.json");
    write_auth_json(&auth_path, &store).unwrap();
    release.send(()).unwrap();
    wait_enrichments(&mgr, 1).await;

    let store = read_auth_json(&auth_path).unwrap();
    let entry = store.get(&scope).expect("entry exists");
    assert_eq!(
        entry.user_id, "intruder-user",
        "intruder's user_id must survive aborted enrichment"
    );
    assert_eq!(
        entry.refresh_token.as_deref(),
        Some("intruder-rt"),
        "intruder's refresh_token must survive aborted enrichment"
    );
    assert_eq!(
        entry.key, "intruder-key",
        "intruder's access token must survive aborted enrichment"
    );
    assert_eq!(
        entry.team_id.as_deref(),
        Some("intruder-team"),
        "intruder's team must NOT be overwritten with fetched-team"
    );
    assert_eq!(
        entry.email.as_deref(),
        Some("intruder@corp.com"),
        "intruder's email must NOT be overwritten with fetched@corp.com"
    );
    server.abort();
}
/// Regression: on initial Team-principal login the OIDC flow stamps `auth.user_id = team_id` as a placeholder.
/// Telemetry can then distinguish teams immediately (see `extract_user_info` in `oidc.rs`).
/// The `/user` enrichment returns the *real* user_id and must overlay it onto disk; that is the entire point for Team logins.
/// Comparing `disk.user_id` against `user_info.user_id` treated this legitimate placeholder swap as a concurrent user-switch.
/// That wiped the email, team_name, and org fields.
/// The guard instead compares against the user_id we *wrote* (`auth.user_id`).
/// That matches disk on bootstrap and only diverges when a sibling actually stomped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enrichment_overlays_team_login_placeholder_user_id() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "auth::manager::tests::enrichment_overlays_team_login_placeholder_user_id",
    ) else {
        return;
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().route(
        "/user",
        axum::routing::get(|| async {
            axum::Json(serde_json::json!({
                "userId": "real-user-id",
                "email": "user@corp.com",
                "firstName": "Real",
                "lastName": "User",
                "principalType": "Team",
                "principalId": "team-xyz",
                "teamId": "team-xyz",
                "teamName": "Some Team",
                "teamRole": "MEMBER",
                "organizationId": "org-abc",
                "organizationName": "Some Org",
                "organizationRole": "ORGANIZATION_ROLE_MEMBER",
            }))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(
        AuthManager::new(dir.path(), cfg)
            .with_proxy_base_url(&front.front(&format!("http://127.0.0.1:{port}"))),
    );
    let team_login = FuigoAuth {
        key: "team-key".into(),
        refresh_token: Some("team-rt".into()),
        user_id: "team-xyz".into(),
        email: None,
        first_name: None,
        last_name: None,
        principal_type: Some("Team".into()),
        principal_id: Some("team-xyz".into()),
        team_id: Some("team-xyz".into()),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    mgr.update(team_login).await.unwrap();
    wait_enrichments(&mgr, 1).await;
    let auth_path = dir.path().join("auth.json");
    let enriched = read_auth_json(&auth_path)
        .unwrap()
        .values()
        .next()
        .expect("entry exists")
        .clone();
    assert!(
        enriched.email.is_some(),
        "enrichment must overlay onto Team login"
    );
    assert_eq!(
        enriched.user_id, "real-user-id",
        "team_id placeholder must be replaced by real user_id from /user"
    );
    assert_eq!(enriched.email.as_deref(), Some("user@corp.com"));
    assert_eq!(enriched.first_name.as_deref(), Some("Real"));
    assert_eq!(enriched.last_name.as_deref(), Some("User"));
    assert_eq!(enriched.team_name.as_deref(), Some("Some Team"));
    assert_eq!(enriched.team_role.as_deref(), Some("MEMBER"));
    assert_eq!(enriched.organization_id.as_deref(), Some("org-abc"));
    assert_eq!(enriched.organization_name.as_deref(), Some("Some Org"));
    assert_eq!(
        enriched.organization_role.as_deref(),
        Some("ORGANIZATION_ROLE_MEMBER")
    );
    assert_eq!(enriched.key, "team-key");
    assert_eq!(enriched.refresh_token.as_deref(), Some("team-rt"));
    assert_eq!(enriched.principal_type.as_deref(), Some("Team"));
    assert_eq!(enriched.team_id.as_deref(), Some("team-xyz"));
    server.abort();
}
/// `apply_user_info_enrichment` must NEVER touch the token and provenance fields:
/// `key`, `refresh_token`, `expires_at`, `oidc_issuer`, `oidc_client_id`, `auth_mode`, `create_time`, `has_fuigo_code_access`.
/// The `&mut FuigoAuth` signature enforces this at the type level (you cannot construct a fresh auth from a `UserInfo`; there's no `From` impl).
/// A unit test pins the exact list so a contributor adding a token-like field to both `FuigoAuth` and `UserInfo` is forced to look here.
#[test]
fn apply_user_info_enrichment_preserves_token_fields() {
    let mut disk = FuigoAuth {
        key: "ROT_KEY".into(),
        refresh_token: Some("ROT_RT".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        oidc_issuer: Some("https://issuer.example".into()),
        oidc_client_id: Some("client-xyz".into()),
        auth_mode: AuthMode::Oidc,
        create_time: Utc::now() - Duration::minutes(10),
        has_fuigo_code_access: Some(true),
        user_id: "old-user".into(),
        email: Some("old@corp.com".into()),
        team_id: Some("old-team".into()),
        ..FuigoAuth::test_default()
    };
    let snapshot = disk.clone();
    let user_info = UserInfo {
        user_id: "new-user".into(),
        email: Some("new@corp.com".into()),
        first_name: Some("New".into()),
        last_name: Some("User".into()),
        profile_image_asset_id: None,
        principal_type: None,
        principal_id: None,
        team_id: Some("new-team".into()),
        team_name: Some("New Team".into()),
        team_role: None,
        organization_id: None,
        organization_name: None,
        organization_role: None,
        user_blocked_reason: None,
        team_blocked_reasons: None,
        coding_data_retention_opt_out: None,
        subscription_tier: None,
    };
    apply_user_info_enrichment(&mut disk, user_info);
    assert_eq!(disk.key, snapshot.key);
    assert_eq!(disk.refresh_token, snapshot.refresh_token);
    assert_eq!(disk.expires_at, snapshot.expires_at);
    assert_eq!(disk.oidc_issuer, snapshot.oidc_issuer);
    assert_eq!(disk.oidc_client_id, snapshot.oidc_client_id);
    assert_eq!(disk.auth_mode, snapshot.auth_mode);
    assert_eq!(disk.create_time, snapshot.create_time);
    assert_eq!(disk.has_fuigo_code_access, snapshot.has_fuigo_code_access);
    assert_eq!(disk.user_id, "new-user");
    assert_eq!(disk.email.as_deref(), Some("new@corp.com"));
    assert_eq!(disk.team_id.as_deref(), Some("new-team"));
    assert_eq!(disk.team_name.as_deref(), Some("New Team"));
    assert_eq!(disk.first_name.as_deref(), Some("New"));
}
/// Regression: async provider calls must drive `auth()` so tool requests get refreshed tokens.
#[tokio::test]
#[serial_test::serial]
async fn current_api_key_async_drives_refresh_chain() {
    use fuigo_test_support::EnvGuard;
    use fuigo_tools::types::ApiKeyProvider;
    let _fuigo = EnvGuard::unset("FUIGO_API_KEY");
    let _legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "expired-oidc".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: call_count.clone(),
        delay: StdDuration::from_millis(0),
    }));
    let provider = super::SharedAuthKeyProvider(mgr.clone());
    assert_eq!(provider.current_api_key().as_deref(), Some("expired-oidc"));
    let key = provider.current_api_key_async().await;
    assert_eq!(key.as_deref(), Some("fresh-token"));
    assert_eq!(call_count.load(Ordering::SeqCst), 1);
}
/// Regression: empty or corrupt auth.json must be recoverable on login.
/// Previously the guard in `update()` would skip the disk write on any non-NotFound error, leaving a working in-memory session but a broken file.
#[tokio::test]
async fn update_recovers_from_empty_auth_json() {
    let dir = tempfile::tempdir().unwrap();
    let auth_path = dir.path().join("auth.json");
    let cfg = FuigoComConfig::default();
    std::fs::write(&auth_path, b"").unwrap();
    assert_eq!(std::fs::metadata(&auth_path).unwrap().len(), 0);
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg.clone()));
    let new_auth = FuigoAuth {
        key: "recovered-token".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("recovered-rt".into()),
        user_id: "recovered-user".into(),
        email: Some("user@example.com".into()),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    let result = mgr.update(new_auth.clone()).await;
    assert!(
        result.is_ok(),
        "update must succeed and write to disk: {result:?}"
    );
    let current = mgr.current();
    assert_eq!(
        current.as_ref().map(|a| a.key.as_str()),
        Some("recovered-token")
    );
    let on_disk_raw = std::fs::read_to_string(&auth_path).unwrap();
    assert!(
        !on_disk_raw.is_empty(),
        "auth.json must not be empty after recovery"
    );
    let on_disk: AuthStore =
        serde_json::from_str(&on_disk_raw).expect("auth.json must be valid JSON after recovery");
    assert!(
        on_disk.contains_key(&cfg.auth_scope()),
        "persisted scope must be present"
    );
    assert_eq!(
        on_disk.get(&cfg.auth_scope()).map(|a| a.key.as_str()),
        Some("recovered-token")
    );
}
/// Same as above, but for whitespace-only content.
#[tokio::test]
async fn update_recovers_from_whitespace_only_auth_json() {
    let dir = tempfile::tempdir().unwrap();
    let auth_path = dir.path().join("auth.json");
    let cfg = FuigoComConfig::default();
    std::fs::write(&auth_path, b"  \n\t  ").unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg.clone()));
    let new_auth = FuigoAuth {
        key: "ws-token".into(),
        auth_mode: AuthMode::Oidc,
        user_id: "ws-user".into(),
        ..make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now())
    };
    let result = mgr.update(new_auth).await;
    assert!(
        result.is_ok(),
        "update must succeed for whitespace-only file: {result:?}"
    );
    let on_disk = std::fs::read_to_string(&auth_path).unwrap();
    assert!(on_disk.contains("ws-token"), "credential must be persisted");
}
/// The demotion, and therefore whether a dozen processes keep their credentials, rests entirely on this comparison.
/// Pin its three cases directly rather than only through the refresh chain.
#[test]
fn refresh_token_superseded_needs_a_successor_on_disk() {
    assert!(
        AuthManager::refresh_token_superseded(Some("rt-successor"), "rt-spent"),
        "a different RT on disk is a sibling's successor: demote"
    );
    assert!(
        !AuthManager::refresh_token_superseded(Some("rt-spent"), "rt-spent"),
        "disk still holding the RT the IdP just rejected is a real revocation"
    );
    assert!(
        !AuthManager::refresh_token_superseded(None, "rt-spent"),
        "no RT on disk means there is no successor to fall back to, so the \
         rejection must be honored rather than demoted into a retry loop"
    );
}
/// An expired disk AT with a different RT is still treated as a sibling RT (may still be refreshable; must not be wiped by permanent clear).
#[tokio::test]
async fn sibling_different_rt_with_expired_at_is_still_sibling() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg.clone()));
    let original = FuigoAuth {
        key: "original-at".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-original".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(original);
    let successor = FuigoAuth {
        key: "successor-at".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-successor".into()),
        expires_at: Some(Utc::now() - Duration::minutes(30)),
        ..FuigoAuth::test_default()
    };
    let mut store = AuthStore::new();
    store.insert(cfg.auth_scope(), successor);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    let disk_rt = mgr.read_disk_auth().and_then(|a| a.refresh_token);
    assert!(
        mgr.sibling_has_different_refresh_token(disk_rt.as_deref()),
        "different disk RT must demote even when the sibling AT is expired"
    );
}
/// Valid disk AT with different RT is a live sibling.
#[tokio::test]
async fn sibling_different_rt_with_valid_at_is_treated_as_live() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg.clone()));
    let original = FuigoAuth {
        key: "original-at".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-original".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(original);
    let sibling = FuigoAuth {
        key: "sibling-at".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-sibling".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    let mut store = AuthStore::new();
    store.insert(cfg.auth_scope(), sibling);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    let disk_rt = mgr.read_disk_auth().and_then(|a| a.refresh_token);
    assert!(
        mgr.sibling_has_different_refresh_token(disk_rt.as_deref()),
        "valid disk token with different RT must be treated as live sibling"
    );
}
/// Regression: refresh_chain(ServerRejected) must bypass the "double-check" early return when the in-memory token is still valid (not expired).
/// Without this, a JWT that is time-valid but missing a subscription claim (post-purchase) is returned as-is and the IdP is never contacted.
#[tokio::test]
async fn refresh_chain_server_rejected_bypasses_valid_token_double_check() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let valid_but_rejected = FuigoAuth {
        key: "pre-subscription-jwt".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-original".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(valid_but_rejected);
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: call_count.clone(),
        delay: StdDuration::from_millis(0),
    }));
    assert_eq!(mgr.current().unwrap().key, "pre-subscription-jwt");
    let result = mgr
        .refresh_chain(
            crate::auth::token_type::TokenType::OidcSession,
            RefreshReason::ServerRejected,
        )
        .await;
    assert_eq!(
        result.unwrap().key,
        "fresh-token",
        "refresh_chain(ServerRejected) must contact the IdP even with a valid token"
    );
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "refresher must be called exactly once"
    );
    assert_eq!(
        mgr.current().unwrap().key,
        "fresh-token",
        "in-memory token must be updated to the refreshed one"
    );
}
/// Two tasks both get 401 and call refresh_chain(ServerRejected) concurrently.
/// The second caller must return the already-refreshed token without contacting the IdP again.
/// This prevents the double-refresh race where the second caller sends a rotated refresh token and gets invalid_grant.
#[tokio::test]
async fn refresh_chain_server_rejected_concurrent_skips_redundant_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let rejected = FuigoAuth {
        key: "rejected-jwt".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-old".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(rejected);
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: call_count.clone(),
        delay: StdDuration::from_millis(50),
    }));
    let mgr1 = mgr.clone();
    let mgr2 = mgr.clone();
    let (r1, r2) = tokio::join!(
        mgr1.refresh_chain(
            crate::auth::token_type::TokenType::OidcSession,
            RefreshReason::ServerRejected,
        ),
        mgr2.refresh_chain(
            crate::auth::token_type::TokenType::OidcSession,
            RefreshReason::ServerRejected,
        ),
    );
    assert_eq!(r1.unwrap().key, "fresh-token");
    assert_eq!(r2.unwrap().key, "fresh-token");
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "refresher must be called exactly once; second caller should \
         return the already-refreshed token via the double-check guard"
    );
}
/// Counterpart: refresh_chain(PreRequest) with a valid token must short-circuit and NOT call the refresher.
#[tokio::test]
async fn refresh_chain_pre_request_short_circuits_on_valid_token() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let valid = FuigoAuth {
        key: "still-good".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(valid);
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: call_count.clone(),
        delay: StdDuration::from_millis(0),
    }));
    let result = mgr
        .refresh_chain(
            crate::auth::token_type::TokenType::OidcSession,
            RefreshReason::PreRequest,
        )
        .await;
    assert_eq!(result.unwrap().key, "still-good");
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        0,
        "PreRequest must NOT call refresher when token is valid"
    );
}
/// Axum `/user` stub serving `body`; rejects requests missing `Bearer {token}`.
async fn spawn_user_stub(token: &'static str, body: &'static str) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().route(
        "/user",
        axum::routing::get(move |headers: axum::http::HeaderMap| async move {
            let authz = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if authz != format!("Bearer {token}") {
                return Err(axum::http::StatusCode::UNAUTHORIZED);
            }
            Ok(([("content-type", "application/json")], body))
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://127.0.0.1:{port}")
}
#[tokio::test]
async fn enrich_auth_inline_populates_zdr_flags() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "auth::manager::tests::enrich_auth_inline_populates_zdr_flags",
    ) else {
        return;
    };
    let body = r#"{"userId":"u-1","teamBlockedReasons":["BLOCKED_REASON_NO_LOGS"],"codingDataRetentionOptOut":true}"#;
    let base = spawn_user_stub("tok", body).await;
    let dir = tempfile::tempdir().unwrap();
    let mgr = AuthManager::new(dir.path(), FuigoComConfig::default())
        .with_proxy_base_url(&front.front(&base));
    let mut auth = FuigoAuth {
        key: "tok".into(),
        ..FuigoAuth::test_default()
    };
    assert!(!auth.is_data_collection_disabled(), "precondition");
    mgr.enrich_auth_inline(&mut auth).await;
    assert!(auth.is_zdr_team(), "team_blocked_reasons must be merged");
    assert!(auth.coding_data_retention_opt_out);
    assert_eq!(auth.user_id, "u-1");
}
#[tokio::test]
async fn enrich_auth_inline_keeps_fields_absent_from_response() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "auth::manager::tests::enrich_auth_inline_keeps_fields_absent_from_response",
    ) else {
        return;
    };
    let body = r#"{"userId":"u-1","teamBlockedReasons":["BLOCKED_REASON_NO_LOGS_MODERATED"]}"#;
    let base = spawn_user_stub("tok", body).await;
    let dir = tempfile::tempdir().unwrap();
    let mgr = AuthManager::new(dir.path(), FuigoComConfig::default())
        .with_proxy_base_url(&front.front(&base));
    let mut auth = FuigoAuth {
        key: "tok".into(),
        principal_type: Some("Team".into()),
        principal_id: Some("team-1".into()),
        ..FuigoAuth::test_default()
    };
    mgr.enrich_auth_inline(&mut auth).await;
    assert_eq!(auth.user_id, "u-1");
    assert_eq!(auth.principal_type.as_deref(), Some("Team"));
    assert_eq!(auth.principal_id.as_deref(), Some("team-1"));
    assert!(auth.is_zdr_team());
    assert!(
        !auth.coding_data_retention_opt_out,
        "absent field stays unchanged"
    );
}
#[tokio::test]
async fn enrich_auth_inline_unreachable_server_leaves_auth_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mgr = AuthManager::new(dir.path(), FuigoComConfig::default())
        .with_proxy_base_url(&format!("http://127.0.0.1:{port}"));
    let mut auth = FuigoAuth {
        key: "tok".into(),
        ..FuigoAuth::test_default()
    };
    let before = auth.clone();
    mgr.enrich_auth_inline(&mut auth).await;
    assert_eq!(auth.user_id, before.user_id);
    assert!(!auth.is_data_collection_disabled());
}
/// `jsonwebtoken` needs a process-level CryptoProvider; tests that encode JWTs can't rely on another test having installed it first.
fn ensure_crypto_provider() {
    let _ = jsonwebtoken::crypto::rust_crypto::DEFAULT_PROVIDER.install_default();
}
/// A signed (HS256) access token carrying a `Team` principal, matching the shape `peek_access_token_principal` extracts in production.
fn team_jwt(principal_id: &str) -> String {
    ensure_crypto_provider();
    crate::auth::jwt::ensure_jwt_crypto_provider();
    jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
        &serde_json::json!({
            "sub": "user-1",
            "principal_type": "Team",
            "principal_id": principal_id,
            "exp": 9999999999u64,
        }),
        &jsonwebtoken::EncodingKey::from_secret(b"test-secret").expect("non-empty hmac key"),
    )
    .unwrap()
}
/// An access token carrying `principal_id` but NO `principal_type`.
fn principal_id_only_jwt(principal_id: &str) -> String {
    ensure_crypto_provider();
    crate::auth::jwt::ensure_jwt_crypto_provider();
    jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
        &serde_json::json!({
            "sub": "user-1",
            "principal_id": principal_id,
            "exp": 9999999999u64,
        }),
        &jsonwebtoken::EncodingKey::from_secret(b"test-secret").expect("non-empty hmac key"),
    )
    .unwrap()
}
fn pinned_cfg(team: &str) -> FuigoComConfig {
    FuigoComConfig {
        force_login_team_uuid: Some(crate::auth::config::ForceLoginTeam::Single(
            team.to_string(),
        )),
        ..FuigoComConfig::default()
    }
}
/// A valid, non-expired OIDC session whose access token carries `principal_id`.
fn oidc_session_for_team(principal_id: &str) -> FuigoAuth {
    FuigoAuth {
        key: team_jwt(principal_id),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        oidc_issuer: Some(crate::auth::GROK_OAUTH2_ISSUER.to_string()),
        oidc_client_id: Some("client".into()),
        ..FuigoAuth::test_default()
    }
}
/// The repro: a wrong-team session persisted to disk (e.g. logged in before the pin was deployed).
/// It must be cleared at construction, not silently loaded.
#[test]
fn new_clears_wrong_team_token_loaded_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pinned_cfg("team-good");
    let scope = cfg.auth_scope();
    let mut store = AuthStore::new();
    store.insert(scope, oidc_session_for_team("team-wrong"));
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    assert!(mgr.current().is_none(), "wrong-team token must be hidden");
    assert!(
        mgr.current_or_expired().is_none(),
        "wrong-team token must be cleared from memory, not just hidden"
    );
    assert!(
        read_auth_json(&dir.path().join("auth.json"))
            .unwrap()
            .is_empty(),
        "wrong-team auth.json must be cleared so the next launch re-logs in"
    );
}
/// A matching-team session on disk is loaded normally (no false positive).
#[test]
fn new_keeps_matching_team_token_loaded_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pinned_cfg("team-good");
    let scope = cfg.auth_scope();
    let tok = oidc_session_for_team("team-good");
    let mut store = AuthStore::new();
    store.insert(scope, tok.clone());
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    assert_eq!(mgr.current().map(|a| a.key), Some(tok.key));
    assert!(dir.path().join("auth.json").exists());
}
/// `auth()` (the wire-bound chokepoint used by pager / MCP / `try_ensure_fresh_auth`) rejects and clears a wrong-team cached token.
#[tokio::test]
async fn auth_rejects_and_clears_wrong_team_cached_token() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), pinned_cfg("team-good")));
    mgr.hot_swap(oidc_session_for_team("team-wrong"));
    assert!(mgr.current().is_none(), "sync read must hide the token");
    let err = mgr.auth().await.unwrap_err();
    assert!(
        matches!(err, AuthError::PinnedTeamMismatch { .. }),
        "auth() must surface the policy violation, got {err:?}"
    );
    assert!(
        mgr.current_or_expired().is_none(),
        "auth() must clear the violating session"
    );
}
/// A matching-team cached token flows through `auth()` unchanged.
#[tokio::test]
async fn auth_accepts_matching_team_cached_token() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), pinned_cfg("team-good")));
    let tok = oidc_session_for_team("team-good");
    mgr.hot_swap(tok.clone());
    assert_eq!(mgr.current().map(|a| a.key.clone()), Some(tok.key.clone()));
    assert_eq!(mgr.auth().await.unwrap().key, tok.key);
}
/// No pin configured: any team is accepted (the enforcement is opt-in and must not affect default deployments).
#[tokio::test]
async fn no_pin_accepts_any_team_cached_token() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let tok = oidc_session_for_team("team-anything");
    mgr.hot_swap(tok.clone());
    assert_eq!(mgr.current().map(|a| a.key.clone()), Some(tok.key.clone()));
    assert_eq!(mgr.auth().await.unwrap().key, tok.key);
}
/// A token that silently refreshes into a wrong-team principal is rejected by `auth()`.
/// The wrapper gates refresh results, not just the cached fast path.
#[tokio::test]
async fn auth_rejects_token_refreshed_into_wrong_team() {
    struct WrongTeamRefresher {
        jwt: String,
    }
    #[async_trait::async_trait]
    impl TokenRefresher for WrongTeamRefresher {
        async fn refresh(&self, _reason: RefreshReason) -> crate::auth::refresh::RefreshOutcome {
            crate::auth::refresh::RefreshOutcome::Success(Box::new(FuigoAuth {
                key: self.jwt.clone(),
                auth_mode: AuthMode::Oidc,
                refresh_token: Some("rt-new".into()),
                expires_at: Some(Utc::now() + Duration::hours(1)),
                ..FuigoAuth::test_default()
            }))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), pinned_cfg("team-good")));
    mgr.hot_swap(FuigoAuth {
        expires_at: Some(Utc::now() - Duration::minutes(10)),
        ..oidc_session_for_team("team-good")
    });
    mgr.set_refresher(Arc::new(WrongTeamRefresher {
        jwt: team_jwt("team-wrong"),
    }));
    let err = mgr.auth().await.unwrap_err();
    assert!(
        matches!(err, AuthError::PinnedTeamMismatch { .. }),
        "refreshed wrong-team token must be rejected, got {err:?}"
    );
}
/// A sibling-written wrong-team token picked up by `force_reload_from_disk` (relay reconnect) is cleared, not just hidden.
#[test]
fn force_reload_clears_wrong_team_token() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pinned_cfg("team-good");
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let mut store = AuthStore::new();
    store.insert(scope, oidc_session_for_team("team-wrong"));
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    mgr.force_reload_from_disk();
    assert!(
        mgr.current_or_expired().is_none(),
        "reloaded wrong-team token must be cleared, not just hidden"
    );
    assert!(
        read_auth_json(&dir.path().join("auth.json"))
            .unwrap()
            .is_empty(),
        "force_reload must clear auth.json on a pin violation"
    );
}
/// A real incident in miniature: a live in-memory OIDC session (RT present, no permanent_failure) while `auth.json` transiently reads as missing.
/// E.g. the first read right after wake-from-sleep resolves the path to `ENOENT`.
/// The refresh token may exist nowhere else, so the reload must RETAIN it, not discard it.
/// The discard previously cascaded: 401, reactive refresh, suspend straddle, invalid_grant.
#[test]
fn force_reload_retains_live_rt_on_transient_file_missing() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let session = FuigoAuth {
        key: "live-session".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("live-rt".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(session);
    assert!(mgr.permanent_failure().is_none());
    assert!(mgr.read_disk_auth().is_none());
    mgr.force_reload_from_disk_with(RELOAD_RETRY_TRIES, StdDuration::ZERO);
    let retained = mgr.current_or_expired();
    assert!(
        retained.is_some(),
        "a live RT must NOT be discarded on a transient FileMissing",
    );
    let retained = retained.unwrap();
    assert_eq!(retained.key, "live-session");
    assert_eq!(retained.refresh_token.as_deref(), Some("live-rt"));
}
/// Contrast with the retain case: once a `permanent_failure` is cached the RT is known-dead.
/// A persistent FileMissing must drop it (and clear the permanent_failure with it) so the next request reports `NotLoggedIn`.
#[tokio::test]
async fn force_reload_drops_rt_when_permanent_failure_set() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let session = FuigoAuth {
        key: "broken".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-revoked".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(session);
    record_permanent_failure(
        &mgr,
        crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
    );
    assert!(mgr.permanent_failure().is_some());
    mgr.force_reload_from_disk_with(RELOAD_RETRY_TRIES, StdDuration::ZERO);
    assert!(
        mgr.current_or_expired().is_none(),
        "a known-dead RT (permanent_failure set) must be dropped",
    );
    assert!(
        mgr.permanent_failure().is_none(),
        "dropping creds must clear the cached permanent_failure",
    );
    assert!(matches!(
        mgr.auth().await.unwrap_err(),
        AuthError::NotLoggedIn
    ));
}
/// A readable `auth.json` that lacks our scope is the trustworthy "logged out / scope removed" signal (distinct from a missing file).
/// The in-memory credentials are dropped even though an RT is present.
#[test]
fn force_reload_drops_creds_on_entry_missing() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let session = FuigoAuth {
        key: "live-session".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("live-rt".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(session);
    let mut store = AuthStore::new();
    store.insert(
        "https://example.invalid::nobody".to_string(),
        make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now()),
    );
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    mgr.force_reload_from_disk_with(RELOAD_RETRY_TRIES, StdDuration::ZERO);
    assert!(
        mgr.current_or_expired().is_none(),
        "scope absent on a readable auth.json is a real logout -> drop",
    );
}
/// When disk holds a fresh token for our scope, the reload adopts it on the first read (no retry); the healthy path is unchanged.
#[test]
fn force_reload_adopts_fresh_disk_token() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = FuigoComConfig::default();
    let scope = cfg.auth_scope();
    let mgr = Arc::new(AuthManager::new(dir.path(), cfg));
    let expired = FuigoAuth {
        key: "stale".into(),
        refresh_token: Some("old-rt".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(expired);
    let fresh = FuigoAuth {
        key: "fresh-from-disk".into(),
        refresh_token: Some("new-rt".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    let mut store = AuthStore::new();
    store.insert(scope, fresh);
    write_auth_json(&dir.path().join("auth.json"), &store).unwrap();
    mgr.force_reload_from_disk_with(RELOAD_RETRY_TRIES, StdDuration::ZERO);
    assert_eq!(mgr.current().unwrap().key, "fresh-from-disk");
}
/// A token carrying `principal_id` without `principal_type` is matched on the id alone: the pinned team is accepted, not falsely rejected.
#[tokio::test]
async fn pin_matches_principal_id_without_principal_type() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), pinned_cfg("team-good")));
    mgr.hot_swap(FuigoAuth {
        key: principal_id_only_jwt("team-good"),
        auth_mode: AuthMode::Oidc,
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    assert!(
        mgr.current().is_some(),
        "matching team id must be accepted even without principal_type"
    );
    assert!(mgr.auth().await.is_ok());
}
/// A cached `AuthMode::ApiKey` session is rejected under the kill switch (here implied by a team pin), and honored when it's off.
#[tokio::test]
async fn cached_api_key_session_rejected_when_api_key_auth_disabled() {
    let api_key_session = || FuigoAuth {
        key: "fuigo-cached-key".into(),
        auth_mode: AuthMode::ApiKey,
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), pinned_cfg("team-good")));
    mgr.hot_swap(api_key_session());
    assert!(
        mgr.current().is_none(),
        "cached api-key session must be hidden under the kill switch"
    );
    assert!(
        matches!(mgr.auth().await, Err(AuthError::ApiKeyAuthDisabled)),
        "auth() must reject a cached api-key session under the kill switch"
    );
    let dir2 = tempfile::tempdir().unwrap();
    let mgr2 = Arc::new(AuthManager::new(dir2.path(), FuigoComConfig::default()));
    mgr2.hot_swap(api_key_session());
    assert_eq!(
        mgr2.current().map(|a| a.key),
        Some("fuigo-cached-key".to_string()),
        "api-key session must work normally when the switch is off"
    );
}
#[tokio::test]
async fn shared_api_key_provider_resolves_live_bearer() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let auth = FuigoAuth {
        key: "shared-provider-token".into(),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        create_time: Utc::now(),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(auth);
    let provider = shared_api_key_provider(mgr.clone());
    assert_eq!(
        provider.current_api_key(),
        Some("shared-provider-token".to_string()),
        "shared_api_key_provider must expose the live bearer to out-of-crate consumers"
    );
    assert_eq!(
        provider.current_api_key_async().await,
        Some("shared-provider-token".to_string()),
        "async accessor must resolve the current bearer for a fresh token"
    );
    let rotated = FuigoAuth {
        key: "rotated-token".into(),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        create_time: Utc::now(),
        ..FuigoAuth::test_default()
    };
    mgr.hot_swap(rotated);
    assert_eq!(
        provider.current_api_key(),
        Some("rotated-token".to_string()),
        "provider must follow the manager's refresh chain rather than snapshot at startup"
    );
}
/// With no OAuth session, voice/tools fall back to env or the auth.json `fuigo::api_key`.
#[tokio::test]
#[serial_test::serial]
async fn shared_api_key_provider_static_fallthrough() {
    use fuigo_test_support::EnvGuard;
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let provider = shared_api_key_provider(mgr.clone());
    {
        let _legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
        let _key = EnvGuard::set("FUIGO_API_KEY", "env-only-key");
        assert_eq!(
            provider.current_api_key_async().await.as_deref(),
            Some("env-only-key")
        );
    }
    {
        let _fuigo = EnvGuard::unset("FUIGO_API_KEY");
        let _legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
        crate::auth::store_api_key(dir.path(), "disk-api-key").unwrap();
        assert_eq!(
            provider.current_api_key_async().await.as_deref(),
            Some("disk-api-key")
        );
    }
    {
        let _key = EnvGuard::set("FUIGO_API_KEY", "env-should-lose");
        mgr.hot_swap(FuigoAuth {
            key: "session-bearer".into(),
            expires_at: Some(Utc::now() + Duration::hours(1)),
            create_time: Utc::now(),
            ..FuigoAuth::test_default()
        });
        assert_eq!(
            provider.current_api_key_async().await.as_deref(),
            Some("session-bearer")
        );
    }
}
#[tokio::test]
#[serial_test::serial]
async fn shared_api_key_provider_kill_switch_blocks_static() {
    use fuigo_test_support::EnvGuard;
    let _key = EnvGuard::set("FUIGO_API_KEY", "blocked");
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(
        dir.path(),
        FuigoComConfig {
            disable_api_key_auth: Some(true),
            ..FuigoComConfig::default()
        },
    ));
    assert_eq!(
        shared_api_key_provider(mgr).current_api_key_async().await,
        None
    );
}
#[tokio::test]
#[serial_test::serial]
async fn shared_api_key_provider_oidc_preferred_blocks_static() {
    use fuigo_test_support::EnvGuard;
    let _key = EnvGuard::set("FUIGO_API_KEY", "should-not-use");
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(
        dir.path(),
        FuigoComConfig {
            preferred_method: Some(crate::auth::PreferredAuthMethod::Oidc),
            ..FuigoComConfig::default()
        },
    ));
    assert_eq!(
        shared_api_key_provider(mgr).current_api_key_async().await,
        None
    );
}
/// preferred_method=api_key: leftover session must not beat static API key.
#[tokio::test]
#[serial_test::serial]
async fn shared_api_key_provider_api_key_preferred_skips_session() {
    use fuigo_test_support::EnvGuard;
    let _legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let _key = EnvGuard::set("FUIGO_API_KEY", "static-preferred");
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(
        dir.path(),
        FuigoComConfig {
            preferred_method: Some(crate::auth::PreferredAuthMethod::ApiKey),
            ..FuigoComConfig::default()
        },
    ));
    mgr.hot_swap(FuigoAuth {
        key: "leftover-oidc".into(),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        create_time: Utc::now(),
        ..FuigoAuth::test_default()
    });
    assert_eq!(
        shared_api_key_provider(mgr)
            .current_api_key_async()
            .await
            .as_deref(),
        Some("static-preferred")
    );
}
/// Expired OAuth must not block static fallthrough on the sync path.
#[tokio::test]
#[serial_test::serial]
async fn shared_api_key_provider_sync_falls_through_when_session_expired() {
    use fuigo_test_support::EnvGuard;
    let _legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let _key = EnvGuard::set("FUIGO_API_KEY", "static-after-expiry");
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "expired-oidc".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    let provider = shared_api_key_provider(mgr);
    assert_eq!(
        provider.current_api_key().as_deref(),
        Some("static-after-expiry"),
        "sync path must not return a dead session token over a live static key"
    );
    assert_eq!(
        provider.current_api_key_async().await.as_deref(),
        Some("static-after-expiry")
    );
}
/// A session inside the early-invalidation buffer is still wire-valid and must beat a static key on the sync path.
#[tokio::test]
#[serial_test::serial]
async fn shared_api_key_provider_sync_buffered_session_beats_static() {
    use fuigo_test_support::EnvGuard;
    use fuigo_tools::types::ApiKeyProvider;
    let _legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let _key = EnvGuard::set("FUIGO_API_KEY", "leftover-static");
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "buffered-oidc".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(Utc::now() + Duration::minutes(2)),
        ..FuigoAuth::test_default()
    });
    let provider = super::SharedAuthKeyProvider(mgr);
    assert_eq!(provider.current_api_key().as_deref(), Some("buffered-oidc"));
}
/// Auth.json create, rewrite (including same-length, caught by the inode in the memo stamp), and logout must all invalidate the disk static-key memo.
#[tokio::test]
#[serial_test::serial]
async fn shared_api_key_provider_disk_memo_follows_rewrites() {
    use fuigo_test_support::EnvGuard;
    let _fuigo = EnvGuard::unset("FUIGO_API_KEY");
    let _legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let provider = shared_api_key_provider(mgr);
    assert_eq!(provider.current_api_key_async().await, None);
    for key in ["first-key", "fresh-key", "second-key-rotated"] {
        crate::auth::store_api_key(dir.path(), key).unwrap();
        assert_eq!(provider.current_api_key_async().await.as_deref(), Some(key));
    }
    crate::auth::clear_api_key(dir.path()).unwrap();
    assert_eq!(provider.current_api_key_async().await, None);
}
#[tokio::test]
#[serial_test::serial]
async fn process_key_from_model_env_key() {
    use crate::agent::config::{Config, resolve_model_list};
    use fuigo_test_support::EnvGuard;
    const ENV: &str = "TEST_MODEL_ENV_KEY";
    const TOKEN: &str = "model-env-token";
    let _fuigo = EnvGuard::unset("FUIGO_API_KEY");
    let _legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let _tok = EnvGuard::set(ENV, TOKEN);
    let dm = crate::models::default_model();
    let cfg = Config::new_from_toml_cfg(
        &toml::from_str(&format!(
            r#"
            [model."{dm}"]
            model = "{dm}"
            env_key = "{ENV}"
            "#
        ))
        .unwrap(),
    )
    .unwrap();
    let key = resolve_model_list(&cfg, None)
        .get(dm)
        .and_then(|m| m.own_credential())
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    assert!(mgr.current().is_none());
    mgr.set_process_static_api_key(Some(key));
    assert_eq!(
        shared_api_key_provider(mgr)
            .current_api_key_async()
            .await
            .as_deref(),
        Some(TOKEN)
    );
}
#[tokio::test]
#[serial_test::serial]
async fn process_key_precedence() {
    use fuigo_test_support::EnvGuard;
    let _fuigo = EnvGuard::unset("FUIGO_API_KEY");
    let _legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let provider = shared_api_key_provider(mgr.clone());
    assert_eq!(provider.current_api_key_async().await, None);
    crate::auth::store_api_key(dir.path(), "disk").unwrap();
    assert_eq!(
        provider.current_api_key_async().await.as_deref(),
        Some("disk")
    );
    mgr.set_process_static_api_key(Some("  process  ".into()));
    assert_eq!(
        provider.current_api_key_async().await.as_deref(),
        Some("process")
    );
    {
        let _key = EnvGuard::set("FUIGO_API_KEY", "env");
        assert_eq!(
            provider.current_api_key_async().await.as_deref(),
            Some("env")
        );
    }
    mgr.set_process_static_api_key(None);
    assert_eq!(
        provider.current_api_key_async().await.as_deref(),
        Some("disk")
    );
    let dir_blocked = tempfile::tempdir().unwrap();
    let blocked = Arc::new(AuthManager::new(
        dir_blocked.path(),
        FuigoComConfig {
            disable_api_key_auth: Some(true),
            ..FuigoComConfig::default()
        },
    ));
    blocked.set_process_static_api_key(Some("ignored".into()));
    assert_eq!(
        shared_api_key_provider(blocked)
            .current_api_key_async()
            .await,
        None
    );
}
fn expired_oidc() -> FuigoAuth {
    FuigoAuth {
        key: "expired-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-old".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    }
}
/// Signals when it has started, then blocks until released.
struct BlockingRefresher {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    call_count: Arc<AtomicU32>,
}
#[async_trait::async_trait]
impl TokenRefresher for BlockingRefresher {
    async fn refresh(&self, _reason: RefreshReason) -> crate::auth::refresh::RefreshOutcome {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        self.release.notified().await;
        crate::auth::refresh::RefreshOutcome::Success(Box::new(FuigoAuth {
            key: "fresh-token".into(),
            expires_at: Some(Utc::now() + Duration::hours(1)),
            refresh_token: Some("rt-new".into()),
            ..FuigoAuth::test_default()
        }))
    }
}
#[tokio::test]
async fn sleep_gate_defers_refresh_without_calling_idp() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(expired_oidc());
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: call_count.clone(),
        delay: StdDuration::from_millis(0),
    }));
    mgr.set_system_sleep_imminent(true);
    let err = mgr.auth().await.unwrap_err();
    assert!(
        matches!(err, AuthError::Refresh(RefreshTokenError::Transient(_))),
        "gated refresh must return a transient refresh error, got {err:?}"
    );
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        0,
        "the IdP refresher must NOT be called while the sleep gate is raised"
    );
}
/// A sleep-deferred refresh must not poison auth state.
/// The deferral is a typed transient, retryable on wake.
/// It maps to no `manual_auth` reason: a lid close must never count as a forced re-login in the KPI.
/// It records no permanent-failure verdict, even after more deferred attempts than the refresher-level escalation budget tolerates.
/// The transient-blip budget lives in the refresher, which a deferral never reaches.
///
/// Coverage depth: the gate is raised before the chain starts, so this drives the `DeferForPowerState` deferral.
/// The second gate check just before the IdP call returns the identical transient error and touches the same state.
/// That check is not deterministically reachable without production test hooks, so these assertions pin it only indirectly.
#[tokio::test]
async fn sleep_deferred_refresh_is_transient_no_kpi_no_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.set_devbox_env_for_test(false);
    mgr.hot_swap(expired_oidc());
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: call_count.clone(),
        delay: StdDuration::from_millis(0),
    }));
    mgr.set_system_sleep_imminent(true);
    for _ in 0..4 {
        let err = mgr.auth().await.unwrap_err();
        assert!(
            matches!(err, AuthError::Refresh(RefreshTokenError::Transient(_))),
            "a sleep-deferred refresh must be transient, got {err:?}"
        );
        assert_eq!(
            crate::auth::recovery::manual_auth_reason(&err),
            None,
            "a lid-close deferral must never map to a manual_auth KPI reason",
        );
    }
    assert!(
        mgr.permanent_failure().is_none(),
        "deferrals must not record a permanent-failure verdict",
    );
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        0,
        "the refresher must never run while the gate is raised",
    );
    let mut rec = mgr.unauthorized_recovery(
        mgr.current_or_expired(),
        crate::auth::recovery::RecoverySource::Turn,
    );
    let err = rec.next().await.unwrap_err();
    assert!(
        matches!(err, AuthError::Refresh(RefreshTokenError::Transient(_))),
        "deferred recovery must surface the transient deferral, got {err:?}"
    );
    assert!(
        mgr.manual_auth_last_emit().is_none(),
        "a sleep-deferred recovery must not emit the manual_auth event",
    );
}
/// Dark wake defers a refresh only while a *wire-valid* token can still be served; then the deferral costs nothing but latency.
#[tokio::test]
async fn dark_wake_defers_refresh_while_a_live_token_can_be_served() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "live-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-old".into()),
        expires_at: Some(Utc::now() + Duration::minutes(2)),
        ..FuigoAuth::test_default()
    });
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: call_count.clone(),
        delay: StdDuration::from_millis(0),
    }));
    mgr.set_dark_wake_for_test(true);
    let err = mgr
        .refresh_chain(TokenType::OidcSession, RefreshReason::PreRequest)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            AuthError::Refresh(crate::auth::error::RefreshTokenError::Transient(_))
        ),
        "dark-wake refresh must return a transient refresh error, got {err:?}"
    );
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        0,
        "with a live token to serve, the refresh token must not be sent into a \
         possible re-sleep"
    );
}
/// The inverse, and the one field logs caught: with **no** usable token, a dark-wake deferral guarantees the caller 401s instead of merely delaying it.
/// A machine doing background work with the lid shut (leader mode with subagents) accumulated hundreds of 401s across hours of continuous dark wake.
/// Every recovery refresh was deferred; refresh must proceed in that state.
#[tokio::test]
async fn dark_wake_does_not_defer_when_no_usable_token() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(expired_oidc());
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: call_count.clone(),
        delay: StdDuration::from_millis(0),
    }));
    mgr.set_dark_wake_for_test(true);
    assert_eq!(
        mgr.auth().await.unwrap().key,
        "fresh-token",
        "an expired credential in dark wake must still be refreshed"
    );
    assert_eq!(call_count.load(Ordering::SeqCst), 1);
}
/// A 401 recovery is never deferred for dark wake: the server already rejected what we hold, so deferring can only prolong the failure.
#[tokio::test]
async fn dark_wake_does_not_defer_server_rejected_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "rejected-but-unexpired".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-old".into()),
        expires_at: Some(Utc::now() + Duration::minutes(2)),
        ..FuigoAuth::test_default()
    });
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: call_count.clone(),
        delay: StdDuration::from_millis(0),
    }));
    mgr.set_dark_wake_for_test(true);
    assert_eq!(
        mgr.refresh_chain(TokenType::OidcSession, RefreshReason::ServerRejected)
            .await
            .unwrap()
            .key,
        "fresh-token",
        "ServerRejected recovery must reach the IdP even in dark wake"
    );
    assert_eq!(call_count.load(Ordering::SeqCst), 1);
}
/// A machine stuck reporting a *continuous* dark wake (e.g. an interactive Mac with no display) must not defer refresh forever.
/// Once the deferral budget (`DARK_WAKE_DEFER_MAX`) is exhausted, one refresh is forced through.
/// Without this bound the user reaches the same logged-out state the dark-wake guard was added to prevent.
#[tokio::test]
async fn dark_wake_defer_forces_refresh_after_max() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "live-key".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-old".into()),
        expires_at: Some(Utc::now() + Duration::minutes(2)),
        ..FuigoAuth::test_default()
    });
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: call_count.clone(),
        delay: StdDuration::from_millis(0),
    }));
    mgr.set_dark_wake_for_test(true);
    let back = super::sleep_gate::DARK_WAKE_DEFER_MAX + StdDuration::from_secs(5);
    let (Some(mono), Some(wall)) = (
        Instant::now().checked_sub(back),
        std::time::SystemTime::now().checked_sub(back),
    ) else {
        return;
    };
    *mgr.dark_wake_defer_since.write() = Some(crate::util::dual_clock::DualClock { mono, wall });
    assert_eq!(
        mgr.auth().await.unwrap().key,
        "fresh-token",
        "an exhausted dark-wake deferral budget must force the refresh through"
    );
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "the IdP refresher must be invoked once the dark-wake defer budget is exhausted"
    );
    assert!(
        mgr.dark_wake_defer_since.read().is_none(),
        "forcing a refresh through must reset the defer budget"
    );
}
/// A `DidWake` (`SYSTEM_HAS_POWERED_ON`) event must not reset the dark-wake defer budget while the system is *still* in a dark wake.
/// macOS can deliver powered-on events for dark wakes.
/// Resetting then would stop the budget from ever exhausting, so the forced refresh would never run.
/// Only a genuine full wake clears it.
#[test]
fn dark_wake_defer_budget_survives_powered_on_during_dark_wake() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.set_dark_wake_for_test(true);
    assert!(
        mgr.should_defer_for_dark_wake(),
        "a fresh dark wake should defer and start the budget"
    );
    assert!(mgr.dark_wake_defer_since.read().is_some());
    mgr.set_system_sleep_imminent(false);
    assert!(
        mgr.dark_wake_defer_since.read().is_some(),
        "a powered-on event during a dark wake must not reset the defer budget"
    );
    mgr.set_dark_wake_for_test(false);
    mgr.set_system_sleep_imminent(false);
    assert!(
        mgr.dark_wake_defer_since.read().is_none(),
        "a full wake must clear the defer budget"
    );
}
/// The `power_listener_started` guard in `is_dark_wake` must short-circuit to `false` when no OS power listener was started (headless / server).
/// Those processes never treat the OS power state as a dark wake; this exercises the guard directly (no dark-wake override installed).
#[test]
#[serial_test::serial(force_dark_wake_env)]
fn is_dark_wake_false_when_power_listener_not_started() {
    // `FUIGO_AUTH_FORCE_DARK_WAKE` is read by every `is_dark_wake` call in this binary, and only this test's serial group
    // takes `force_dark_wake_env`; written in the shared process it flipped e.g.
    // `compute_proactive_sleep_dark_wake_returns_backoff`'s precondition to the 300 s backoff (seen under host load).
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _unset = fuigo_test_support::EnvGuard::unset("FUIGO_AUTH_FORCE_DARK_WAKE");
    let dir = tempfile::tempdir().unwrap();
    let mgr = AuthManager::new(dir.path(), FuigoComConfig::default());
    assert!(
        !mgr.is_dark_wake(),
        "is_dark_wake must be false when the power listener was never started"
    );
}
/// `FUIGO_AUTH_FORCE_DARK_WAKE` forces the dark-wake answer for manual and integration testing.
/// It is read BEFORE the `power_listener_started` check: a headless run never starts the listener.
/// The override exists precisely so such a run can drive the dark-wake paths against a real binary.
#[test]
#[serial_test::serial(force_dark_wake_env)]
fn is_dark_wake_env_override_forces_both_states() {
    // `FUIGO_AUTH_FORCE_DARK_WAKE` is read by every `is_dark_wake` call in this binary, and only this test's serial group
    // takes `force_dark_wake_env`; written in the shared process it flipped e.g.
    // `compute_proactive_sleep_dark_wake_returns_backoff`'s precondition to the 300 s backoff (seen under host load).
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    let dir = tempfile::tempdir().unwrap();
    let mgr = AuthManager::new(dir.path(), FuigoComConfig::default());
    {
        let _g = EnvGuard::set("FUIGO_AUTH_FORCE_DARK_WAKE", "1");
        assert!(
            mgr.is_dark_wake(),
            "=1 must force dark wake even without a power listener"
        );
    }
    {
        let _g = EnvGuard::set("FUIGO_AUTH_FORCE_DARK_WAKE", "0");
        assert!(!mgr.is_dark_wake(), "=0 must force full wake");
    }
    {
        let _g = EnvGuard::set("FUIGO_AUTH_FORCE_DARK_WAKE", "yes");
        assert!(!mgr.is_dark_wake(), "non-1/0 values must not force a state");
    }
}
#[tokio::test]
async fn sleep_gate_cleared_on_wake_allows_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(expired_oidc());
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(CountingRefresher {
        call_count: call_count.clone(),
        delay: StdDuration::from_millis(0),
    }));
    mgr.set_system_sleep_imminent(true);
    mgr.set_system_sleep_imminent(false);
    let auth = mgr.auth().await.expect("refresh should succeed after wake");
    assert_eq!(auth.key, "fresh-token");
    assert_eq!(call_count.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn sleep_gate_auto_expires_after_max() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.set_system_sleep_imminent(true);
    assert!(mgr.is_sleep_gated(), "freshly-raised gate must be active");
    let back = super::sleep_gate::SLEEP_GATE_MAX + StdDuration::from_secs(5);
    let (Some(mono), Some(wall)) = (
        Instant::now().checked_sub(back),
        std::time::SystemTime::now().checked_sub(back),
    ) else {
        return;
    };
    *mgr.sleep_gate.raised_at.write() = Some(crate::util::dual_clock::DualClock { mono, wall });
    assert!(
        !mgr.is_sleep_gated(),
        "a gate older than SLEEP_GATE_MAX must auto-expire"
    );
    assert!(
        mgr.sleep_gate.raised_at.read().is_none(),
        "auto-expiry must also lower the gate so a stale state can't linger"
    );
}
/// Regression test for the dual-clock backstop.
/// A gate that straddled a real system sleep must auto-expire even though the monotonic clock is still fresh.
/// The wall clock advanced past the bound during sleep.
/// Before the wall-clock arm this gate stayed shut and an expired token reached the server, the 401 this fix targets.
#[tokio::test]
async fn sleep_gate_auto_expires_when_wall_clock_passes_during_sleep() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.set_system_sleep_imminent(true);
    assert!(mgr.is_sleep_gated(), "freshly-raised gate must be active");
    let back = super::sleep_gate::SLEEP_GATE_MAX + StdDuration::from_secs(5);
    let Some(wall) = std::time::SystemTime::now().checked_sub(back) else {
        return;
    };
    *mgr.sleep_gate.raised_at.write() = Some(crate::util::dual_clock::DualClock {
        mono: Instant::now(),
        wall,
    });
    assert!(
        !mgr.is_sleep_gated(),
        "a gate whose wall-clock age exceeds SLEEP_GATE_MAX must auto-expire \
         even though the monotonic clock is still fresh"
    );
    assert!(
        mgr.sleep_gate.raised_at.read().is_none(),
        "auto-expiry must also lower the gate so a stale state can't linger"
    );
}
#[tokio::test]
async fn sleep_gate_lets_in_flight_refresh_complete() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(expired_oidc());
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let call_count = Arc::new(AtomicU32::new(0));
    mgr.set_refresher(Arc::new(BlockingRefresher {
        started: started.clone(),
        release: release.clone(),
        call_count: call_count.clone(),
    }));
    let m = mgr.clone();
    let handle = tokio::spawn(async move { m.auth().await });
    started.notified().await;
    assert_eq!(
        mgr.refresh_in_flight.load(Ordering::SeqCst),
        1,
        "refresh must be counted as in flight while the IdP call is pending"
    );
    let sleeper = mgr.clone();
    let ack = std::thread::spawn(move || {
        let start = Instant::now();
        sleeper.set_system_sleep_imminent(true);
        start.elapsed()
    });
    release.notify_one();
    let auth = tokio::time::timeout(StdDuration::from_secs(5), handle)
        .await
        .expect("auth() must return")
        .unwrap()
        .expect("in-flight refresh must complete, not abort");
    let ack_waited = ack.join().expect("ack thread panicked");
    assert_eq!(auth.key, "fresh-token");
    assert_eq!(call_count.load(Ordering::SeqCst), 1);
    assert!(mgr.is_sleep_gated(), "WillSleep must raise the sleep gate");
    assert!(
        ack_waited < super::sleep_gate::SLEEP_ACK_MAX_WAIT,
        "the sleep-ack hold must release when the refresh drains, not wait out \
         SLEEP_ACK_MAX_WAIT; waited {ack_waited:?}"
    );
    assert_eq!(
        mgr.refresh_in_flight.load(Ordering::SeqCst),
        0,
        "in-flight counter must be balanced after completion"
    );
}
/// With nothing in flight, the sleep-ack hold must return promptly so the OS suspend is never delayed unnecessarily.
#[test]
fn sleep_ack_hold_returns_immediately_when_nothing_in_flight() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    let start = Instant::now();
    mgr.test_hold_sleep_ack(StdDuration::from_secs(5));
    let waited = start.elapsed();
    assert!(
        waited < StdDuration::from_millis(250),
        "no in-flight refresh must not delay the suspend; waited {waited:?}"
    );
}
/// The sleep-ack hold must unblock as soon as the in-flight refresh drains, well before the bound; this is the straddle the fix prevents.
#[test]
fn sleep_ack_hold_releases_when_in_flight_refresh_drains() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.test_enter_refresh_in_flight();
    let releaser = mgr.clone();
    let drain = std::thread::spawn(move || {
        std::thread::sleep(StdDuration::from_millis(120));
        releaser.test_exit_refresh_in_flight();
    });
    let start = Instant::now();
    mgr.test_hold_sleep_ack(StdDuration::from_secs(5));
    let waited = start.elapsed();
    drain.join().unwrap();
    assert!(
        waited >= StdDuration::from_millis(100),
        "must hold the ack until the refresh drains; waited only {waited:?}"
    );
    assert!(
        waited < StdDuration::from_secs(2),
        "must release shortly after the drain, not near the bound; waited {waited:?}"
    );
    assert_eq!(mgr.refresh_in_flight.load(Ordering::SeqCst), 0);
}
/// A refresh that never drains must not pin the machine awake.
/// The hold is bounded and returns at the deadline, leaving the refresh running (never aborted) for the existing straddle telemetry to catch.
#[test]
fn sleep_ack_hold_times_out_when_refresh_never_drains() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.test_enter_refresh_in_flight();
    let start = Instant::now();
    mgr.test_hold_sleep_ack(StdDuration::from_millis(150));
    let waited = start.elapsed();
    assert!(
        waited >= StdDuration::from_millis(140),
        "must wait out the bound; waited only {waited:?}"
    );
    assert!(
        waited < StdDuration::from_secs(1),
        "must not exceed the bound by much; waited {waited:?}"
    );
    assert_eq!(
        mgr.refresh_in_flight.load(Ordering::SeqCst),
        1,
        "the refresh is left running, not aborted, when the hold times out"
    );
}
#[test]
fn manual_auth_reason_maps_terminal_and_skips_non_forcing() {
    use crate::auth::error::RefreshTokenFailedReason as Reason;
    use crate::auth::recovery::manual_auth_reason;
    use fuigo_telemetry::events::ManualAuthReason as R;
    let permanent = |reason: Reason| manual_auth_reason(&AuthError::permanent(reason));
    assert_eq!(
        permanent(Reason::RefreshTokenRejected),
        Some(R::RefreshTokenRejected)
    );
    assert_eq!(
        manual_auth_reason(&AuthError::ServerRejectedNoRecovery),
        Some(R::NoRefreshAuthority)
    );
    assert_eq!(
        manual_auth_reason(&AuthError::RecoveryExhausted),
        Some(R::RecoveryExhausted)
    );
    assert_eq!(
        manual_auth_reason(&AuthError::TokenExpiredNoRefresh),
        Some(R::TokenExpiredNoRefresh)
    );
    assert_eq!(
        manual_auth_reason(&AuthError::PinnedTeamMismatch {
            message: String::new()
        }),
        Some(R::WrongTeam)
    );
    assert_eq!(
        permanent(Reason::ProviderInteractiveRequired),
        Some(R::ProviderInteractiveRequired)
    );
    assert_eq!(permanent(Reason::ClientRejected), None);
    assert_eq!(permanent(Reason::Other), None);
    assert_eq!(manual_auth_reason(&AuthError::transient("x")), None);
    assert_eq!(manual_auth_reason(&AuthError::NotLoggedIn), None);
    assert_eq!(manual_auth_reason(&AuthError::ApiKeyAuthDisabled), None);
}
/// Truth table for `relay_should_cancel`.
/// The relay gives up on any terminal auth failure, including `ApiKeyAuthDisabled` (deliberately outside the `manual_auth` KPI's scope).
/// It keeps reconnecting through transient blips, absent credentials, and the self-healing permanent reasons.
/// Those age out via the TTL, so cancelling on them would orphan a session that recovers minutes later.
#[test]
fn relay_should_cancel_gives_up_only_on_terminal_failures() {
    use crate::auth::error::RefreshTokenFailedReason as Reason;
    use crate::auth::recovery::relay_should_cancel;
    assert!(relay_should_cancel(&AuthError::permanent(
        Reason::RefreshTokenRejected
    )));
    assert!(relay_should_cancel(&AuthError::ServerRejectedNoRecovery));
    assert!(relay_should_cancel(&AuthError::RecoveryExhausted));
    assert!(relay_should_cancel(&AuthError::TokenExpiredNoRefresh));
    assert!(relay_should_cancel(&AuthError::PinnedTeamMismatch {
        message: String::new()
    }));
    assert!(relay_should_cancel(&AuthError::ApiKeyAuthDisabled));
    assert!(relay_should_cancel(&AuthError::permanent(
        Reason::ProviderInteractiveRequired
    )));
    assert!(!relay_should_cancel(&AuthError::transient("network blip")));
    assert!(!relay_should_cancel(&AuthError::permanent(
        Reason::ClientRejected
    )));
    assert!(!relay_should_cancel(&AuthError::permanent(Reason::Other)));
    assert!(!relay_should_cancel(&AuthError::NotLoggedIn));
}
#[tokio::test]
async fn manual_auth_capture_attributes_and_recorder_debounces() {
    use crate::auth::recovery::{ManualAuthTracker, RejectedAuth};
    use fuigo_telemetry::events::{AuthTokenKind, ManualAuthSurface};
    let auth = FuigoAuth {
        key: "dead-token".into(),
        user_id: "user-1".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        ..FuigoAuth::test_default()
    };
    let snap = RejectedAuth::capture(Some(&auth));
    assert_eq!(snap.principal_for_test(), Some("user-1"));
    assert_eq!(snap.token_kind_for_test(), AuthTokenKind::OidcSession);
    let rec = ManualAuthTracker::default();
    let last = || rec.last_token_for_test();
    rec.record(
        &snap,
        &AuthError::RecoveryExhausted,
        ManualAuthSurface::Turn,
    );
    let id = last();
    assert!(id.is_some());
    rec.record(
        &snap,
        &AuthError::PinnedTeamMismatch {
            message: String::new(),
        },
        ManualAuthSurface::Turn,
    );
    assert_eq!(last(), id);
    let rearmed = FuigoAuth {
        key: "another-token".into(),
        ..auth.clone()
    };
    let fresh = RejectedAuth::capture(Some(&rearmed));
    rec.record(
        &fresh,
        &AuthError::RecoveryExhausted,
        ManualAuthSurface::Turn,
    );
    assert!(last().is_some() && last() != id);
    let healing = ManualAuthTracker::default();
    healing.record(
        &snap,
        &AuthError::permanent(crate::auth::error::RefreshTokenFailedReason::ClientRejected),
        ManualAuthSurface::Turn,
    );
    assert!(healing.last_token_for_test().is_none());
}
/// End-to-end: `next()` emits only for a user-facing, in-scope terminal failure.
/// A credential with no refresh authority terminates with `ServerRejectedNoRecovery` without a refresher.
#[tokio::test]
async fn manual_auth_emits_only_for_user_facing_source() {
    use crate::auth::recovery::RecoverySource;
    fn mgr_with(dir: &std::path::Path, key: &str, mode: AuthMode) -> Arc<AuthManager> {
        let mgr = Arc::new(AuthManager::new(dir, FuigoComConfig::default()));
        let mut auth = make_auth(Some(Utc::now() + Duration::hours(1)), Utc::now());
        auth.user_id = "u1".into();
        auth.key = key.into();
        auth.auth_mode = mode;
        auth.refresh_token = None;
        mgr.hot_swap(auth);
        mgr.set_devbox_env_for_test(false);
        mgr
    }
    let d1 = tempfile::tempdir().unwrap();
    let turn = mgr_with(d1.path(), "sess-turn", AuthMode::Oidc);
    let err = turn
        .unauthorized_recovery(turn.current_or_expired(), RecoverySource::Turn)
        .next()
        .await
        .unwrap_err();
    assert!(matches!(err, AuthError::ServerRejectedNoRecovery));
    use fuigo_telemetry::events::{AuthTokenKind, ManualAuth, ManualAuthReason, ManualAuthSurface};
    assert_eq!(
        turn.manual_auth_last_emit(),
        Some(ManualAuth {
            reason: ManualAuthReason::NoRefreshAuthority,
            trigger: ManualAuthSurface::Turn,
            token_kind: AuthTokenKind::LegacySession,
            principal: Some("u1".to_string()),
        }),
    );
    let d2 = tempfile::tempdir().unwrap();
    let bg = mgr_with(d2.path(), "sess-bg", AuthMode::Oidc);
    let _ = bg
        .unauthorized_recovery(bg.current_or_expired(), RecoverySource::Background)
        .next()
        .await;
    assert!(bg.manual_auth_last_token().is_none());
    let d3 = tempfile::tempdir().unwrap();
    let api = mgr_with(d3.path(), "api-key", AuthMode::ApiKey);
    let _ = api
        .unauthorized_recovery(api.current_or_expired(), RecoverySource::Turn)
        .next()
        .await;
    assert!(api.manual_auth_last_token().is_none());
}
/// A refreshable credential with no sticky verdict must NOT demand a manual `/login`.
/// This is the authority the sampler consults before painting the pager's re-auth banner, and the post-wake network gap must classify as self-healing.
#[tokio::test]
async fn requires_manual_reauth_false_for_refreshable_credential() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "expired-at".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-live".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    mgr.set_refresher(Arc::new(FailingRefresher {
        call_count: Arc::new(AtomicU32::new(0)),
    }));
    assert!(
        !mgr.requires_manual_reauth(),
        "expired AT with a live RT and no verdict must be self-healing"
    );
    record_permanent_failure(&mgr, crate::auth::error::RefreshTokenFailedReason::Other);
    assert!(
        !mgr.requires_manual_reauth(),
        "a recoverable Other verdict must not demand /login"
    );
}
/// A sticky `RefreshTokenRejected` verdict (IdP revoked the RT) is fixable only by `/login`; likewise a manager with no refresh authority at all.
#[tokio::test]
async fn requires_manual_reauth_true_for_sticky_verdict_and_no_refresher() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "expired-at".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt-dead".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    assert!(
        mgr.requires_manual_reauth(),
        "no refresh authority must demand /login"
    );
    mgr.set_refresher(Arc::new(FailingRefresher {
        call_count: Arc::new(AtomicU32::new(0)),
    }));
    record_permanent_failure(
        &mgr,
        crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected,
    );
    assert!(
        mgr.requires_manual_reauth(),
        "a sticky RefreshTokenRejected verdict must demand /login"
    );
}
/// Treating a failed provider run as self-healing is what let an expired credential in and then 401'd every turn.
/// The verdict still ages out, so a later launch gets to retry the provider.
#[tokio::test]
async fn requires_manual_reauth_true_after_external_provider_refresh_failed() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), external_provider_config()));
    mgr.hot_swap(FuigoAuth {
        key: "expired-external".into(),
        auth_mode: AuthMode::External,
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    mgr.set_refresher(Arc::new(FailingRefresher {
        call_count: Arc::new(AtomicU32::new(0)),
    }));
    assert!(
        !mgr.requires_manual_reauth(),
        "before any attempt the provider may still mint silently"
    );
    record_permanent_failure(
        &mgr,
        crate::auth::error::RefreshTokenFailedReason::ProviderInteractiveRequired,
    );
    assert!(
        mgr.requires_manual_reauth(),
        "a failed headless provider run leaves only the interactive flow"
    );
    mgr.force_permanent_failure_aged_out();
    assert!(
        !mgr.requires_manual_reauth(),
        "the verdict is non-sticky: past its TTL the provider gets another chance"
    );
}
/// Config for a deployment that mints sessions with an external binary.
fn external_provider_config() -> FuigoComConfig {
    FuigoComConfig {
        auth_provider_command: Some("acme-auth".to_owned()),
        ..FuigoComConfig::default()
    }
}
/// The proactive loop's failure backoff: zero before any failure (the schedule is purely expiry-driven).
/// It grows with consecutive failures and is capped so a long outage still retries at the regular cadence.
/// It guards against the zero-delay spin that burned the OIDC escalation budget while post-wake Wi-Fi was still associating.
#[test]
fn proactive_failure_backoff_shape() {
    assert_eq!(
        crate::auth::manager::proactive_failure_backoff(0),
        std::time::Duration::ZERO,
        "no failures → no extra delay"
    );
    let b1 = crate::auth::manager::proactive_failure_backoff(1);
    assert!(
        b1 >= std::time::Duration::from_secs(5) && b1 < std::time::Duration::from_secs(9),
        "first failure backs off ~5s (plus jitter), got {b1:?}"
    );
    let b3 = crate::auth::manager::proactive_failure_backoff(3);
    assert!(
        b3 >= std::time::Duration::from_secs(20) && b3 < std::time::Duration::from_secs(24),
        "third failure backs off ~20s (plus jitter), got {b3:?}"
    );
    let huge = crate::auth::manager::proactive_failure_backoff(u32::MAX);
    assert!(
        huge <= BACKOFF_INTERVAL + std::time::Duration::from_secs(3),
        "backoff must cap at BACKOFF_INTERVAL (+jitter), got {huge:?}"
    );
}
/// Seed a credential that is locally valid but that the caller has been told the server rejects, the shape that made the double-check lie.
fn devbox_manager(dir: &std::path::Path, key: &str) -> Arc<AuthManager> {
    let mgr = Arc::new(AuthManager::new(dir, FuigoComConfig::default()));
    mgr.set_devbox_env_for_test(true);
    mgr.hot_swap(FuigoAuth {
        key: key.into(),
        auth_mode: AuthMode::External,
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    mgr
}
/// The credential the caller already knows is dead can never be the answer.
///
/// `try_devbox_recovery` short-circuits on whatever `current()` holds, to catch a sibling task that refreshed while we waited on `refresh_lock`.
/// When it was told nothing about the rejected bearer it returned that same bearer.
/// On a devbox every 401 against a still-locally-valid token then reported "recovered" and the turn resubmitted it until its retry budget ran out.
#[tokio::test]
async fn devbox_recovery_never_re_serves_the_credential_it_was_given_up_on() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = devbox_manager(dir.path(), "rejected-but-locally-valid");
    assert!(
        mgr.current().is_some(),
        "precondition: the rejected bearer is still locally valid"
    );
    let outcome = mgr
        .try_devbox_recovery(Some("rejected-but-locally-valid"))
        .await;
    assert!(
        !matches!(&outcome, Ok(auth) if auth.key == "rejected-but-locally-valid"),
        "recovery must not report success with the rejected bearer, got {outcome:?}"
    );
}
/// The double-check still does its job.
/// A credential that is *not* the one the caller gave up on means a sibling task refreshed, so take it and skip the mint.
#[tokio::test]
async fn devbox_recovery_short_circuits_on_a_credential_someone_else_landed() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = devbox_manager(dir.path(), "landed-by-a-sibling-task");
    let auth = mgr
        .try_devbox_recovery(Some("the-bearer-the-server-rejected"))
        .await
        .expect("a different live credential is a recovery");
    assert_eq!(auth.key, "landed-by-a-sibling-task");
}

#[tokio::test]
#[serial_test::serial]
#[serial_test::serial(FUIGO_HOME)]
async fn voice_credential_is_owned_by_the_destination() {
    use fuigo_test_support::EnvGuard;
    let Some(dir) = fuigo_test_support::env::fresh_process_home(
        "auth::manager::tests::voice_credential_is_owned_by_the_destination",
    ) else {
        return;
    };
    let _auth = EnvGuard::unset("FUIGO_AUTH");
    let _auth_path = EnvGuard::unset("FUIGO_AUTH_PATH");
    let _env = EnvGuard::unset("FUIGO_API_KEY");
    let _legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
    std::fs::write(
        dir.as_path().join("config.toml"),
        "[endpoints]\nfuigo_api_base_url = \"https://voice-owner.example/v1\"\n",
    )
    .unwrap();
    let mgr = Arc::new(AuthManager::new(dir.as_path(), FuigoComConfig::default()));
    mgr.set_process_static_api_key(Some("another-provider-secret".into()));
    let endpoint = "https://voice-owner.example/v1/audio/transcriptions";
    assert_eq!(
        mgr.voice_api_key_for(endpoint).await,
        None,
        "a model credential with no destination ownership must never reach voice"
    );
    crate::auth::store_api_key(dir.as_path(), "owned-key").unwrap();
    assert_eq!(
        mgr.voice_api_key_for(endpoint).await.as_deref(),
        Some("owned-key")
    );
    for other in [
        "https://other.example/v1",
        "http://voice-owner.example/v1",
        "https://voice-owner.example:8443/v1",
    ] {
        assert_eq!(mgr.voice_api_key_for(other).await, None, "{other}");
    }
    let blocked = Arc::new(AuthManager::new(
        dir.as_path(),
        FuigoComConfig {
            disable_api_key_auth: Some(true),
            ..FuigoComConfig::default()
        },
    ));
    assert_eq!(blocked.voice_api_key_for(endpoint).await, None);
}

#[tokio::test]
#[serial_test::serial]
#[serial_test::serial(FUIGO_HOME)]
async fn t04_auxiliary_credentials_are_live_and_never_borrow_the_process_model_key() {
    use fuigo_test_support::EnvGuard;
    use fuigo_tools::types::ApiKeyProvider as _;
    use fuigo_tools::types::api_key_provider::{
        CredentialPurpose, CredentialRequest, CredentialResolution,
    };

    let Some(dir) = fuigo_test_support::env::fresh_process_home(
        "auth::manager::tests::t04_auxiliary_credentials_are_live_and_never_borrow_the_process_model_key",
    ) else {
        return;
    };
    let _auth = EnvGuard::unset("FUIGO_AUTH");
    let _auth_path = EnvGuard::unset("FUIGO_AUTH_PATH");
    let _env = EnvGuard::unset("FUIGO_API_KEY");
    let _legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
    std::fs::write(
        dir.as_path().join("config.toml"),
        "[endpoints]\nfuigo_api_base_url = \"https://media-owner.example/v1\"\n",
    )
    .unwrap();
    let manager = Arc::new(AuthManager::new(dir.as_path(), FuigoComConfig::default()));
    manager.set_process_static_api_key(Some("inference-model-secret".into()));
    let provider = SharedAuthKeyProvider(manager);
    let request = || CredentialRequest {
        purpose: CredentialPurpose::ImageGeneration,
        recipient: "https://media-owner.example/v1/images/generations",
        model: None,
    };

    assert_eq!(
        provider.credential_for(request()).await,
        CredentialResolution::Denied,
        "the process inference key must not authenticate image generation"
    );
    crate::auth::store_api_key(dir.as_path(), "destination-key-1").unwrap();
    assert_eq!(
        provider.credential_for(request()).await,
        CredentialResolution::Resolved("destination-key-1".into())
    );
    crate::auth::store_api_key(dir.as_path(), "destination-key-2").unwrap();
    assert_eq!(
        provider.credential_for(request()).await,
        CredentialResolution::Resolved("destination-key-2".into()),
        "each operation must observe credential rotation"
    );
    crate::auth::clear_api_key(dir.as_path()).unwrap();
    assert_eq!(
        provider.credential_for(request()).await,
        CredentialResolution::Denied,
        "revocation must not fall back to the process key"
    );
    assert_eq!(
        provider
            .credential_for(CredentialRequest {
                purpose: CredentialPurpose::VideoPoll,
                recipient: "https://other.example/v1/videos/7",
                model: None,
            })
            .await,
        CredentialResolution::Denied
    );
}

#[tokio::test]
#[serial_test::serial]
#[serial_test::serial(FUIGO_HOME)]
async fn t04_web_search_keeps_its_model_credential_pair_live() {
    use fuigo_test_support::EnvGuard;
    use fuigo_tools::types::ApiKeyProvider as _;
    use fuigo_tools::types::api_key_provider::{
        CredentialPurpose, CredentialRequest, CredentialResolution,
    };

    let Some(dir) = fuigo_test_support::env::fresh_process_home(
        "auth::manager::tests::t04_web_search_keeps_its_model_credential_pair_live",
    ) else {
        return;
    };
    let _auth = EnvGuard::unset("FUIGO_AUTH");
    let _auth_path = EnvGuard::unset("FUIGO_AUTH_PATH");
    let _legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let _global = EnvGuard::set("FUIGO_API_KEY", "global-auxiliary-key");
    let config_path = dir.as_path().join("config.toml");
    let write_search_key = |key: &str| {
        std::fs::write(
            &config_path,
            format!(
                r#"
[models]
web_search = "paired-search"

[model.paired-search]
model = "paired-search"
base_url = "https://search-owner.example/v1"
api_key = "{key}"
context_window = 256000
api_backend = "responses"
"#,
            ),
        )
        .unwrap();
    };
    write_search_key("search-key-1");
    let manager = Arc::new(AuthManager::new(dir.as_path(), FuigoComConfig::default()));
    manager.set_process_static_api_key(Some("inference-model-key".into()));
    let provider = SharedAuthKeyProvider(manager);
    let request = || CredentialRequest {
        purpose: CredentialPurpose::WebSearch,
        recipient: "https://search-owner.example/v1/responses",
        model: Some("paired-search"),
    };

    assert_eq!(
        provider.credential_for(request()).await,
        CredentialResolution::Resolved("search-key-1".into())
    );
    write_search_key("search-key-2");
    assert_eq!(
        provider.credential_for(request()).await,
        CredentialResolution::Resolved("search-key-2".into()),
        "web search must resolve its paired model credential on every operation"
    );
    std::fs::write(
        &config_path,
        "[endpoints]\nfuigo_api_base_url = \"https://api-owner.example/v1\"\n",
    )
    .unwrap();
    assert_eq!(
        provider.credential_for(request()).await,
        CredentialResolution::Denied,
        "removing the search pairing must not expose the global or process credential"
    );
}

#[tokio::test]
async fn r3_1_logout_never_succeeds_while_completion_holds_lock() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(AuthManager::new_at_path(
        dir.path().join("auth.json"),
        FuigoComConfig::default(),
    ));
    let before = FuigoAuth::test_default();
    manager
        .save_without_enrichment(before.clone())
        .await
        .unwrap();
    // Hold exactly the lock used by complete_login, then race a sibling logout
    // against the completion's persistence. No sleep or scheduling assumption.
    let completion_lock = manager.lock_for_write().await.unwrap();
    let sibling = AuthManager::new_at_path(dir.path().join("auth.json"), FuigoComConfig::default())
        .with_test_auth_lock_timeout(StdDuration::from_millis(25));
    let logout = std::thread::spawn(move || sibling.clear()).join().unwrap();
    let mut completed = before;
    completed.key = "completed-login".into();
    manager
        .save_without_enrichment_holding_lock(completed, &completion_lock)
        .unwrap();
    drop(completion_lock);
    assert!(
        logout.is_err() || manager.read_disk_auth().is_none(),
        "logout reported success but completion left a login on disk"
    );
    assert_eq!(logout.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    manager.clear().unwrap();
    assert!(manager.read_disk_auth().is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn r4_4_logout_lock_wait_yields_to_ui() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(AuthManager::new_at_path(
        dir.path().join("auth.json"),
        FuigoComConfig::default(),
    ));
    manager
        .save_without_enrichment(FuigoAuth::test_default())
        .await
        .unwrap();
    let lock = manager.lock_for_write().await.unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    // The watchdog prevents a blocking implementation hanging the test forever.
    let worker = std::thread::spawn(move || {
        let _ = wait.recv_timeout(std::time::Duration::from_secs(1));
        drop(lock);
    });
    let started = std::time::Instant::now();
    let (logout, responsive) = tokio::join!(
        async { crate::auth::perform_logout_async(&manager, None).await },
        async {
            tokio::task::yield_now().await;
            let responsive = started.elapsed() < std::time::Duration::from_millis(500);
            release.send(()).unwrap_or_default();
            responsive
        }
    );
    worker.join().unwrap();
    logout.unwrap();
    assert!(
        manager.read_disk_auth().is_none(),
        "logout must actually remove the login"
    );
    assert!(
        responsive,
        "waiting for logout's file lock blocked the UI runtime"
    );
}

#[tokio::test]
async fn r4_4_logout_read_failure_does_not_report_success() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    std::fs::create_dir(&path).unwrap();
    let manager = AuthManager::new_at_path(path.clone(), FuigoComConfig::default());
    manager.hot_swap(FuigoAuth::test_default());
    assert!(manager.clear().is_err());
    assert!(manager.current_or_expired().is_some());
    assert!(path.is_dir());
}

#[tokio::test(flavor = "current_thread")]
async fn r4_4_relogin_clear_yields_to_ui() {
    let dir = tempfile::tempdir().unwrap();
    let config = FuigoComConfig {
        oidc: None,
        oauth2: None,
        auth_provider_command: None,
        ..Default::default()
    };
    let manager = Arc::new(AuthManager::new_at_path(
        dir.path().join("auth.json"),
        config.clone(),
    ));
    manager
        .save_without_enrichment(FuigoAuth::test_default())
        .await
        .unwrap();
    let lock = manager.lock_for_write().await.unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _ = wait.recv_timeout(std::time::Duration::from_secs(1));
        drop(lock);
    });
    let started = std::time::Instant::now();
    let mut relogin = Box::pin(crate::auth::flow::run_auth_flow_steps(
        &manager,
        &config,
        true,
        true,
        None,
        None,
        None,
        crate::auth::flow::LoginTransportOverride::None,
    ));
    let polled = futures::poll!(&mut relogin);
    let responsive = started.elapsed() < std::time::Duration::from_millis(500);
    drop(relogin);
    release.send(()).unwrap_or_default();
    worker.join().unwrap();
    assert!(responsive, "re-login clear blocked the UI runtime");
    assert!(polled.is_pending(), "re-login should await the held lock");
    assert!(
        manager.read_disk_auth().is_some(),
        "a cancelled lock wait must not clear the login"
    );
}

#[tokio::test]
async fn r6_1_stale_enrichment_cannot_restore_a_login_generation() {
    for generation in [None, Some("old-generation".to_owned())] {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(
            AuthManager::new_at_path(dir.path().join("auth.json"), FuigoComConfig::default())
                .with_proxy_base_url("http://127.0.0.1:1"),
        );
        let original = FuigoAuth {
            login_generation: generation,
            ..FuigoAuth::test_default()
        };
        manager.save_without_enrichment(original).await.unwrap();
        let snapshot = manager.read_disk_auth().unwrap();
        let mut replacement = snapshot.clone();
        replacement.login_generation = Some("new-generation".into());
        let mut store = read_auth_json(&manager.path).unwrap();
        store.insert(manager.scope.clone(), replacement.clone());
        {
            let _lock = manager.lock_for_write().await.unwrap();
            write_auth_json(&manager.path, &store).unwrap();
        }
        manager
            .update_unless_superseded(snapshot.clone())
            .await
            .unwrap();
        assert_eq!(
            manager.read_disk_auth().unwrap().login_generation,
            replacement.login_generation
        );
        assert!(
            manager
                .complete_login(FuigoAuth::test_default(), Some(&snapshot))
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn r6_2_removed_exact_scope_does_not_match_a_legacy_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(
        AuthManager::new_at_path(dir.path().join("auth.json"), FuigoComConfig::default())
            .with_proxy_base_url("http://127.0.0.1:1"),
    );
    assert_ne!(manager.scope, crate::auth::LEGACY_AUTH_SCOPE);
    manager
        .save_without_enrichment(FuigoAuth::test_default())
        .await
        .unwrap();
    let snapshot = manager.read_disk_auth().unwrap();
    let mut store = read_auth_json(&manager.path).unwrap();
    store.remove(&manager.scope);
    store.insert(
        crate::auth::LEGACY_AUTH_SCOPE.into(),
        FuigoAuth::test_default(),
    );
    {
        let _lock = manager.lock_for_write().await.unwrap();
        write_auth_json(&manager.path, &store).unwrap();
    }
    let bytes = std::fs::read(&manager.path).unwrap();
    assert!(
        manager
            .complete_login(FuigoAuth::test_default(), Some(&snapshot))
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&manager.path).unwrap(), bytes);
}

#[tokio::test]
async fn r6_3_external_completion_adopts_only_valid_same_account_and_provider() {
    for mismatch in [
        "none",
        "expired",
        "account",
        "provider",
        "mode",
        "unknown-account",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(
            AuthManager::new_at_path(dir.path().join("auth.json"), FuigoComConfig::default())
                .with_proxy_base_url("http://127.0.0.1:1"),
        );
        let completed = FuigoAuth {
            auth_mode: AuthMode::External,
            key: "minted-in-this-window".into(),
            user_id: "account-one".into(),
            oidc_issuer: Some("https://issuer.example".into()),
            expires_at: Some(Utc::now() + Duration::hours(1)),
            ..FuigoAuth::test_default()
        };
        let mut sibling = completed.clone();
        sibling.key = "minted-in-other-window".into();
        sibling.login_generation = Some("sibling-generation".into());
        match mismatch {
            "expired" => sibling.expires_at = Some(Utc::now() - Duration::hours(1)),
            "account" => sibling.user_id = "account-two".into(),
            "provider" => sibling.oidc_issuer = Some("https://other.example".into()),
            "mode" => sibling.auth_mode = AuthMode::Oidc,
            "unknown-account" => sibling.user_id.clear(),
            _ => {}
        }
        manager
            .save_without_enrichment(sibling.clone())
            .await
            .unwrap();
        let bytes = std::fs::read(&manager.path).unwrap();
        let result = manager.complete_login(completed, None).await;
        if mismatch == "none" {
            let adopted = result.expect("the same valid external account should be adopted");
            assert_eq!(adopted.key, sibling.key);
            assert_eq!(adopted.login_generation, sibling.login_generation);
            assert_eq!(manager.current_or_expired().unwrap().key, sibling.key);
        } else {
            assert!(
                result.is_err(),
                "{mismatch} must refuse the raced completion"
            );
        }
        assert_eq!(std::fs::read(&manager.path).unwrap(), bytes, "{mismatch}");
    }
}

#[tokio::test]
async fn r10_4_minted_login_lock_timeout_keeps_empty_memory() {
    let dir = tempfile::tempdir().unwrap();
    let manager = AuthManager::new_at_path(dir.path().join("auth.json"), FuigoComConfig::default())
        .with_test_auth_lock_timeout(StdDuration::from_millis(25));
    let lock = manager.lock_for_write().await.unwrap();
    let minted = FuigoAuth {
        key: "minted-token".into(),
        ..FuigoAuth::test_default()
    };
    let error = manager
        .save_new_login_without_enrichment(minted.clone(), None)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(manager.current_or_expired().map(|a| a.key), None);
    assert!(!manager.path.exists());
    drop(lock);
}

#[tokio::test]
async fn r6_1_refresh_cannot_overwrite_a_relogin_or_restore_a_removed_scope() {
    for removed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(
            AuthManager::new_at_path(dir.path().join("auth.json"), FuigoComConfig::default())
                .with_proxy_base_url("http://127.0.0.1:1"),
        );
        manager
            .save_without_enrichment(FuigoAuth::test_default())
            .await
            .unwrap();
        let mut refreshed = manager.read_disk_auth().unwrap();
        refreshed.key = "rotated-token".into();
        let mut store = read_auth_json(&manager.path).unwrap();
        if removed {
            store.remove(&manager.scope);
        } else {
            store.get_mut(&manager.scope).unwrap().login_generation = Some("new-login".into());
        }
        {
            let _lock = manager.lock_for_write().await.unwrap();
            write_auth_json(&manager.path, &store).unwrap();
        }
        let before = std::fs::read(&manager.path).unwrap();
        let result = manager.update(refreshed).await;
        if removed {
            // R-96 (5): a removed scope in a parsed store is a sign-out elsewhere, also for a login without a generation.
            assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Interrupted);
            assert!(manager.current_or_expired().is_none());
        } else {
            let rotated = result.unwrap();
            assert_eq!(manager.current_or_expired().unwrap().key, rotated.key);
            assert_eq!(rotated.key, "rotated-token");
        }
        assert_eq!(std::fs::read(&manager.path).unwrap(), before);
    }
}

#[tokio::test]
async fn r6_2_inherited_snapshot_updates_only_its_original_scope() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(
        AuthManager::new_at_path(dir.path().join("auth.json"), FuigoComConfig::default())
            .with_proxy_base_url("http://127.0.0.1:1"),
    );
    let mut store = AuthStore::new();
    store.insert(
        crate::auth::LEGACY_AUTH_SCOPE.into(),
        FuigoAuth::test_default(),
    );
    write_auth_json(&manager.path, &store).unwrap();
    let mut snapshot = manager.read_disk_auth().unwrap();
    snapshot.key = "refreshed-legacy-token".into();
    manager.update(snapshot).await.unwrap();
    let disk = read_auth_json(&manager.path).unwrap();
    assert_eq!(
        disk.get(crate::auth::LEGACY_AUTH_SCOPE).unwrap().key,
        "refreshed-legacy-token"
    );
    assert!(!disk.contains_key(&manager.scope));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6_1_background_enrichment_rejects_identical_token_relogin() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "auth::manager::tests::r6_1_background_enrichment_rejects_identical_token_relogin",
    ) else {
        return;
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        axum::serve(listener, user_info_server_app(0))
            .await
            .unwrap()
    });
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(
        AuthManager::new_at_path(dir.path().join("auth.json"), FuigoComConfig::default())
            .with_proxy_base_url(&front.front(&format!("http://127.0.0.1:{port}"))),
    );
    let (arrived, release) = arm_enrichment_gate(&manager, enrichment::GatePoint::BeforeMerge);
    manager.update(FuigoAuth::test_default()).await.unwrap();
    wait_arrived(arrived).await;
    let mut store = read_auth_json(&manager.path).unwrap();
    let entry = store.get_mut(&manager.scope).unwrap();
    entry.login_generation = Some("new-login".into());
    entry.user_id = "sibling-profile".into();
    {
        let _lock = manager.lock_for_write().await.unwrap();
        write_auth_json(&manager.path, &store).unwrap();
    }
    let before = std::fs::read(&manager.path).unwrap();
    release.send(()).unwrap();
    wait_enrichments(&manager, 1).await;
    server.abort();
    assert_eq!(std::fs::read(&manager.path).unwrap(), before);
}

#[tokio::test]
async fn r6_1_profile_edit_rechecks_generation_after_waiting_for_lock() {
    let dir = tempfile::tempdir().unwrap();
    let manager = AuthManager::new_at_path(dir.path().join("auth.json"), FuigoComConfig::default());
    manager
        .save_without_enrichment(FuigoAuth::test_default())
        .await
        .unwrap();
    let lock = manager.lock_for_write().await.unwrap();
    let mut edit =
        Box::pin(manager.edit_stored_credential(|auth| auth.user_id = "edited-profile".into()));
    assert!(futures::poll!(&mut edit).is_pending());
    let mut store = read_auth_json(&manager.path).unwrap();
    store.get_mut(&manager.scope).unwrap().login_generation = Some("replacement".into());
    write_auth_json(&manager.path, &store).unwrap();
    let before = std::fs::read(&manager.path).unwrap();
    drop(lock);
    assert!(edit.await.is_err());
    assert_eq!(std::fs::read(&manager.path).unwrap(), before);
}

#[tokio::test]
async fn r6_1_api_key_edit_preserves_its_generation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    crate::auth::store_api_key(dir.path(), "original-api-key").unwrap();
    let mut store = read_auth_json(&path).unwrap();
    store.values_mut().next().unwrap().login_generation = Some("api-key-generation".into());
    write_auth_json(&path, &store).unwrap();
    crate::auth::store_api_key(dir.path(), "updated-api-key").unwrap();
    let updated = read_auth_json(&path).unwrap();
    let auth = updated.values().next().unwrap();
    assert_eq!(auth.key, "updated-api-key");
    assert_eq!(auth.login_generation.as_deref(), Some("api-key-generation"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6_3_two_external_windows_with_plain_tokens_adopt_one_login() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "auth::manager::tests::r6_3_two_external_windows_with_plain_tokens_adopt_one_login",
    ) else {
        return;
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let app = axum::Router::new().route(
        "/user",
        axum::routing::get(move || {
            let barrier = barrier.clone();
            async move {
                barrier.wait().await;
                axum::Json(serde_json::json!({"userId": "same-account"}))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let proxy = front.front(&format!("http://127.0.0.1:{port}"));
    let first = Arc::new(
        AuthManager::new_at_path(dir.path().join("auth.json"), FuigoComConfig::default())
            .with_proxy_base_url(&proxy),
    );
    let second = Arc::new(
        AuthManager::new_at_path(dir.path().join("auth.json"), FuigoComConfig::default())
            .with_proxy_base_url(&proxy),
    );
    let command = "printf '%s' plain-provider-token";
    let (one, two) = tokio::join!(
        crate::auth::flow::run_external_auth_provider(command, &first, false, None),
        crate::auth::flow::run_external_auth_provider(command, &second, false, None),
    );
    server.abort();
    let one = one.unwrap().0;
    let two = two.unwrap().0;
    assert!(one.login_generation.is_some());
    assert_eq!(one.login_generation, two.login_generation);
    assert_eq!(first.current_or_expired().unwrap().key, one.key);
    assert_eq!(second.current_or_expired().unwrap().key, two.key);
}

#[tokio::test]
async fn r6_2_signin_retains_the_inherited_scope_it_started_from() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(
        AuthManager::new_at_path(dir.path().join("auth.json"), FuigoComConfig::default())
            .with_proxy_base_url("http://127.0.0.1:1"),
    );
    let mut store = AuthStore::new();
    store.insert(
        crate::auth::LEGACY_AUTH_SCOPE.into(),
        FuigoAuth::test_default(),
    );
    write_auth_json(&manager.path, &store).unwrap();
    let snapshot = manager
        .read_login_auth()
        .expect("sign-in must retain the inherited login snapshot");
    assert_eq!(
        snapshot.login_snapshot.as_ref().unwrap().scope,
        crate::auth::LEGACY_AUTH_SCOPE
    );
    {
        let _lock = manager.lock_for_write().await.unwrap();
        write_auth_json(&manager.path, &AuthStore::new()).unwrap();
    }
    let before = std::fs::read(&manager.path).unwrap();
    assert!(
        manager
            .complete_login(FuigoAuth::test_default(), Some(&snapshot))
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&manager.path).unwrap(), before);
}

#[tokio::test]
async fn r6_2_legacy_signin_checks_both_entries_then_migrates() {
    for destination_changed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(
            AuthManager::new_at_path(dir.path().join("auth.json"), FuigoComConfig::default())
                .with_proxy_base_url("http://127.0.0.1:1"),
        );
        let mut store = AuthStore::new();
        store.insert(
            crate::auth::LEGACY_AUTH_SCOPE.into(),
            FuigoAuth::test_default(),
        );
        write_auth_json(&manager.path, &store).unwrap();
        let before = manager.read_login_auth().unwrap();
        if destination_changed {
            let _lock = manager.lock_for_write().await.unwrap();
            store.insert(manager.scope.clone(), FuigoAuth::test_default());
            write_auth_json(&manager.path, &store).unwrap();
        }
        let bytes = std::fs::read(&manager.path).unwrap();
        let result = manager
            .complete_login(FuigoAuth::test_default(), Some(&before))
            .await;
        if destination_changed {
            assert!(
                result.is_err(),
                "a new destination login must not be overwritten through a legacy snapshot"
            );
            assert_eq!(std::fs::read(&manager.path).unwrap(), bytes);
        } else {
            let auth = result.unwrap();
            assert!(auth.login_generation.is_some());
            assert_eq!(auth.login_snapshot.as_ref().unwrap().scope, manager.scope);
            manager
                .remove_legacy_scope_after_login(&auth)
                .await
                .unwrap();
            let stored = read_auth_json(&manager.path).unwrap();
            assert_eq!(stored.get(&manager.scope).unwrap().key, auth.key);
            assert!(!stored.contains_key(crate::auth::LEGACY_AUTH_SCOPE));
        }
    }
}

#[tokio::test]
async fn r7_1_snapshotless_credential_on_empty_store_stays_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(AuthManager::new_at_path(
        dir.path().join("auth.json"),
        FuigoComConfig::default(),
    ));
    let auth = FuigoAuth::test_default();
    assert!(auth.login_snapshot.is_none());
    let kept = manager
        .update_unless_superseded(auth.clone())
        .await
        .unwrap();
    assert_eq!(kept.key, auth.key);
    assert!(!manager.path.exists());
}

#[tokio::test]
async fn r7_3_memory_only_login_keeps_rotated_refresh_token() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(
        AuthManager::new_at_path(dir.path().join("auth.json"), FuigoComConfig::default())
            .with_test_auth_lock_timeout(StdDuration::from_millis(25)),
    );
    r10_detached_login(&manager, false).await;
    let before = std::fs::read(&manager.path).unwrap();
    let mut refreshed = manager.current_or_expired().unwrap();
    refreshed.key = "rotated-access".into();
    refreshed.refresh_token = Some("rotated-refresh".into());
    let result = manager.update(refreshed.clone()).await;
    assert_eq!(
        manager.current_or_expired().unwrap().refresh_token,
        refreshed.refresh_token
    );
    assert!(result.is_ok());
    assert_eq!(std::fs::read(&manager.path).unwrap(), before);
}

#[tokio::test]
async fn r7_4_own_refresh_removal_still_cancels_open_signin() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(AuthManager::new_at_path(
        dir.path().join("auth.json"),
        FuigoComConfig::default(),
    ));
    let old = FuigoAuth {
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rejected-refresh".into()),
        expires_at: Some(Utc::now() - Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    manager.save_without_enrichment(old).await.unwrap();
    let started = manager.read_login_auth().unwrap();
    manager.set_refresher(Arc::new(FailingRefresher {
        call_count: Arc::new(AtomicU32::new(0)),
    }));
    assert!(
        manager
            .refresh_chain(TokenType::OidcSession, RefreshReason::PreRequest)
            .await
            .is_err()
    );
    assert!(read_auth_json(&manager.path).unwrap().is_empty());
    // A local removal marker alone cannot prove no sibling logout followed it.
    // Retain the conservative refusal until removals have durable provenance.
    let error = manager
        .complete_login(FuigoAuth::test_default(), Some(&started))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
    assert!(read_auth_json(&manager.path).unwrap().is_empty());
}

#[tokio::test]
async fn r7_3_refresh_cannot_replace_a_newer_in_memory_login() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(AuthManager::new_at_path(
        dir.path().join("auth.json"),
        FuigoComConfig::default(),
    ));
    let old = manager
        .save_new_login_without_enrichment(FuigoAuth::test_default(), None)
        .await
        .unwrap();
    let newer = manager
        .save_new_login_without_enrichment(FuigoAuth::test_default(), Some(&old))
        .await
        .unwrap();
    let before = std::fs::read(&manager.path).unwrap();
    let mut refreshed = old;
    refreshed.refresh_token = Some("old-login-rotation".into());
    assert!(manager.update(refreshed).await.is_err());
    assert_eq!(
        manager.current_or_expired().unwrap().login_generation,
        newer.login_generation
    );
    assert_eq!(std::fs::read(&manager.path).unwrap(), before);
}

#[tokio::test]
async fn r8_1_single_window_refresh_updates_disk_and_memory() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(AuthManager::new_at_path(
        dir.path().join("auth.json"),
        FuigoComConfig::default(),
    ));
    let old = manager
        .save_new_login_without_enrichment(expired_oidc(), None)
        .await
        .unwrap();
    let calls = Arc::new(AtomicU32::new(0));
    manager.set_refresher(Arc::new(CountingRefresher {
        call_count: calls.clone(),
        delay: StdDuration::ZERO,
    }));
    let refreshed = manager.auth().await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    for auth in [
        refreshed,
        manager.read_exact_auth().unwrap(),
        manager.current_or_expired().unwrap(),
    ] {
        assert_eq!(auth.login_generation, old.login_generation);
        assert_eq!(auth.key, "fresh-token");
        assert_eq!(auth.refresh_token.as_deref(), Some("rt-new"));
    }
}

// User-visible adoption regressions now exercise the reachable unreadable-store path.
async fn r9_session_only(manager: &Arc<AuthManager>, buffered: bool) -> FuigoAuth {
    r10_detached_login(manager, buffered).await.1
}

fn r9_manager(dir: &tempfile::TempDir) -> Arc<AuthManager> {
    Arc::new(
        AuthManager::new_at_path(dir.path().join("auth.json"), FuigoComConfig::default())
            .with_test_auth_lock_timeout(StdDuration::from_secs(1))
            .with_proxy_base_url("http://127.0.0.1:1"),
    )
}

async fn r9_rotate_disk(manager: &AuthManager, old: &FuigoAuth) -> FuigoAuth {
    let _lock = manager.lock_for_write().await.unwrap();
    let mut rotated = old.clone();
    rotated.key = "rotation-a".into();
    rotated.refresh_token = Some("rotation-refresh-a".into());
    rotated.create_time = Utc::now() + Duration::seconds(1);
    rotated.expires_at = Some(Utc::now() + Duration::hours(1));
    let mut map = read_auth_json(&manager.path).unwrap();
    map.insert(manager.scope.clone(), rotated.clone());
    write_auth_json(&manager.path, &map).unwrap();
    rotated
}

#[tokio::test]
async fn r9_3_proactive_and_reload_keep_session_only_login() {
    let dir = tempfile::tempdir().unwrap();
    let manager = r9_manager(&dir);
    let old = manager
        .save_new_login_without_enrichment(expired_oidc(), None)
        .await
        .unwrap();
    let session = r9_session_only(&manager, false).await;
    r9_rotate_disk(&manager, &old).await;
    assert!(!manager.pick_up_sibling_token());
    assert_eq!(manager.current_or_expired().unwrap().key, session.key);
    manager.force_reload_from_disk();
    assert_eq!(manager.current_or_expired().unwrap().key, session.key);
}

#[tokio::test]
async fn r9_5_unpinned_refresh_and_sibling_adoption() {
    let dir = tempfile::tempdir().unwrap();
    let manager = r9_manager(&dir);
    let old = manager
        .save_new_login_without_enrichment(expired_oidc(), None)
        .await
        .unwrap();
    manager.set_refresher(Arc::new(CountingRefresher {
        call_count: Arc::new(AtomicU32::new(0)),
        delay: StdDuration::ZERO,
    }));
    let refreshed = manager.auth().await.unwrap();
    for auth in [
        refreshed,
        manager.read_exact_auth().unwrap(),
        manager.current_or_expired().unwrap(),
    ] {
        assert_eq!(auth.login_generation, old.login_generation);
        assert_eq!(auth.key, "fresh-token");
    }
    let rotated = r9_rotate_disk(&manager, &old).await;
    assert!(manager.pick_up_sibling_token());
    assert_eq!(manager.auth().await.unwrap().key, rotated.key);
}

#[tokio::test]
async fn r9_3_flow_disk_adoption_returns_session_only_login() {
    let dir = tempfile::tempdir().unwrap();
    let manager = r9_manager(&dir);
    let old = manager
        .save_new_login_without_enrichment(expired_oidc(), None)
        .await
        .unwrap();
    let session = r9_session_only(&manager, true).await;
    r9_rotate_disk(&manager, &old).await;
    manager.set_refresher(Arc::new(R10Transient));
    let (returned, did_login) = crate::auth::flow::run_auth_flow(
        &manager,
        &FuigoComConfig::default(),
        false,
        None,
        None,
        None,
        crate::auth::LoginTransportOverride::None,
    )
    .await
    .unwrap();
    assert!(!did_login);
    assert_eq!(returned.key, session.key);
    assert_eq!(manager.current_or_expired().unwrap().key, session.key);
}

#[tokio::test]
async fn r9_3_profile_returns_session_only_login_without_copying_disk_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let manager = r9_manager(&dir);
    let _old = manager
        .save_new_login_without_enrichment(expired_oidc(), None)
        .await
        .unwrap();
    let session = r9_session_only(&manager, false).await;
    assert!(
        manager
            .update_unless_superseded(session.clone())
            .await
            .is_err()
    );
    let edited = manager
        .edit_stored_credential(|auth| auth.first_name = Some("Edited".into()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(edited.key, session.key);
    assert_eq!(manager.current_or_expired().unwrap().key, session.key);
    assert_eq!(
        read_auth_json(&manager.path).unwrap()[&manager.scope].key,
        "login-a"
    );
}

#[tokio::test]
async fn r9_3_unauthorized_recovery_returns_session_only_login() {
    let dir = tempfile::tempdir().unwrap();
    let manager = r9_manager(&dir);
    let old = manager
        .save_new_login_without_enrichment(expired_oidc(), None)
        .await
        .unwrap();
    let session = r9_session_only(&manager, false).await;
    r9_rotate_disk(&manager, &old).await;
    let mut recovery = crate::auth::recovery::UnauthorizedRecovery::new(
        manager.clone(),
        Some(old),
        crate::auth::recovery::RecoverySource::Background,
    );
    let returned = recovery.next().await.unwrap();
    assert_eq!(returned.key, session.key);
    assert_eq!(manager.current_or_expired().unwrap().key, session.key);
}

// A directory at auth.json reliably produces a non-InvalidData read error,
// including when the tests run as root (chmod alone would not do that).
async fn r10_detached_login(
    manager: &Arc<AuthManager>,
    buffered: bool,
) -> (FuigoAuth, FuigoAuth, std::io::ErrorKind) {
    let old = manager
        .save_new_login_without_enrichment(
            FuigoAuth {
                key: "login-a".into(),
                auth_mode: AuthMode::Oidc,
                refresh_token: Some("refresh-a".into()),
                expires_at: Some(Utc::now() + Duration::hours(1)),
                ..FuigoAuth::test_default()
            },
            manager.read_login_auth().as_ref(),
        )
        .await
        .unwrap();
    std::fs::remove_file(&manager.path).unwrap();
    std::fs::create_dir(&manager.path).unwrap();
    let kind = read_auth_json(&manager.path).unwrap_err().kind();
    let new = manager
        .complete_login(
            FuigoAuth {
                key: "login-b".into(),
                auth_mode: AuthMode::Oidc,
                refresh_token: Some("refresh-b".into()),
                expires_at: Some(
                    Utc::now()
                        + if buffered {
                            Duration::minutes(2)
                        } else {
                            Duration::hours(1)
                        },
                ),
                ..FuigoAuth::test_default()
            },
            Some(&old),
        )
        .await
        .unwrap();
    assert_eq!(manager.current_or_expired().unwrap().key, "login-b");
    std::fs::remove_dir(&manager.path).unwrap();
    let mut map = AuthStore::new();
    map.insert(manager.scope.clone(), old.clone());
    write_auth_json(&manager.path, &map).unwrap();
    (old, new, kind)
}

#[tokio::test]
async fn r10_1_auth_and_reload_never_readopt_a() {
    let dir = tempfile::tempdir().unwrap();
    let manager = r9_manager(&dir);
    let (_, new, _) = r10_detached_login(&manager, false).await;
    assert_eq!(manager.auth().await.unwrap().key, new.key);
    assert!(!manager.pick_up_sibling_token());
    manager.force_reload_from_disk();
    assert_eq!(manager.auth().await.unwrap().key, new.key);
}

#[tokio::test]
async fn r10_1_grace_fallback_never_returns_a() {
    let dir = tempfile::tempdir().unwrap();
    let manager = r9_manager(&dir);
    let (_, new, _) = r10_detached_login(&manager, true).await;
    manager.set_refresher(Arc::new(R10Transient));
    assert_eq!(manager.auth().await.unwrap().key, new.key);
}

struct R10Refresh {
    manager: std::sync::Weak<AuthManager>,
    calls: Arc<AtomicU32>,
}
#[async_trait::async_trait]
impl TokenRefresher for R10Refresh {
    async fn refresh(&self, reason: RefreshReason) -> crate::auth::refresh::RefreshOutcome {
        let manager = self.manager.upgrade().unwrap();
        // Same resolution used by the real OIDC exchange and verdict scoping.
        let mut auth =
            resolve_refresh_credential(manager.as_ref(), manager.read_disk_auth(), reason).unwrap();
        assert_eq!(auth.refresh_token.as_deref(), Some("refresh-b"));
        self.calls.fetch_add(1, Ordering::SeqCst);
        auth.key = "rotation-b".into();
        auth.refresh_token = Some("rotated-refresh-b".into());
        auth.expires_at = Some(Utc::now() + Duration::hours(1));
        crate::auth::refresh::RefreshOutcome::success(auth)
    }
}

#[tokio::test]
async fn r10_2_detached_refresh_uses_b_and_never_writes_disk() {
    for reason in [RefreshReason::PreRequest, RefreshReason::ServerRejected] {
        let dir = tempfile::tempdir().unwrap();
        let manager = r9_manager(&dir);
        let (_, new, _) = r10_detached_login(&manager, true).await;
        let before = std::fs::read(&manager.path).unwrap();
        let calls = Arc::new(AtomicU32::new(0));
        manager.set_refresher(Arc::new(R10Refresh {
            manager: Arc::downgrade(&manager),
            calls: calls.clone(),
        }));
        let result = manager
            .refresh_chain(TokenType::OidcSession, reason)
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(result.key, "rotation-b");
        assert_eq!(result.login_generation, new.login_generation);
        assert_eq!(manager.current_or_expired().unwrap().key, result.key);
        assert_eq!(std::fs::read(&manager.path).unwrap(), before);
    }
}

#[tokio::test]
async fn r10_3_detached_read_preserves_original_error() {
    let dir = tempfile::tempdir().unwrap();
    let manager = r9_manager(&dir);
    let (_, new, kind) = r10_detached_login(&manager, false).await;
    let before = std::fs::read(&manager.path).unwrap();
    for result in [
        manager.read_store(),
        manager.read_store_or_empty(),
        manager.read_store_recovering_corrupt(),
    ] {
        assert_eq!(result.unwrap_err().kind(), kind);
    }
    assert_eq!(
        manager.read_disk_auth_with_state().1,
        DiskAuthState::Unreadable
    );
    assert_eq!(manager.clear_async().await.unwrap_err().kind(), kind);
    assert_eq!(std::fs::read(&manager.path).unwrap(), before);
    assert_eq!(manager.current_or_expired().unwrap().key, new.key);
    // A later missing or corrupt file cannot masquerade as a sibling logout,
    // nor can a local clear reconnect this manager to the old store.
    std::fs::remove_file(&manager.path).unwrap();
    assert_eq!(manager.read_store_or_empty().unwrap_err().kind(), kind);
    manager.clear_in_memory();
    assert_eq!(
        manager.read_store_recovering_corrupt().unwrap_err().kind(),
        kind
    );
}

#[tokio::test]
async fn r10_4_new_signin_lock_failure_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let manager = r9_manager(&dir);
    let old = manager
        .save_new_login_without_enrichment(FuigoAuth::test_default(), None)
        .await
        .unwrap();
    let before = std::fs::read(&manager.path).unwrap();
    let _held = manager.lock_for_write().await.unwrap();
    let error = manager
        .save_new_login_without_enrichment(
            FuigoAuth {
                key: "login-b".into(),
                ..FuigoAuth::test_default()
            },
            Some(&old),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(manager.current_or_expired().unwrap().key, old.key);
    assert_eq!(
        manager.current_or_expired().unwrap().login_generation,
        old.login_generation
    );
    assert_eq!(std::fs::read(&manager.path).unwrap(), before);
}

#[tokio::test]
async fn r10_1_config_watcher_does_not_deliver_a_or_logout() {
    let dir = tempfile::tempdir().unwrap();
    let manager = r9_manager(&dir);
    let (_, new, _) = r10_detached_login(&manager, false).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut reloader = crate::config::reloader::ConfigReloader::new(
        dir.path().to_path_buf(),
        crate::config::reloader::hash_auth_key(&new.key),
        toml::Value::Table(Default::default()),
        manager.scope.clone(),
        None,
        tx,
        None,
    )
    .with_auth_manager(manager.clone());
    assert!(reloader.reload_auth().is_err());
    assert!(rx.try_recv().is_err());
    assert!(manager.apply_store_reload().is_err());
    assert_eq!(manager.current_or_expired().unwrap().key, new.key);
    write_auth_json(&manager.path, &AuthStore::new()).unwrap();
    assert!(reloader.reload_auth().is_err());
    assert!(rx.try_recv().is_err());
    assert!(manager.apply_store_reload().is_err());
    assert_eq!(manager.current_or_expired().unwrap().key, new.key);
}

#[tokio::test]
async fn r10_6_normal_hot_swap_returns_the_installed_credential() {
    let dir = tempfile::tempdir().unwrap();
    let manager = r9_manager(&dir);
    let old = manager
        .save_new_login_without_enrichment(FuigoAuth::test_default(), None)
        .await
        .unwrap();
    let sibling = r9_manager(&dir);
    let new = sibling
        .save_new_login_without_enrichment(
            FuigoAuth {
                key: "login-b".into(),
                ..FuigoAuth::test_default()
            },
            Some(&old),
        )
        .await
        .unwrap();
    let returned = manager.hot_swap(new.clone());
    assert_eq!(returned.key, new.key);
    assert_eq!(returned.login_generation, new.login_generation);
    assert_eq!(manager.auth().await.unwrap().key, new.key);
}

struct R10Transient;
#[async_trait::async_trait]
impl TokenRefresher for R10Transient {
    async fn refresh(&self, _: RefreshReason) -> crate::auth::refresh::RefreshOutcome {
        crate::auth::refresh::RefreshOutcome::TransientFailure {
            message: "local test failure".into(),
        }
    }
}

#[tokio::test]
async fn r10_2_oidc_exchange_sends_b_refresh_token() {
    let captured = Arc::new(parking_lot::Mutex::new(None::<String>));
    let capture = captured.clone();
    let (listener, issuer) = crate::auth::oidc::test_helpers::bind_mock_issuer("127.0.0.1:0").await;
    let discovery_issuer = issuer.clone();
    let app = axum::Router::new()
        .route("/.well-known/openid-configuration", axum::routing::get(move || {
            let base = discovery_issuer.clone();
            async move { axum::Json(serde_json::json!({
                "authorization_endpoint": format!("{base}/authorize"),
                "token_endpoint": format!("{base}/token")
            })) }
        }))
        .route("/token", axum::routing::post(move |body: axum::extract::Form<Vec<(String, String)>>| {
            let capture = capture.clone();
            async move {
                *capture.lock() = body.iter().find(|(k, _)| k == "refresh_token").map(|(_, v)| v.clone());
                axum::Json(serde_json::json!({ "access_token": "rotation-b", "refresh_token": "rotated-refresh-b", "expires_in": 3600 }))
            }
        }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let manager = r9_manager(&dir);
    let (_, mut new, _) = r10_detached_login(&manager, true).await;
    new.oidc_issuer = Some(issuer);
    new.oidc_client_id = Some("local-test-client".into());
    manager.hot_swap(new.clone());
    manager.configure_refresher(None, None);
    let before = std::fs::read(&manager.path).unwrap();
    let result = manager
        .refresh_chain(TokenType::OidcSession, RefreshReason::PreRequest)
        .await
        .unwrap();
    server.abort();
    assert_eq!(captured.lock().as_deref(), Some("refresh-b"));
    assert_eq!(result.key, "rotation-b");
    assert_eq!(result.login_generation, new.login_generation);
    assert_eq!(
        manager
            .current_or_expired()
            .unwrap()
            .refresh_token
            .as_deref(),
        Some("rotated-refresh-b")
    );
    assert_eq!(std::fs::read(&manager.path).unwrap(), before);
}

fn r11_login(key: &str) -> FuigoAuth {
    FuigoAuth {
        key: format!("login-{key}"),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some(format!("refresh-{key}")),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    }
}

#[tokio::test]
async fn r11_1_write_failure_detaches_after_successful_read() {
    use std::io::ErrorKind;
    for kind in [
        ErrorKind::PermissionDenied,
        ErrorKind::StorageFull,
        ErrorKind::NotFound,
        ErrorKind::InvalidData,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let manager = r9_manager(&dir);
        let old = manager
            .save_new_login_without_enrichment(r11_login("a"), None)
            .await
            .unwrap();
        let before = std::fs::read(&manager.path).unwrap();
        *manager.test_store_write_error.write() = Some(kind);
        let error = manager
            .complete_login(r11_login("b"), Some(&old))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), kind);
        *manager.test_store_write_error.write() = None;
        assert_eq!(manager.current_or_expired().unwrap().key, "login-b");
        manager.force_reload_from_disk();
        assert_eq!(manager.auth().await.unwrap().key, "login-b");
        let detached_kind = manager.read_store().unwrap_err().kind();
        assert!(!matches!(
            detached_kind,
            ErrorKind::NotFound | ErrorKind::InvalidData
        ));
        if !matches!(kind, ErrorKind::NotFound | ErrorKind::InvalidData) {
            assert_eq!(detached_kind, kind);
        }
        let calls = Arc::new(AtomicU32::new(0));
        manager.set_refresher(Arc::new(R10Refresh {
            manager: Arc::downgrade(&manager),
            calls: calls.clone(),
        }));
        let result = manager
            .refresh_chain(TokenType::OidcSession, RefreshReason::ServerRejected)
            .await
            .unwrap();
        assert_eq!(result.key, "rotation-b");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read(&manager.path).unwrap(), before);
    }
}

#[tokio::test]
async fn r11_1_second_read_failure_detaches() {
    let dir = tempfile::tempdir().unwrap();
    let manager = r9_manager(&dir);
    let old = manager
        .save_new_login_without_enrichment(r11_login("a"), None)
        .await
        .unwrap();
    let before = std::fs::read(&manager.path).unwrap();
    let path = manager.path.clone();
    *manager.test_store_read_hook.lock() = Some(Box::new(move || {
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
    }));
    manager
        .complete_login(r11_login("b"), Some(&old))
        .await
        .unwrap();
    std::fs::remove_dir(&manager.path).unwrap();
    std::fs::write(&manager.path, &before).unwrap();
    manager.force_reload_from_disk();
    assert_eq!(manager.auth().await.unwrap().key, "login-b");
    assert!(manager.read_store().is_err());
    assert_eq!(std::fs::read(&manager.path).unwrap(), before);
}

async fn r11_2_parked_reader(reload: bool) {
    let dir = tempfile::tempdir().unwrap();
    let manager = r9_manager(&dir);
    let old = manager
        .save_new_login_without_enrichment(r11_login("a"), None)
        .await
        .unwrap();
    let before = std::fs::read(&manager.path).unwrap();
    let read = Arc::new(std::sync::Barrier::new(2));
    let resume = Arc::new(std::sync::Barrier::new(2));
    let read_hook = read.clone();
    let resume_hook = resume.clone();
    *manager.test_store_read_hook.lock() = Some(Box::new(move || {
        read_hook.wait();
        resume_hook.wait();
    }));
    let reader_manager = manager.clone();
    let reader = std::thread::spawn(move || {
        if reload {
            reader_manager.force_reload_from_disk();
            reader_manager.current_or_expired().unwrap()
        } else {
            let candidate = reader_manager.read_disk_auth().unwrap();
            reader_manager
                .try_use_disk_token(Some(&candidate), RefreshReason::PreRequest)
                .unwrap()
        }
    });
    read.wait();
    std::fs::remove_file(&manager.path).unwrap();
    std::fs::create_dir(&manager.path).unwrap();
    let new = manager
        .complete_login(r11_login("b"), Some(&old))
        .await
        .unwrap();
    std::fs::remove_dir(&manager.path).unwrap();
    std::fs::write(&manager.path, &before).unwrap();
    resume.wait();
    let returned = reader.join().unwrap();
    assert_eq!(
        returned.key, new.key,
        "reader must return the retained login"
    );
    assert_eq!(manager.current_or_expired().unwrap().key, new.key);
    assert_eq!(std::fs::read(&manager.path).unwrap(), before);
}

#[tokio::test]
async fn r11_2_disk_adoption_rechecks_detach_after_read() {
    r11_2_parked_reader(false).await;
}

#[tokio::test]
async fn r11_2_reload_rechecks_detach_after_read() {
    r11_2_parked_reader(true).await;
}

/// W-SEC-16: a sign-out in another process removes the scope from a still-readable `auth.json`.
/// The next refresh must drop the held login instead of keeping the rotated token in memory.
#[tokio::test]
async fn w_sec_16_refresh_after_sign_out_elsewhere_drops_the_held_login() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let mut store = AuthStore::new();
    // A second scope keeps auth.json on disk (readable) after the sign-out.
    store.insert("other::scope".into(), FuigoAuth::test_default());
    write_auth_json(&path, &store).unwrap();
    let a = Arc::new(AuthManager::new_at_path(
        path.clone(),
        FuigoComConfig::default(),
    ));
    let b = Arc::new(AuthManager::new_at_path(
        path.clone(),
        FuigoComConfig::default(),
    ));
    let held = b
        .save_new_login_without_enrichment(FuigoAuth::test_default(), None)
        .await
        .unwrap();
    assert!(read_auth_json(&path).unwrap().contains_key(&b.scope));

    a.remove_scope(&a.scope).unwrap();

    let mut refreshed = held;
    refreshed.key = "rotated-after-sign-out".into();
    refreshed.refresh_token = Some("rotated-refresh".into());
    let error = b.update(refreshed).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
    assert!(
        b.current_or_expired().is_none(),
        "the signed-out login must not survive in memory"
    );
    let on_disk = read_auth_json(&path).unwrap();
    assert!(
        !on_disk.contains_key(&b.scope),
        "the login is not revived on disk"
    );
    assert!(on_disk.contains_key("other::scope"));
}

/// W-SEC-16: a login replaced on disk by a newer sign-in still rotates in memory only; disk is left alone.
#[tokio::test]
async fn w_sec_16_login_replaced_on_disk_still_rotates_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let manager = Arc::new(AuthManager::new_at_path(
        path.clone(),
        FuigoComConfig::default(),
    ));
    let mut store = AuthStore::new();
    store.insert("other::scope".into(), FuigoAuth::test_default());
    store.insert(
        manager.scope.clone(),
        FuigoAuth {
            login_generation: Some("newer-sign-in".into()),
            ..FuigoAuth::test_default()
        },
    );
    write_auth_json(&path, &store).unwrap();
    let before = std::fs::read(&path).unwrap();
    let held = FuigoAuth {
        login_snapshot: Some(LoginSnapshot {
            destination: None,
            scope: manager.scope.clone(),
            generation: Some(None),
        }),
        ..FuigoAuth::test_default()
    };
    manager.with_inner_write(|inner| *inner = Some(held.clone()));

    let mut refreshed = held;
    refreshed.key = "rotated-memory-only".into();
    let kept = manager.update(refreshed).await.unwrap();

    assert_eq!(kept.key, "rotated-memory-only");
    assert_eq!(
        manager.current_or_expired().unwrap().key,
        "rotated-memory-only"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// R-91 (1): signing out the LAST login elsewhere leaves a readable, empty `auth.json`.
/// The next refresh must then drop the held login, as it does when other scopes remain.
#[tokio::test]
async fn r91_refresh_after_sign_out_of_the_last_login_elsewhere_drops_the_held_login() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let a = Arc::new(AuthManager::new_at_path(
        path.clone(),
        FuigoComConfig::default(),
    ));
    let b = Arc::new(AuthManager::new_at_path(
        path.clone(),
        FuigoComConfig::default(),
    ));
    let held = b
        .save_new_login_without_enrichment(FuigoAuth::test_default(), None)
        .await
        .unwrap();

    a.remove_scope(&a.scope).unwrap();

    let mut refreshed = held;
    refreshed.key = "rotated-after-last-sign-out".into();
    refreshed.refresh_token = Some("rotated-refresh".into());
    let result = b.update(refreshed).await;
    assert!(
        b.current_or_expired().is_none(),
        "the signed-out login must not survive in memory"
    );
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Interrupted);
    assert!(
        read_auth_json(&path).unwrap().is_empty(),
        "the last sign-out leaves a readable, empty store and the login is not revived"
    );
}

/// R-96 (3): a 0-byte `auth.json` (a crash or disk-full artifact) is a read failure, not a sign-out: the held login
/// and its rotated token are kept in memory.
#[tokio::test]
async fn r96_blank_auth_json_keeps_the_held_login() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let b = Arc::new(AuthManager::new_at_path(
        path.clone(),
        FuigoComConfig::default(),
    ));
    let held = b
        .save_new_login_without_enrichment(FuigoAuth::test_default(), None)
        .await
        .unwrap();
    std::fs::write(&path, b"").unwrap();

    let mut refreshed = held;
    refreshed.key = "rotated-after-blank-file".into();
    let kept = b.update(refreshed).await.unwrap();
    assert_eq!(kept.key, "rotated-after-blank-file");
    assert_eq!(
        b.current_or_expired().unwrap().key,
        "rotated-after-blank-file"
    );
}

/// R-96 follow-up: a reconnect re-read (`force_reload_from_disk`) of a blank `auth.json` keeps the held login.
#[tokio::test]
async fn r96_blank_auth_json_does_not_sign_out_on_reload_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    mgr.hot_swap(FuigoAuth {
        key: "live-session".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("live-rt".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    std::fs::write(dir.path().join("auth.json"), b"").unwrap();
    mgr.force_reload_from_disk_with(RELOAD_RETRY_TRIES, StdDuration::ZERO);
    assert_eq!(
        mgr.current_or_expired().map(|a| a.key),
        Some("live-session".to_string()),
        "a blank auth.json is a disk anomaly, not a sign-out"
    );
}

/// R-96 follow-up: clearing the API key over a blank `auth.json` succeeds and writes nothing, never a `{}`.
#[test]
#[serial_test::serial]
fn r96_clearing_the_api_key_of_a_blank_auth_json_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = crate::auth::auth_json_path(dir.path());
    std::fs::write(&path, b"").unwrap();
    crate::auth::clear_api_key(dir.path()).unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"",
        "the blank file is left alone"
    );
}

/// R-105 (1): removing a scope over a blank `auth.json` never rewrites it as `{}`.
#[test]
fn r105_scope_removal_over_a_blank_auth_json_never_writes_empty_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let manager = AuthManager::new_at_path(path.clone(), FuigoComConfig::default());
    std::fs::write(&path, b"").unwrap();
    manager.remove_scope(&manager.scope).unwrap();
    assert!(
        std::fs::read(&path).map_or(true, |bytes| bytes.is_empty()),
        "a blank file is deleted or left blank, never `{{}}`"
    );
}

/// R-105 (4): a store reload over a blank `auth.json` errors and keeps the held login.
#[tokio::test]
async fn r105_store_reload_over_a_blank_auth_json_keeps_the_login() {
    let dir = tempfile::tempdir().unwrap();
    let manager = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    manager.hot_swap(FuigoAuth {
        key: "live-session".into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("live-rt".into()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    std::fs::write(dir.path().join("auth.json"), b"").unwrap();
    assert!(manager.apply_store_reload().is_err());
    assert_eq!(
        manager.current_or_expired().map(|a| a.key),
        Some("live-session".to_string())
    );
}

/// W-SEC-16 guard (R-105 (3)): a never-persisted login (snapshot outer `None`) whose scope vanishes from the
/// parsed `auth.json` between the two reads is kept in memory, and the disk is left byte-identical.
/// Fails with the `snapshot.generation.is_some()` guard in `update_holding_lock` removed.
#[tokio::test]
async fn w_sec_16_never_persisted_login_still_rotates_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let manager = Arc::new(AuthManager::new_at_path(
        path.clone(),
        FuigoComConfig::default(),
    ));
    let mut held = FuigoAuth::test_default();
    held.login_snapshot = Some(LoginSnapshot {
        scope: manager.scope.clone(),
        generation: None,
        destination: None,
    });
    manager.with_inner_write(|inner| *inner = Some(held.clone()));
    // First read sees the scope present (a snapshot mismatch); the hook then signs it out before the strict read.
    let mut store = AuthStore::new();
    let mut entry = FuigoAuth::test_default();
    entry.login_generation = Some("on-disk".into());
    store.insert(manager.scope.clone(), entry);
    write_auth_json(&path, &store).unwrap();
    let signed_out = path.clone();
    *manager.test_store_read_hook.lock() = Some(Box::new(move || {
        write_auth_json(&signed_out, &AuthStore::new()).unwrap();
    }));
    let expected_path = dir.path().join("expected.json");
    write_auth_json(&expected_path, &AuthStore::new()).unwrap();
    let expected = std::fs::read(&expected_path).unwrap();

    let mut refreshed = held;
    refreshed.key = "rotated-never-persisted".into();
    let kept = manager.update(refreshed).await.unwrap();

    assert_eq!(kept.key, "rotated-never-persisted");
    assert_eq!(
        manager.current_or_expired().unwrap().key,
        "rotated-never-persisted"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        expected,
        "memory-only rotation leaves the disk store byte-identical"
    );
}

/// R-96 (4): OAuth sign-out while an API key remains, then clearing the key, still leaves a readable `{}`, so
/// another process's refresh drops the signed-out OAuth login.
#[tokio::test]
#[serial_test::serial]
async fn r96_clearing_the_last_api_key_keeps_the_sign_out_visible() {
    let dir = tempfile::tempdir().unwrap();
    let path = crate::auth::auth_json_path(dir.path());
    let a = Arc::new(AuthManager::new_at_path(
        path.clone(),
        FuigoComConfig::default(),
    ));
    let b = Arc::new(AuthManager::new_at_path(
        path.clone(),
        FuigoComConfig::default(),
    ));
    crate::auth::store_api_key(dir.path(), "api-key").unwrap();
    let held = b
        .save_new_login_without_enrichment(FuigoAuth::test_default(), None)
        .await
        .unwrap();
    a.remove_scope(&a.scope).unwrap();
    crate::auth::clear_api_key(dir.path()).unwrap();

    let mut refreshed = held;
    refreshed.key = "rotated-after-key-clear".into();
    let result = b.update(refreshed).await;
    assert!(
        b.current_or_expired().is_none(),
        "the signed-out login must not survive in memory"
    );
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Interrupted);
    assert!(read_auth_json(&path).unwrap().is_empty());
}

/// R-96 (5): a login saved before 1.0.44 (no generation marker) and loaded from disk is dropped by a refresh after
/// it was signed out elsewhere, like a login with a generation.
#[tokio::test]
async fn r96_legacy_login_signed_out_elsewhere_is_dropped_on_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let a = Arc::new(AuthManager::new_at_path(
        path.clone(),
        FuigoComConfig::default(),
    ));
    let b = Arc::new(AuthManager::new_at_path(
        path.clone(),
        FuigoComConfig::default(),
    ));
    let mut store = AuthStore::new();
    store.insert("other::scope".into(), FuigoAuth::test_default());
    store.insert(
        b.scope.clone(),
        FuigoAuth {
            login_generation: None,
            auth_mode: crate::auth::AuthMode::Oidc,
            ..FuigoAuth::test_default()
        },
    );
    write_auth_json(&path, &store).unwrap();
    let held = crate::auth::lookup_auth(&read_auth_json(&path).unwrap(), &b.scope).unwrap();
    assert!(matches!(
        held.login_snapshot.as_ref().map(|s| &s.generation),
        Some(Some(None))
    ));
    b.with_inner_write(|inner| *inner = Some(held.clone()));

    a.remove_scope(&a.scope).unwrap();

    let mut refreshed = held;
    refreshed.key = "rotated-legacy".into();
    let result = b.update(refreshed).await;
    assert!(
        b.current_or_expired().is_none(),
        "the signed-out legacy login must not survive in memory"
    );
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Interrupted);
    assert!(!read_auth_json(&path).unwrap().contains_key(&b.scope));
}

#[tokio::test]
async fn k1_fixed_manager_and_storage_boundary() {
    let Some(home) = fuigo_test_support::env::fresh_process_home(
        "auth::manager::tests::k1_fixed_manager_and_storage_boundary",
    ) else {
        return;
    };
    let config = FuigoComConfig::default();
    let path = home.join("auth.json");
    let saved = FuigoAuth {
        auth_mode: AuthMode::Oidc,
        key: uuid::Uuid::new_v4().to_string(),
        ..FuigoAuth::test_default()
    };
    let store = AuthStore::from([(config.auth_scope(), saved.clone())]);
    write_auth_json(&path, &store).unwrap();
    let key = uuid::Uuid::new_v4().to_string();
    let token = uuid::Uuid::new_v4().to_string();
    crate::auth::set_launch_credential(
        crate::auth::LaunchCredential::from_launch_values(Some(key.clone()), Some(token.clone()))
            .unwrap(),
    )
    .unwrap();
    let original = std::fs::read(&path).unwrap();
    for value in [&key, &token] {
        for refresh in [false, true] {
            let mut auth = saved.clone();
            if refresh {
                auth.refresh_token = Some(value.clone());
            } else {
                auth.key = value.clone();
            }
            let mut update = store.clone();
            update.insert("other-scope".into(), auth);
            assert!(
                write_auth_json(&path, &update).is_err(),
                "storage accepted a launch value"
            );
            assert!(std::fs::read(&path).unwrap() == original);
        }
    }

    let manager = Arc::new(AuthManager::new(&home, config.clone()));
    assert!(manager.auth().await.is_ok_and(|auth| auth.key == token));
    manager.hot_swap(saved.clone());
    manager.clear_in_memory();
    let mut rotated = saved;
    rotated.key = uuid::Uuid::new_v4().to_string();
    write_auth_json(&path, &AuthStore::from([(config.auth_scope(), rotated)])).unwrap();
    manager.force_reload_from_disk();
    assert!(manager.auth().await.is_ok_and(|auth| auth.key == token));
    assert!(manager.read_store().is_err());
    assert!(!manager.configure_refresher(None, None));
    assert!(
        manager
            .refresh_chain(TokenType::ExternalBinary, RefreshReason::ServerRejected)
            .await
            .is_err()
    );
}
