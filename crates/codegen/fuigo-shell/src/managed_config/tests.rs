use super::policy::*;
use super::response::ManagedConfigResponse;
use super::store::*;
use super::supervisor::*;
use super::*;

#[test]
fn gate_snapshot_denies_when_lock_held_or_unopenable() {
    let short_wait = std::time::Duration::from_millis(150);
    let dir = tempfile::tempdir().unwrap();
    let _held = try_lock_managed_config(dir.path()).expect("test takes the lock first");
    assert_eq!(
        locked_gate_snapshot(dir.path(), short_wait).map(|_| ()),
        Err(ManagedPolicyRefusal::Busy),
        "a contended gate lock must fail closed as busy"
    );
    let missing = dir.path().join("missing/home");
    assert_eq!(
        locked_gate_snapshot(&missing, short_wait).map(|_| ()),
        Err(ManagedPolicyRefusal::LockUnavailable {
            home: missing.clone()
        }),
        "an unopenable lock file must fail closed as unavailable, not busy"
    );
}

#[test]
fn gate_waits_out_a_contended_lock_inside_a_local_set_on_a_multi_thread_runtime() {
    let short_wait = std::time::Duration::from_millis(150);
    let dir = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();

    let held = try_lock_managed_config(dir.path()).expect("test takes the lock first");
    let home = dir.path().to_path_buf();
    let started = std::time::Instant::now();
    let busy = local.block_on(&runtime, async move {
        locked_gate_snapshot(&home, short_wait).map(|_| ())
    });
    let waited = started.elapsed();
    assert_eq!(
        busy,
        Err(ManagedPolicyRefusal::Busy),
        "a lock held for the whole wait must fail closed as busy, not panic"
    );
    // Pins the bounded-poll contract: a regression to unbounded blocking must fail here, not hang as a CI timeout.
    assert!(
        waited < std::time::Duration::from_secs(1),
        "the contended wait must stay near lock_wait ({short_wait:?}), took {waited:?}"
    );

    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(held);
    });
    let home = dir.path().to_path_buf();
    let acquired = local.block_on(&runtime, async move {
        locked_gate_snapshot(&home, std::time::Duration::from_secs(5)).map(|_| ())
    });
    release.join().unwrap();
    assert_eq!(
        acquired,
        Ok(()),
        "the gate must take the lock once the holder releases it"
    );
}

#[tokio::test]
async fn refresher_drop_stops_work_without_cancelling_parent() {
    let parent = tokio_util::sync::CancellationToken::new();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    drop(ManagedConfigRefresher::spawn(&parent, async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let _ = tx.send(());
    }));
    assert!(
        rx.await.is_err(),
        "the aborted work must never reach its send"
    );
    assert!(!parent.is_cancelled());
}

#[tokio::test]
async fn supervisor_slot_respawns_a_dead_task_and_keeps_a_live_one() {
    let dead = ManagedConfigRefresher::spawn(&tokio_util::sync::CancellationToken::new(), async {});
    while !dead.handle.is_finished() {
        tokio::task::yield_now().await;
    }
    let dead_token = dead.cancel.clone();
    *REFRESH_SUPERVISOR.lock().unwrap() = Some(dead);

    ensure_supervisor(|| {
        ManagedConfigRefresher::spawn(
            &tokio_util::sync::CancellationToken::new(),
            std::future::pending(),
        )
    });
    assert!(
        dead_token.is_cancelled(),
        "the finished supervisor must be replaced (its guard dropped)"
    );
    {
        let slot = REFRESH_SUPERVISOR.lock().unwrap();
        assert!(
            !slot.as_ref().unwrap().handle.is_finished(),
            "a live supervisor must now occupy the slot"
        );
    }

    let live_token = REFRESH_SUPERVISOR
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .cancel
        .clone();
    ensure_supervisor(|| unreachable!("a live supervisor must be kept, not respawned"));
    assert!(!live_token.is_cancelled());

    *REFRESH_SUPERVISOR.lock().unwrap() = None;
}

#[test]
fn gate_blocks_only_managed_principal_with_compromised_policy() {
    use fuigo_config::ManagedPolicyCompromise as C;
    let snapshot = |managed_principal_present, policy_compromised| GateSnapshot {
        managed_principal_present,
        policy_compromised,
    };
    assert_eq!(
        managed_policy_gate_decision(snapshot(true, Some(C::PolicyFileMissing))),
        Err(ManagedPolicyRefusal::Compromised(C::PolicyFileMissing)),
        "managed principal + compromised policy must fail closed"
    );
    assert!(managed_policy_gate_decision(snapshot(true, None)).is_ok());
    assert!(managed_policy_gate_decision(snapshot(false, Some(C::SignatureInvalid))).is_ok());
    assert!(managed_policy_gate_decision(snapshot(false, None)).is_ok());
}

#[test]
fn compromised_refusal_names_one_fixed_reason_sentence() {
    use fuigo_config::ManagedPolicyCompromise as C;
    for (reason, sentence) in [
        (
            C::SignatureInvalid,
            "Reason: signed managed policy is invalid.",
        ),
        (
            C::SignatureMissing,
            "Reason: managed policy signature is missing.",
        ),
        (
            C::PolicyFileMissing,
            "Reason: managed policy file is missing.",
        ),
        (
            C::DeploymentKeyChanged,
            "Reason: managed deployment key changed.",
        ),
    ] {
        let text = ManagedPolicyRefusal::Compromised(reason).to_string();
        assert!(text.starts_with("Managed policy is required for this account"));
        assert!(text.ends_with(sentence), "{text}");
        assert_eq!(text.matches("Reason:").count(), 1);
    }
    // The other refusals carry no compromise reason.
    assert!(!ManagedPolicyRefusal::Busy.to_string().contains("Reason:"));
}

#[test]
fn apply_writes_and_overwrites_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    std::fs::write(home.join("managed_config.toml"), "[cli]\nold = true\n").unwrap();

    let body = ManagedConfigResponse {
        deployment_id: None,
        team_id: None,
        managed_config: Some("[cli]\ntheme = \"dark\"\n".into()),
        requirements: Some("[features]\nweb_fetch = false\n".into()),
        ..Default::default()
    };
    assert!(apply_managed_config(home, &body).unwrap());

    assert_eq!(
        std::fs::read_to_string(home.join("managed_config.toml")).unwrap(),
        "[cli]\ntheme = \"dark\"\n",
        "managed_config is overwritten with the served content"
    );
    assert_eq!(
        std::fs::read_to_string(home.join("requirements.toml")).unwrap(),
        "[features]\nweb_fetch = false\n"
    );
}

#[test]
fn apply_removes_artifact_the_server_no_longer_serves() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    std::fs::write(home.join("requirements.toml"), "[features]\n").unwrap();

    let body = ManagedConfigResponse {
        deployment_id: None,
        team_id: None,
        managed_config: Some("[cli]\ntheme = \"dark\"\n".into()),
        requirements: None,
        ..Default::default()
    };
    assert!(apply_managed_config(home, &body).unwrap());

    assert!(home.join("managed_config.toml").exists());
    assert!(
        !home.join("requirements.toml").exists(),
        "an artifact the server no longer serves is removed"
    );

    let withdrawn = ManagedConfigResponse {
        deployment_id: None,
        team_id: None,
        managed_config: Some(String::new()),
        requirements: None,
        ..Default::default()
    };
    assert!(apply_managed_config(home, &withdrawn).unwrap());
    assert!(
        !home.join("managed_config.toml").exists(),
        "empty served content converges to absence"
    );

    assert!(!apply_managed_config(home, &withdrawn).unwrap());
}

#[cfg(unix)]
#[test]
fn apply_partial_write_failure_keeps_written_artifact() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    // A squat whose child can't be unlinked: the squat-clear and the rename both fail.
    let req = home.join("requirements.toml");
    std::fs::create_dir(&req).unwrap();
    std::fs::write(req.join("pin"), "x").unwrap();
    std::fs::set_permissions(&req, std::fs::Permissions::from_mode(0o500)).unwrap();
    if std::fs::remove_dir_all(&req).is_ok() {
        eprintln!("skipping: permissions not enforced (running as root?)");
        return;
    }

    let body = ManagedConfigResponse {
        deployment_id: None,
        team_id: None,
        managed_config: Some("[cli]\ninstaller = \"internal\"\n".into()),
        requirements: Some("[features]\nweb_fetch = false\n".into()),
        ..Default::default()
    };
    let result = apply_managed_config(home, &body);

    assert!(result.is_err(), "requirements write must fail");
    assert!(
        home.join("managed_config.toml").exists(),
        "the artifact that wrote successfully must be kept"
    );
    let _ = std::fs::set_permissions(&req, std::fs::Permissions::from_mode(0o700));
}

#[test]
fn apply_converges_over_a_squatting_directory() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    std::fs::create_dir(home.join("requirements.toml")).unwrap();
    std::fs::write(home.join("requirements.toml").join("junk"), "x").unwrap();
    std::fs::create_dir(home.join("managed_config.toml")).unwrap();

    let body = ManagedConfigResponse {
        deployment_id: None,
        team_id: None,
        managed_config: Some("[cli]\ntheme = \"dark\"\n".into()),
        requirements: None,
        ..Default::default()
    };
    assert!(apply_managed_config(home, &body).unwrap());
    assert_eq!(
        std::fs::read_to_string(home.join("managed_config.toml")).unwrap(),
        "[cli]\ntheme = \"dark\"\n",
        "the squatting directory is replaced by the served file"
    );
    assert!(
        !home.join("requirements.toml").exists(),
        "the squatting directory in a served-absent slot is removed"
    );
}

#[test]
fn remove_managed_config_files_tolerates_partial_existence() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    std::fs::write(home.join("requirements.toml"), "[features]\n").unwrap();
    std::fs::create_dir(home.join("managed_config.toml")).unwrap();
    std::fs::write(home.join("managed_config.toml").join("junk"), "x").unwrap();

    remove_managed_config_files(home);

    for f in [
        "requirements.toml",
        "managed_config.toml",
        "managed_config_cache.json",
        "managed_config.sig.json",
    ] {
        assert!(
            !home.join(f).exists(),
            "{f} must be gone after the purge (absent ones tolerated, dir squat removed)"
        );
    }
}

#[test]
fn staging_classifier_matches_only_the_write_deny_class() {
    use std::io::{Error, ErrorKind};
    for kind in [
        ErrorKind::PermissionDenied,
        ErrorKind::ReadOnlyFilesystem,
        ErrorKind::ResourceBusy,
    ] {
        assert!(
            write_failure_is_deny(&Error::from(kind)),
            "{kind:?} is the sandbox deny class and may stage"
        );
    }
    for kind in [
        ErrorKind::IsADirectory,
        ErrorKind::DirectoryNotEmpty,
        ErrorKind::StorageFull,
        ErrorKind::NotFound,
        ErrorKind::Other,
    ] {
        assert!(
            !write_failure_is_deny(&Error::from(kind)),
            "{kind:?} must propagate loudly, not stage"
        );
    }
}

#[test]
fn transport_failure_maps_to_managed_config_error() {
    use crate::http::{TransportFailure, TransportFailureKind};

    let unreachable = map_transport_failure(TransportFailure {
        kind: TransportFailureKind::Unreachable,
        detail: "connection refused".into(),
    });
    assert!(matches!(unreachable, ManagedConfigError::Network(_)));
    assert!(
        unreachable.is_retryable(),
        "an unreachable server is retried"
    );
    assert!(!unreachable.is_auth_rejection());

    let interrupted = map_transport_failure(TransportFailure {
        kind: TransportFailureKind::Interrupted,
        detail: "connection closed before message completed".into(),
    });
    assert!(matches!(
        interrupted,
        ManagedConfigError::ConnectionInterrupted(_)
    ));
    assert!(
        interrupted.is_retryable(),
        "an in-flight interruption is retried"
    );
    assert!(
        !interrupted.is_auth_rejection(),
        "a transport error is not an auth rejection"
    );

    let permanent = map_transport_failure(TransportFailure {
        kind: TransportFailureKind::Permanent,
        detail: "too many redirects".into(),
    });
    assert!(
        matches!(permanent, ManagedConfigError::RequestFailed(_)),
        "a client-side defect maps to RequestFailed, not InvalidResponse"
    );
    assert!(
        !permanent.is_retryable(),
        "a client-side defect is terminal and must not be retried"
    );
    assert!(!permanent.is_auth_rejection());

    let untrusted = map_transport_failure(TransportFailure {
        kind: TransportFailureKind::CertificateUntrusted,
        detail: "invalid peer certificate: UnknownIssuer".into(),
    });
    assert!(matches!(
        untrusted,
        ManagedConfigError::CertificateUntrusted(_)
    ));
    assert!(
        !untrusted.is_retryable(),
        "the same untrusted certificate will fail again until roots are installed"
    );

    let invalid = map_transport_failure(TransportFailure {
        kind: TransportFailureKind::CertificateInvalid,
        detail: "invalid peer certificate: Expired".into(),
    });
    assert!(matches!(invalid, ManagedConfigError::CertificateInvalid(_)));
    assert!(
        !invalid.is_retryable(),
        "an expired or wrong-host certificate will fail again; retrying cannot fix it"
    );
}

#[test]
fn certificate_detail_names_the_bundle_env_only_when_set() {
    assert_eq!(
        certificate_detail("UnknownIssuer".into(), Some("FUIGO_EXTRA_CA_BUNDLE"), 2),
        "UnknownIssuer; FUIGO_EXTRA_CA_BUNDLE is set: verify it includes the issuing root CA"
    );
    assert_eq!(
        certificate_detail("UnknownIssuer".into(), Some("FUIGO_EXTRA_CA_BUNDLE"), 0),
        "UnknownIssuer; FUIGO_EXTRA_CA_BUNDLE is set but no usable roots were loaded from it: check that the file is readable, contains PEM certificates, and is under the size cap"
    );
    assert_eq!(
        certificate_detail("UnknownIssuer".into(), None, 0),
        "UnknownIssuer"
    );
}

#[cfg(unix)]
#[test]
fn purge_keeps_marker_when_an_artifact_removal_fails() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    for name in MANAGED_ARTIFACT_FILES {
        std::fs::write(home.join(name), "x").unwrap();
    }
    std::fs::write(home.join(fuigo_config::MANAGED_CONFIG_CACHE_FILE), "{}").unwrap();

    // Unremovable squat: `remove_dir_all` can't unlink inside the read-only subdir.
    let squat = home.join("requirements.toml");
    std::fs::remove_file(&squat).unwrap();
    let locked_subdir = squat.join("locked");
    std::fs::create_dir_all(&locked_subdir).unwrap();
    std::fs::write(locked_subdir.join("pin"), "x").unwrap();
    let readonly = std::fs::Permissions::from_mode(0o555);
    std::fs::set_permissions(&locked_subdir, readonly).unwrap();
    if std::fs::remove_dir_all(&squat).is_ok() {
        // The fault can't be injected: read-only perms don't block removal (root/CI edge).
        eprintln!("skipping: permissions not enforced (running as root?)");
        return;
    }

    remove_managed_config_files(home);
    assert!(
        home.join(fuigo_config::MANAGED_CONFIG_CACHE_FILE).exists(),
        "a failed artifact removal must keep the marker (detector stays armed)"
    );

    std::fs::set_permissions(&locked_subdir, std::fs::Permissions::from_mode(0o755)).unwrap();
    remove_managed_config_files(home);
    for name in MANAGED_ARTIFACT_FILES {
        assert!(!home.join(name).exists(), "{name} must be purged");
    }
    assert!(
        !home.join(fuigo_config::MANAGED_CONFIG_CACHE_FILE).exists(),
        "with every artifact removed, the marker goes last"
    );
}

/// Audit R07: the revision floor is checked again under the apply lock. Two processes can both verify revisions 6
/// and 5 before either applies; once 6 is applied, the late 5 must not replace it (that would leave the installed
/// policy below the recorded floor, read as rolled back, and block session start).
#[test]
fn an_older_revision_verified_before_a_newer_apply_is_skipped_under_the_lock() {
    use fuigo_config::signed_policy::{SignatureEnvelope, SignedPayload};
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    // The other process already applied revision 6 for this team.
    let marker =
        serde_json::json!({ "synced_at": 1u64, "principal": "team-007", "highest_revision": 6u64 });
    std::fs::write(
        home.join(fuigo_config::MANAGED_CONFIG_CACHE_FILE),
        marker.to_string(),
    )
    .unwrap();
    let body = ManagedConfigResponse {
        managed_config: Some("[cli]\ntheme = \"dark\"\n".into()),
        requirements: Some("[features]\nweb_fetch = false\n".into()),
        ..Default::default()
    };
    let payload = SignedPayload {
        typ: fuigo_config::signed_policy::MANAGED_POLICY_TYP.into(),
        version: 1,
        deployment_id: None,
        team_id: Some("team-007".into()),
        managed_config: body.managed_config.clone(),
        requirements: body.requirements.clone(),
        fail_closed: false,
        expires_at: 4_000_000_000,
        nonce: String::new(),
        revision: 5,
        key_id: "v1".into(),
    };
    let verified = super::response::VerifiedEnvelope {
        sidecar: SignatureEnvelope {
            signed_payload: serde_json::to_string(&payload).unwrap(),
            signature: "c2ln".into(),
            key_id: "v1".into(),
        },
        payload,
    };
    let outcome = apply_under_lock(
        home,
        &body,
        Some(verified),
        super::response::ManagedConfigSource::TeamOauth,
        Some("team-007"),
        None,
        None,
    )
    .unwrap();
    assert!(
        matches!(outcome, super::response::ApplyOutcome::Skipped),
        "the late older revision must be skipped"
    );
    assert!(
        !home.join("managed_config.toml").exists(),
        "no policy file may change"
    );
    assert!(
        !home
            .join(fuigo_config::signed_policy::SIGNATURE_SIDECAR_FILE)
            .exists(),
        "the newer sidecar must stay in place"
    );
}

/// Review dfix5-3: the apply path itself writes a pre-upgrade marker's floor down before it replaces the sidecar. An old
/// team marker records team-007 at 20 for deployment A on disk; applying deployment B at revision 1 switches identity,
/// and deployment A's revision 19 must still be refused afterwards. Without the `persist_legacy_revision_floor_at` call
/// in `apply_under_lock`, A's floor went with its sidecar.
#[test]
fn apply_under_lock_keeps_an_old_marker_floor_across_an_identity_switch() {
    use fuigo_config::signed_policy::{SignatureEnvelope, SignedPayload};
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let payload = |deployment: &str, revision: u64| SignedPayload {
        typ: fuigo_config::signed_policy::MANAGED_POLICY_TYP.into(),
        version: 1,
        deployment_id: Some(deployment.into()),
        team_id: Some("team-007".into()),
        managed_config: Some("[cli]\ntheme = \"dark\"\n".into()),
        requirements: None,
        fail_closed: false,
        expires_at: 4_000_000_000,
        nonce: String::new(),
        revision,
        key_id: "v1".into(),
    };
    let envelope = |payload: &SignedPayload| SignatureEnvelope {
        signed_payload: serde_json::to_string(payload).unwrap(),
        signature: "c2ln".into(),
        key_id: "v1".into(),
    };
    // Deployment A's policy (revision 20) is on disk, with the pre-upgrade marker that has one floor for the team.
    fuigo_config::signed_policy::write_sidecar(home, &envelope(&payload("dep-A", 20))).unwrap();
    let marker = serde_json::json!({ "synced_at": 1u64, "principal": "team-007", "fail_closed": true, "highest_revision": 20u64 });
    std::fs::write(
        home.join(fuigo_config::MANAGED_CONFIG_CACHE_FILE),
        marker.to_string(),
    )
    .unwrap();

    let b1 = payload("dep-B", 1);
    let body = ManagedConfigResponse {
        managed_config: b1.managed_config.clone(),
        ..Default::default()
    };
    let verified = super::response::VerifiedEnvelope {
        sidecar: envelope(&b1),
        payload: b1,
    };
    let outcome = apply_under_lock(
        home,
        &body,
        Some(verified),
        super::response::ManagedConfigSource::TeamOauth,
        Some("team-007"),
        None,
        None,
    )
    .unwrap();
    assert!(
        matches!(outcome, super::response::ApplyOutcome::Applied { .. }),
        "B1 applies"
    );
    let err = fuigo_config::signed_policy::check_revision_floor_at(home, &payload("dep-A", 19))
        .expect_err("deployment A's revision 19 is below the floor the first apply wrote down");
    assert!(
        matches!(
            err,
            fuigo_config::signed_policy::SigError::RolledBack {
                got: 19,
                highest: 20
            }
        ),
        "A19 after A20 then B1: {err:?}"
    );
}

/// Delta review D3-04: when the old marker's floor cannot be written down, the apply stops with the policy on disk
/// untouched, so deployment A's sidecar (and with it A's floor) is not replaced by B's.
#[test]
fn apply_under_lock_refuses_to_replace_the_policy_when_the_floor_cannot_be_persisted() {
    use fuigo_config::signed_policy::{SignatureEnvelope, SignedPayload};
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let payload = |deployment: &str, revision: u64| SignedPayload {
        typ: fuigo_config::signed_policy::MANAGED_POLICY_TYP.into(),
        version: 1,
        deployment_id: Some(deployment.into()),
        team_id: Some("team-007".into()),
        managed_config: Some("[cli]\ntheme = \"dark\"\n".into()),
        requirements: None,
        fail_closed: false,
        expires_at: 4_000_000_000,
        nonce: String::new(),
        revision,
        key_id: "v1".into(),
    };
    let envelope = |payload: &SignedPayload| SignatureEnvelope {
        signed_payload: serde_json::to_string(payload).unwrap(),
        signature: "c2ln".into(),
        key_id: "v1".into(),
    };
    fuigo_config::signed_policy::write_sidecar(home, &envelope(&payload("dep-A", 20))).unwrap();
    let marker = serde_json::json!({ "synced_at": 1u64, "principal": "team-007", "fail_closed": true, "highest_revision": 20u64 });
    std::fs::write(
        home.join(fuigo_config::MANAGED_CONFIG_CACHE_FILE),
        marker.to_string(),
    )
    .unwrap();
    let sidecar_before =
        std::fs::read(home.join(fuigo_config::signed_policy::SIGNATURE_SIDECAR_FILE)).unwrap();

    let b1 = payload("dep-B", 1);
    let body = ManagedConfigResponse {
        managed_config: b1.managed_config.clone(),
        ..Default::default()
    };
    let verified = super::response::VerifiedEnvelope {
        sidecar: envelope(&b1),
        payload: b1,
    };
    let result = {
        // Only the marker's own write fails: the policy files could still be written, so a stop here is the floor's doing.
        let _fault = fuigo_config::fs_atomic::stage_fault::fail_writes_under(
            &home.join(fuigo_config::MANAGED_CONFIG_CACHE_FILE),
        );
        apply_under_lock(
            home,
            &body,
            Some(verified),
            super::response::ManagedConfigSource::TeamOauth,
            Some("team-007"),
            None,
            None,
        )
    };
    assert!(result.is_err(), "the apply must fail");
    assert_eq!(
        std::fs::read(home.join(fuigo_config::signed_policy::SIGNATURE_SIDECAR_FILE)).unwrap(),
        sidecar_before,
        "deployment A's sidecar must stay"
    );
    assert!(
        !home.join("managed_config.toml").exists(),
        "no policy file may change"
    );
}

#[test]
fn served_principal_prefers_deployment_id() {
    use fuigo_config::signed_policy::SignedPayload;
    let payload = |dep: Option<&str>, team: Option<&str>| SignedPayload {
        typ: fuigo_config::signed_policy::MANAGED_POLICY_TYP.into(),
        version: 1,
        deployment_id: dep.map(Into::into),
        team_id: team.map(Into::into),
        managed_config: None,
        requirements: None,
        fail_closed: false,
        expires_at: 0,
        nonce: String::new(),
        revision: 0,
        key_id: "v1".into(),
    };
    assert_eq!(
        served_principal_of(&payload(Some("dep-1"), Some("team-007"))),
        Some("dep-1")
    );
    assert_eq!(
        served_principal_of(&payload(None, Some("team-007"))),
        Some("team-007")
    );
    assert_eq!(served_principal_of(&payload(None, None)), None);
}

#[test]
fn claim_persists_only_when_bound_to_served_principal() {
    let claim = |principal: &str| fuigo_config::signed_policy::ManagedIdentityClaim {
        typ: fuigo_config::signed_policy::MANAGED_IDENTITY_TYP.into(),
        principal: principal.into(),
        fail_closed: true,
        expires_at: 4_000_000_000,
        key_id: "v1".into(),
    };
    assert!(claim_binds_to(&claim("team-007"), Some("team-007")));
    assert!(!claim_binds_to(&claim("team-evil"), Some("team-007")));
    assert!(!claim_binds_to(&claim("team-007"), None));
}

#[test]
fn absent_claim_is_skipped() {
    assert!(verified_claim_sidecar(&ManagedConfigResponse::default(), Some("team-007")).is_none());
}

#[test]
fn auth_mode_classification() {
    use fuigo_telemetry::startup::AuthMode;
    let err = || std::io::Error::other("unreadable");
    assert_eq!(auth_mode(true, &Ok(true)), AuthMode::Deployment);
    assert_eq!(auth_mode(true, &Err(err())), AuthMode::Deployment);
    assert_eq!(auth_mode(false, &Ok(true)), AuthMode::Team);
    assert_eq!(auth_mode(false, &Ok(false)), AuthMode::Personal);
    assert_eq!(auth_mode(false, &Err(err())), AuthMode::Unknown);
}

#[test]
fn managed_config_gate_ignores_the_overlay_in_both_directions() {
    use crate::config::ConfigLayers;

    fn features_managed_config(v: bool) -> toml::Value {
        toml::from_str(&format!("[features]\nmanaged_config = {v}\n")).unwrap()
    }

    let mut layers = ConfigLayers {
        user: features_managed_config(true),
        env_overlay: Some(features_managed_config(false)),
        ..Default::default()
    };
    assert_eq!(managed_config_enabled_from_layers(&layers), Some(true));

    layers.user = features_managed_config(false);
    layers.env_overlay = Some(features_managed_config(true));
    assert_eq!(managed_config_enabled_from_layers(&layers), Some(false));

    layers.user = toml::Value::Table(Default::default());
    layers.env_overlay = Some(features_managed_config(false));
    assert_eq!(managed_config_enabled_from_layers(&layers), None);
}

/// P147 (e2e C1): the orphan clear at agent start deletes the user-tier policy files. A file Fuigo has no record of
/// syncing (no sync marker) is not Fuigo's: it is moved aside with its content intact, never deleted. Fuigo's own synced
/// copies (marker present) are still removed, as before.
#[test]
fn a_policy_file_fuigo_did_not_sync_is_moved_aside_not_deleted() {
    let backups = |home: &std::path::Path, name: &str| -> Vec<String> {
        std::fs::read_dir(home)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|f| f.starts_with(&format!("{name}.user-")) && f.ends_with(".bak"))
            .collect()
    };
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    std::fs::write(home.join("requirements.toml"), "# mine p147\n").unwrap();
    std::fs::write(home.join("managed_config.toml"), "# my managed p147\n").unwrap();

    remove_managed_config_files(home);

    for (name, content) in [
        ("requirements.toml", "# mine p147\n"),
        ("managed_config.toml", "# my managed p147\n"),
    ] {
        assert!(!home.join(name).exists(), "{name} must stop applying");
        let found = backups(home, name);
        assert_eq!(
            found.len(),
            1,
            "{name}: exactly one backup expected: {found:?}"
        );
        assert_eq!(
            std::fs::read_to_string(home.join(&found[0])).unwrap(),
            content,
            "{name}: backup content"
        );
    }

    // Control: Fuigo's own synced copy (marker present) is removed without a backup.
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    std::fs::write(home.join("requirements.toml"), "[features]\n").unwrap();
    std::fs::write(
        home.join(fuigo_config::MANAGED_CONFIG_CACHE_FILE),
        r#"{"had_requirements":true}"#,
    )
    .unwrap();
    remove_managed_config_files(home);
    assert!(!home.join("requirements.toml").exists());
    assert!(
        backups(home, "requirements.toml").is_empty(),
        "a synced copy is Fuigo's and gets no backup"
    );

    // Astra r2: a marker whose sync did not serve the file, or a corrupt one, is no record of writing it.
    for marker in [
        r#"{"had_managed_config":true,"had_requirements":false}"#,
        "not json",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::write(home.join("requirements.toml"), "# hand-made later p147\n").unwrap();
        std::fs::write(home.join(fuigo_config::MANAGED_CONFIG_CACHE_FILE), marker).unwrap();
        remove_managed_config_files(home);
        assert_eq!(
            backups(home, "requirements.toml").len(),
            1,
            "marker {marker}: the hand-made file was not backed up"
        );
    }
}

/// The sandbox makes empty `managed_config.toml` and `requirements.toml` slots on every start. An empty file Fuigo did
/// not sync holds nothing to keep: the orphan clear and an apply that serves neither file leave it in place and write
/// no backup, so restarts do not pile up `.user-<time>.bak` copies.
#[test]
fn an_empty_unsynced_slot_is_left_alone_and_never_backed_up() {
    let bak_count = |home: &std::path::Path| {
        std::fs::read_dir(home)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".bak"))
            .count()
    };
    let slots = |home: &std::path::Path| {
        for name in ["managed_config.toml", "requirements.toml"] {
            std::fs::write(home.join(name), "").unwrap();
        }
    };
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    for _ in 0..3 {
        slots(home);
        remove_managed_config_files(home);
    }
    let withdrawn = ManagedConfigResponse {
        deployment_id: None,
        team_id: None,
        ..Default::default()
    };
    assert!(!apply_managed_config(home, &withdrawn).unwrap());
    assert_eq!(bak_count(home), 0, "an empty slot is never backed up");
    for name in ["managed_config.toml", "requirements.toml"] {
        assert!(home.join(name).is_file(), "{name}: the empty slot stays");
    }

    // A served file replaces the empty slot, still without a backup
    let served = ManagedConfigResponse {
        deployment_id: None,
        team_id: None,
        requirements: Some("[features]\n".into()),
        ..Default::default()
    };
    assert!(apply_managed_config(home, &served).unwrap());
    assert_eq!(
        std::fs::read_to_string(home.join("requirements.toml")).unwrap(),
        "[features]\n"
    );
    assert_eq!(bak_count(home), 0);
}

/// P147: the first sync for a team does not overwrite a user's own file either: it is moved aside, then the served
/// content is written.
#[test]
fn the_first_sync_moves_a_users_own_file_aside_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    std::fs::write(home.join("managed_config.toml"), "# hand-written p147\n").unwrap();
    let body = ManagedConfigResponse {
        deployment_id: None,
        team_id: None,
        managed_config: Some("[cli]\ntheme = \"dark\"\n".into()),
        ..Default::default()
    };
    assert!(apply_managed_config(home, &body).unwrap());
    assert_eq!(
        std::fs::read_to_string(home.join("managed_config.toml")).unwrap(),
        "[cli]\ntheme = \"dark\"\n"
    );
    let kept: Vec<_> = std::fs::read_dir(home)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("managed_config.toml.user-")
        })
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect();
    assert_eq!(kept, vec!["# hand-written p147\n".to_owned()]);
}

/// P147 (Astra r1): only a regular marker file is a record of a sync; a directory squatting at the marker path does
/// not stop the backup. And the backup is a copy: when the served set withdraws the file, the apply still reports the
/// removal as a change.
#[test]
fn a_squatting_marker_is_no_record_and_a_withdrawal_still_counts_as_a_change() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    std::fs::create_dir(home.join(fuigo_config::MANAGED_CONFIG_CACHE_FILE)).unwrap();
    std::fs::write(home.join("requirements.toml"), "# mine p147 squat\n").unwrap();
    let withdrawn = ManagedConfigResponse {
        deployment_id: None,
        team_id: None,
        ..Default::default()
    };
    assert!(
        apply_managed_config(home, &withdrawn).unwrap(),
        "removing the active file is a change"
    );
    assert!(!home.join("requirements.toml").exists());
    let backups: Vec<_> = std::fs::read_dir(home)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("requirements.toml.user-")
        })
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect();
    assert_eq!(backups, vec!["# mine p147 squat\n".to_owned()]);
}

/// P167 (S17): with the login at a custom `FUIGO_AUTH_PATH`, the startup orphan clear must see that team login and
/// keep the organisation's policy files. Before the fix it read `$FUIGO_HOME/auth.json`, found nothing, and deleted
/// Fuigo's synced `managed_config.toml` / `requirements.toml` on every start.
#[test]
fn p167_clear_orphan_keeps_policy_when_the_login_lives_at_a_custom_auth_path() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    let home = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let auth_path = elsewhere.path().join("custom-auth.json");
    let _home = EnvGuard::set("FUIGO_HOME", home.path());
    let _auth_path = EnvGuard::set("FUIGO_AUTH_PATH", &auth_path);
    let _inline = EnvGuard::unset("FUIGO_AUTH");
    let _deploy = EnvGuard::unset("FUIGO_DEPLOYMENT_KEY");
    let _switch = EnvGuard::unset("FUIGO_MANAGED_CONFIG");

    let team = crate::auth::FuigoAuth {
        principal_type: Some("Team".into()),
        team_id: Some("team-p167".into()),
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(24)),
        create_time: chrono::Utc::now(),
        ..crate::auth::FuigoAuth::test_default()
    };
    let store: std::collections::BTreeMap<String, crate::auth::FuigoAuth> =
        [("fuigo.com".to_owned(), team)].into_iter().collect();
    std::fs::write(&auth_path, serde_json::to_string(&store).unwrap()).unwrap();
    assert!(
        !home.path().join("auth.json").exists(),
        "no login at the default path"
    );

    // Fuigo's own synced copies (marker present): an orphan clear would delete them without a backup.
    let policy = "[features]\n# org policy p167\n";
    std::fs::write(home.path().join("managed_config.toml"), policy).unwrap();
    std::fs::write(home.path().join("requirements.toml"), policy).unwrap();
    std::fs::write(
        home.path().join(fuigo_config::MANAGED_CONFIG_CACHE_FILE),
        r#"{"had_managed_config":true,"had_requirements":true}"#,
    )
    .unwrap();

    assert!(
        team_principal_signed_in().unwrap(),
        "the team login at FUIGO_AUTH_PATH is signed in"
    );
    assert_eq!(active_team_id_any_expiry().as_deref(), Some("team-p167"));
    assert!(
        read_active_team_auth().is_some(),
        "the active team auth is read from FUIGO_AUTH_PATH"
    );

    clear_orphan();

    for name in ["managed_config.toml", "requirements.toml"] {
        assert_eq!(
            std::fs::read_to_string(home.path().join(name))
                .ok()
                .as_deref(),
            Some(policy),
            "{name} must survive startup when the login lives at a custom auth path"
        );
    }
}

/// Names in `home` other than the lock, sorted.
fn home_files(home: &std::path::Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(home)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != "managed_config.lock")
        .collect();
    names.sort();
    names
}

/// With no organisation and no trace of a sync, the user's own policy files stay in place on every start.
#[test]
fn clear_orphan_keeps_hand_made_policy_files_on_every_start() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let _home = EnvGuard::set("FUIGO_HOME", home);
    let _auth_path = EnvGuard::unset("FUIGO_AUTH_PATH");
    let _inline = EnvGuard::unset("FUIGO_AUTH");
    let _deploy = EnvGuard::unset("FUIGO_DEPLOYMENT_KEY");
    let files = ["managed_config.toml", "requirements.toml"];
    for name in files {
        std::fs::write(home.join(name), "[features]\n# mine\n").unwrap();
    }
    for start in 1..=2 {
        clear_orphan();
        assert_eq!(home_files(home), files, "start {start}");
        for name in files {
            assert_eq!(
                std::fs::read_to_string(home.join(name)).unwrap(),
                "[features]\n# mine\n",
                "start {start}: {name}"
            );
        }
    }
    // Signing in later hands the slot to the organisation: the first sync saves the user's file, then replaces it.
    let body = ManagedConfigResponse {
        deployment_id: None,
        team_id: None,
        requirements: Some("[features]\n# org\n".into()),
        ..Default::default()
    };
    assert!(apply_managed_config(home, &body).unwrap());
    assert_eq!(
        std::fs::read_to_string(home.join("requirements.toml")).unwrap(),
        "[features]\n# org\n"
    );
    let left = home_files(home);
    assert_eq!(left.len(), 3, "{left:?}");
    assert!(left[0].starts_with("managed_config.toml.user-"), "{left:?}");
    assert!(left[2].starts_with("requirements.toml.user-"), "{left:?}");
}

/// After sign-out the synced files go. Each trace listed here counts as synced: the policy file goes, with a backup
/// unless the marker records it. A file the user writes afterwards stays. A first sync cut short before it wrote a
/// signature or the marker leaves no trace and is not covered.
#[test]
fn clear_orphan_removes_policy_files_wherever_a_sync_left_a_trace() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let _home = EnvGuard::set("FUIGO_HOME", home);
    let _auth_path = EnvGuard::unset("FUIGO_AUTH_PATH");
    let _inline = EnvGuard::unset("FUIGO_AUTH");
    let _deploy = EnvGuard::unset("FUIGO_DEPLOYMENT_KEY");
    let req = home.join("requirements.toml");
    let marker = fuigo_config::MANAGED_CONFIG_CACHE_FILE;
    let sig = fuigo_config::signed_policy::SIGNATURE_SIDECAR_FILE;
    let identity = fuigo_config::signed_policy::MANAGED_IDENTITY_SIDECAR_FILE;

    // A complete sync, then sign-out: everything goes, without a backup.
    for name in MANAGED_ARTIFACT_FILES {
        std::fs::write(home.join(name), "[features]\n").unwrap();
    }
    std::fs::write(
        home.join(marker),
        r#"{"had_managed_config":true,"had_requirements":true}"#,
    )
    .unwrap();
    clear_orphan();
    assert_eq!(home_files(home), Vec::<String>::new());

    let tmp = format!("{sig}.1.2.tmp");
    for (trace, content) in [
        (marker, "not json"),
        (marker, "{}"),
        (
            marker,
            r#"{"had_managed_config":true,"had_requirements":false}"#,
        ),
        (sig, "{}"),
        (identity, "{}"),
        (tmp.as_str(), "{"),
        ("staged/managed_config_refresh.json", "{}"),
    ] {
        std::fs::create_dir_all(home.join("staged")).unwrap();
        std::fs::write(home.join(trace), content).unwrap();
        std::fs::write(&req, "[features]\n# org\n").unwrap();
        clear_orphan();
        assert!(!req.exists(), "{trace} {content}: the leftover must go");
        assert!(!home.join(trace).exists(), "{trace} {content}: trace");
        let mut left = home_files(home);
        left.retain(|n| n != "staged");
        assert_eq!(left.len(), 1, "{trace} {content}: one backup: {left:?}");
        std::fs::remove_file(home.join(&left[0])).unwrap();

        std::fs::write(&req, "[features]\n# mine\n").unwrap();
        clear_orphan();
        assert_eq!(
            std::fs::read_to_string(&req).ok().as_deref(),
            Some("[features]\n# mine\n"),
            "{trace} {content}: a file written after the cleanup is the user's"
        );
    }

    // A directory at the marker path is a trace too.
    std::fs::create_dir(home.join(marker)).unwrap();
    clear_orphan();
    assert!(!req.exists() && !home.join(marker).exists());

    // A fail-closed file is kept, with or without a marker, and no backup piles up.
    for name in home_files(home).iter().filter(|n| n.ends_with(".bak")) {
        std::fs::remove_file(home.join(name)).unwrap();
    }
    std::fs::write(&req, "fail_closed = true\n").unwrap();
    clear_orphan();
    std::fs::write(home.join(marker), r#"{"had_requirements":true}"#).unwrap();
    clear_orphan();
    assert_eq!(home_files(home), [marker, "requirements.toml", "staged"]);
}

/// Without a marker the sidecar is the only sign that a leftover came from a sync: it stays until the file is gone.
#[cfg(unix)]
#[test]
fn a_failed_cleanup_without_a_marker_keeps_the_sidecar() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let sig = home.join(fuigo_config::signed_policy::SIGNATURE_SIDECAR_FILE);
    std::fs::write(&sig, "{}").unwrap();
    let locked = home.join("requirements.toml").join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(locked.join("pin"), "x").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    if std::fs::write(locked.join("probe"), "x").is_ok() {
        eprintln!("skipping: permissions not enforced (running as root?)");
        return;
    }

    remove_managed_config_files(home);
    assert!(sig.exists(), "the leftover must stay recognisable");

    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    remove_managed_config_files(home);
    assert!(!sig.exists() && !home.join("requirements.toml").exists());
}

/// A leftover trace without a marker sends the cleanup in; an empty slot the sync never wrote still stays.
#[test]
fn cleanup_without_a_marker_removes_the_trace_and_keeps_an_empty_slot() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let sig = home.join(fuigo_config::signed_policy::SIGNATURE_SIDECAR_FILE);
    std::fs::write(&sig, "{}").unwrap();
    let slot = home.join("requirements.toml");
    std::fs::write(&slot, "").unwrap();

    remove_managed_config_files(home);
    assert!(!sig.exists(), "the trace goes");
    assert!(slot.exists(), "the empty slot stays");
}

#[cfg(unix)]
mod lock_modes {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn mode(p: &std::path::Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn new_managed_config_lock_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let _l = try_lock_managed_config(dir.path()).expect("lock");
        assert_eq!(mode(&dir.path().join("managed_config.lock")) & 0o077, 0);
    }

    #[test]
    fn existing_wide_managed_config_lock_is_tightened() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("managed_config.lock");
        std::fs::write(&p, b"").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        let _l = try_lock_managed_config(dir.path()).expect("lock");
        assert_eq!(mode(&p), 0o600);
    }

    #[test]
    fn managed_config_lock_symlink_target_mode_is_not_changed() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let target = other.path().join("target");
        std::fs::write(&target, b"").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&target, dir.path().join("managed_config.lock")).unwrap();
        let _l = try_lock_managed_config(dir.path()).expect("lock");
        assert_eq!(mode(&target), 0o644);
    }
}
