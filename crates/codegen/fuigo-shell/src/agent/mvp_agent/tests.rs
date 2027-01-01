use super::*;
/// Build an unsigned JWT with a `tier` claim (header.payload.sig base64url).
fn jwt_with_tier(tier: u64) -> String {
    use base64::Engine;
    let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let header = enc.encode(br#"{"alg":"none"}"#);
    let payload = enc.encode(format!(r#"{{"tier":{tier}}}"#).as_bytes());
    format!("{header}.{payload}.sig")
}
#[test]
fn jwt_tier_claim_maps_free_and_paid() {
    assert_eq!(jwt_tier_claim(&jwt_with_tier(0)).as_deref(), Some("free"));
    assert_eq!(
        jwt_tier_claim(&jwt_with_tier(1)).as_deref(),
        Some("superfuigo")
    );
    assert_eq!(
        jwt_tier_claim(&jwt_with_tier(2)).as_deref(),
        Some("x_basic")
    );
    assert_eq!(
        jwt_tier_claim(&jwt_with_tier(3)).as_deref(),
        Some("x_premium")
    );
    assert_eq!(
        jwt_tier_claim(&jwt_with_tier(4)).as_deref(),
        Some("x_premium_plus")
    );
    assert_eq!(
        jwt_tier_claim(&jwt_with_tier(5)).as_deref(),
        Some("superfuigo_heavy")
    );
    assert_eq!(
        jwt_tier_claim(&jwt_with_tier(6)).as_deref(),
        Some("superfuigo_lite")
    );
    assert_eq!(
        jwt_tier_claim(&jwt_with_tier(7)).as_deref(),
        Some("superfuigo_plus")
    );
    assert_eq!(jwt_tier_claim(&jwt_with_tier(9)).as_deref(), Some("9"));
    assert_eq!(jwt_tier_claim(&jwt_with_tier(99)).as_deref(), Some("99"));
}
fn auth_with_mode(mode: crate::auth::AuthMode, key: &str) -> crate::auth::FuigoAuth {
    crate::auth::FuigoAuth {
        key: key.into(),
        auth_mode: mode,
        create_time: chrono::Utc::now(),
        user_id: "u".into(),
        email: None,
        first_name: None,
        last_name: None,
        profile_image_asset_id: None,
        principal_type: None,
        principal_id: None,
        team_id: None,
        team_name: None,
        team_role: None,
        organization_id: None,
        organization_name: None,
        organization_role: None,
        user_blocked_reason: None,
        team_blocked_reasons: vec![],
        coding_data_retention_opt_out: false,
        has_fuigo_code_access: None,
        login_generation: None,
        external_provider_id: None,
        login_snapshot: None,
        refresh_token: None,
        expires_at: None,
        oidc_issuer: None,
        oidc_client_id: None,
    }
}
#[test]
fn resolve_subscription_tier_prefers_display_then_api_key_then_jwt() {
    assert_eq!(
        resolve_subscription_tier_for_telemetry(Some("Free".into()), None).as_deref(),
        Some("Free")
    );
    let api = auth_with_mode(crate::auth::AuthMode::ApiKey, "fuigo-not-a-jwt");
    assert_eq!(
        resolve_subscription_tier_for_telemetry(Some("  ".into()), Some(&api)).as_deref(),
        Some("api_key")
    );
    assert_eq!(
        resolve_subscription_tier_for_telemetry(None, Some(&api)).as_deref(),
        Some("api_key")
    );
    let oauth = auth_with_mode(crate::auth::AuthMode::Oidc, &jwt_with_tier(0));
    assert_eq!(
        resolve_subscription_tier_for_telemetry(None, Some(&oauth)).as_deref(),
        Some("free")
    );
    assert_ne!(
        resolve_subscription_tier_for_telemetry(None, Some(&api)).as_deref(),
        Some("free")
    );
}
/// Maps the JWT tier claim to the `/user` tier name to gate the post-unblock catalog refresh (a stale older paid claim must not skip retry).
#[test]
fn jwt_claim_matches_user_subscription_tier_known_pairs() {
    let cases = [
        ("superfuigo", "GrokPro"),
        ("x_basic", "XBasic"),
        ("x_premium", "XPremium"),
        ("x_premium_plus", "XPremiumPlus"),
        ("superfuigo_heavy", "SuperGrokPro"),
        ("9", "EnterpriseMystery"),
        ("superfuigo_lite", "SuperGrokLite"),
        ("superfuigo_plus", "SuperGrokPlus"),
    ];
    for (claim, user_tier) in cases {
        assert!(
            jwt_claim_matches_user_subscription_tier(claim, user_tier),
            "{claim} should match {user_tier}"
        );
    }
}
/// The tier-1 `/user` value is the provider's spelling, `GrokPro`. The 1.0.1 mechanical rebrand
/// rewrote it to `FuigoPro`, a string the provider can never send, so a tier-1 subscriber's
/// post-unblock catalog refresh always fell through to the numeric arm and never matched.
/// Every string compared against a provider response keeps the provider's spelling.
#[test]
fn tier_one_matches_the_providers_grokpro_wire_value_not_a_rebranded_one() {
    assert!(
        jwt_claim_matches_user_subscription_tier("superfuigo", "GrokPro"),
        "the provider's tier-1 wire value `GrokPro` must match the tier-1 JWT claim"
    );
    assert!(
        !jwt_claim_matches_user_subscription_tier("superfuigo", "FuigoPro"),
        "`FuigoPro` is a rebrand artefact, not a wire value; nothing may match it"
    );
}
#[test]
fn jwt_claim_matches_user_subscription_tier_rejects_stale_and_unknown() {
    assert!(!jwt_claim_matches_user_subscription_tier(
        "x_basic",
        "SuperGrokPro"
    ));
    assert!(!jwt_claim_matches_user_subscription_tier(
        "superfuigo",
        "SuperGrokPro"
    ));
    assert!(!jwt_claim_matches_user_subscription_tier(
        "superfuigo",
        "SuperGrokPlus"
    ));
    assert!(!jwt_claim_matches_user_subscription_tier(
        "superfuigo_heavy",
        "SuperGrokPlus"
    ));
    assert!(!jwt_claim_matches_user_subscription_tier("free", "GrokPro"));
    assert!(!jwt_claim_matches_user_subscription_tier("", "XPremium"));
    assert!(!jwt_claim_matches_user_subscription_tier(
        "superfuigo_heavy",
        "EnterpriseMystery"
    ));
    assert!(!jwt_claim_matches_user_subscription_tier(
        "0",
        "EnterpriseMystery"
    ));
}
/// Single-flight flag must clear on Drop even if the retry task panics / aborts mid-backoff (guards against the flag stuck true forever).
#[test]
fn post_unblock_jwt_retry_in_flight_guard_clears_on_drop() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let flag = Arc::new(AtomicBool::new(true));
    {
        let _guard = PostUnblockJwtRetryInFlightGuard { flag: flag.clone() };
        assert!(flag.load(Ordering::Acquire));
    }
    assert!(
        !flag.load(Ordering::Acquire),
        "Drop must release post_unblock_jwt_retry_in_flight"
    );
    let flag = Arc::new(AtomicBool::new(true));
    let flag_for_catch = flag.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = PostUnblockJwtRetryInFlightGuard {
            flag: flag_for_catch,
        };
        panic!("simulate retry task panic");
    }));
    assert!(result.is_err());
    assert!(
        !flag.load(Ordering::Acquire),
        "Drop must release flag on panic unwind"
    );
}
mod hunk_tracking_mode {
    use super::super::{plan_hunk_tracking, resolve_hunk_tracking_mode};
    use fuigo_hunk_tracker::TrackingMode;
    #[test]
    fn off_and_disabled_disable_tracking() {
        assert_eq!(resolve_hunk_tracking_mode(Some("off")), None);
        assert_eq!(resolve_hunk_tracking_mode(Some("disabled")), None);
    }
    #[test]
    fn matching_is_case_insensitive_and_trimmed() {
        assert_eq!(resolve_hunk_tracking_mode(Some("OFF")), None);
        assert_eq!(resolve_hunk_tracking_mode(Some("  Off ")), None);
        assert_eq!(resolve_hunk_tracking_mode(Some("DISABLED")), None);
        assert_eq!(
            resolve_hunk_tracking_mode(Some("Agent_Only")),
            Some(TrackingMode::AgentOnly)
        );
        assert_eq!(
            resolve_hunk_tracking_mode(Some(" ALL_DIRTY ")),
            Some(TrackingMode::AllDirty)
        );
    }
    #[test]
    fn recognized_modes_parse() {
        assert_eq!(
            resolve_hunk_tracking_mode(Some("agent_only")),
            Some(TrackingMode::AgentOnly)
        );
        assert_eq!(
            resolve_hunk_tracking_mode(Some("all_dirty")),
            Some(TrackingMode::AllDirty)
        );
    }
    #[test]
    fn parser_absent_returns_none_policy_defaults_in_plan() {
        assert_eq!(resolve_hunk_tracking_mode(None), None);
        assert_eq!(resolve_hunk_tracking_mode(Some("")), None);
        assert_eq!(
            resolve_hunk_tracking_mode(Some("bogus")),
            Some(TrackingMode::AllDirty)
        );
    }
    #[test]
    fn plan_disables_actor_forward_and_loc_together() {
        for off in ["off", "disabled", "OFF"] {
            let plan = plan_hunk_tracking(Some(off));
            assert_eq!(plan.actor_mode, None, "{off} must not spawn the actor");
            assert!(!plan.enabled(), "{off} must disable the forward + LOC sink");
        }
    }
    #[test]
    fn plan_enables_actor_and_forward_for_active_modes() {
        for (mode, expected) in [
            ("agent_only", TrackingMode::AgentOnly),
            ("all_dirty", TrackingMode::AllDirty),
            ("bogus", TrackingMode::AllDirty),
        ] {
            let plan = plan_hunk_tracking(Some(mode));
            assert_eq!(plan.actor_mode, Some(expected));
            assert!(plan.enabled());
        }
        let plan = plan_hunk_tracking(None);
        assert_eq!(plan.actor_mode, None);
        assert!(!plan.enabled());
    }
}
mod capture {
    use tokio::sync::mpsc;
    use tracing::Subscriber;
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
    use tracing_subscriber::registry::LookupSpan;
    pub(crate) struct CapturedEvent {
        pub level: tracing::Level,
        pub fields: String,
    }
    pub(crate) struct Captured {
        pub events_rx: mpsc::UnboundedReceiver<CapturedEvent>,
        _guard: tracing::subscriber::DefaultGuard,
    }
    pub(crate) fn capture() -> Captured {
        let (tx, rx) = mpsc::unbounded_channel();
        let subscriber = tracing_subscriber::registry().with(CaptureLayer { tx });
        let guard = tracing::subscriber::set_default(subscriber);
        Captured {
            events_rx: rx,
            _guard: guard,
        }
    }
    struct CaptureLayer {
        tx: mpsc::UnboundedSender<CapturedEvent>,
    }
    impl<S> Layer<S> for CaptureLayer
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
            let mut v = Visitor::default();
            event.record(&mut v);
            let _ = self.tx.send(CapturedEvent {
                level: *event.metadata().level(),
                fields: v.out,
            });
        }
    }
    #[derive(Default)]
    struct Visitor {
        out: String,
    }
    impl tracing::field::Visit for Visitor {
        fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
            if !self.out.is_empty() {
                self.out.push(' ');
            }
            self.out.push_str(f.name());
            self.out.push('=');
            self.out.push_str(&format!("{v:?}"));
        }
        fn record_str(&mut self, f: &tracing::field::Field, v: &str) {
            if !self.out.is_empty() {
                self.out.push(' ');
            }
            self.out.push_str(f.name());
            self.out.push('=');
            self.out.push_str(v);
        }
    }
}
#[test]
fn warn_on_missing_parent_session_emits_when_session_absent() {
    let captured = capture::capture();
    warn_on_missing_parent_session_for_validate_type("ghost-session", false);
    let mut rx = captured.events_rx;
    let mut saw = false;
    while let Ok(event) = rx.try_recv() {
        if event.level == tracing::Level::WARN
            && event
                .fields
                .contains("ValidateType received for unknown parent session")
            && event.fields.contains("parent_session_id=ghost-session")
        {
            saw = true;
            break;
        }
    }
    assert!(saw, "warn must fire");
}
#[test]
fn warn_on_missing_parent_session_silent_when_session_present() {
    let captured = capture::capture();
    warn_on_missing_parent_session_for_validate_type("real-session", true);
    let mut rx = captured.events_rx;
    assert!(rx.try_recv().is_err());
}
#[tokio::test(flavor = "current_thread")]
async fn broadcast_refresh_skill_baseline_sends_one_message_per_sender() {
    let mut receivers = Vec::new();
    let mut senders = Vec::new();
    for _ in 0..3 {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        senders.push(tx);
        receivers.push(rx);
    }
    MvpAgent::broadcast_refresh_skill_baseline(senders);
    for mut rx in receivers {
        assert!(matches!(
            rx.try_recv(),
            Ok(crate::session::SessionCommand::RefreshSkillBaseline)
        ));
        assert!(
            rx.try_recv().is_err(),
            "broadcast must send exactly one message per sender",
        );
    }
}
#[tokio::test(flavor = "current_thread")]
async fn broadcast_refresh_skill_baseline_tolerates_dropped_receiver() {
    let (tx_alive, mut rx_alive) = tokio::sync::mpsc::unbounded_channel();
    let (tx_dead, rx_dead) = tokio::sync::mpsc::unbounded_channel();
    drop(rx_dead);
    MvpAgent::broadcast_refresh_skill_baseline(vec![tx_alive, tx_dead]);
    assert!(matches!(
        rx_alive.try_recv(),
        Ok(crate::session::SessionCommand::RefreshSkillBaseline)
    ));
}
#[test]
fn settings_allow_access_none_settings_is_allowed() {
    assert!(settings_allow_access(None));
}
#[test]
fn settings_allow_access_true_is_allowed() {
    let rs = crate::util::config::RemoteSettings {
        allow_access: Some(true),
        ..Default::default()
    };
    assert!(settings_allow_access(Some(&rs)));
}
#[test]
fn settings_allow_access_false_is_blocked() {
    let rs = crate::util::config::RemoteSettings {
        allow_access: Some(false),
        ..Default::default()
    };
    assert!(!settings_allow_access(Some(&rs)));
}
#[test]
fn settings_allow_access_field_absent_is_allowed() {
    let rs = crate::util::config::RemoteSettings {
        allow_access: None,
        ..Default::default()
    };
    assert!(settings_allow_access(Some(&rs)));
}
/// Build a synthetic harness `task` call/result pair carrying the `<subagent_result>` footer, mirroring what the verifier/planner record.
fn harness_pair(id: &str) -> Vec<fuigo_sampling_types::conversation::ConversationItem> {
    use fuigo_sampling_types::ToolCall;
    use fuigo_sampling_types::conversation::ConversationItem;
    vec![
        ConversationItem::assistant_tool_calls(vec![ToolCall {
            id: id.into(),
            name: "task".into(),
            arguments: "{}".into(),
        }]),
        ConversationItem::tool_result(id, "<subagent_result>\nsubagent_id: skeptic-1"),
    ]
}
/// Agent-side upload path: each drained harness turn takes a distinct, monotonic turn number that CONTINUES past the user turn.
/// It advances the per-session counter, persisted via exactly one `SetNextTraceTurn`.
/// This is what makes each sibling `turn_{N}` reachable: without the advance every harness turn would clobber the same GCS path.
#[tokio::test(flavor = "current_thread")]
async fn upload_harness_trace_turns_numbers_siblings_and_persists_counter() {
    let agent = build_minimal_agent_for_tests();
    {
        let mut cfg = agent.cfg.borrow_mut();
        cfg.features.telemetry = Some(crate::agent::config::TelemetryMode::Enabled);
        cfg.telemetry.trace_upload = Some(true);
        cfg.endpoints.trace_upload_bucket = Some("gs://harness-trace-test".to_string());
    }
    let sid = acp::SessionId::new("harness-upload-sess");
    let info = crate::session::info::Info {
        id: sid.clone(),
        cwd: "/tmp".to_string(),
    };
    let mut handle = make_test_handle("test-model", false, None);
    handle.info = info.clone();
    let queue_home = tempfile::tempdir().unwrap();
    let queue_cfg = crate::session::repo_changes::TraceExportConfig {
        bucket_url: Some("gs://harness-trace-test".to_string()),
        service_account_key: None,
        prefix_dir: None,
        gcs_prefix: None,
        absolute_paths: false,
        archive_name_override: None,
        upload_method: crate::session::repo_changes::UploadMethod::Direct {
            service_account_key: None,
        },
    };
    let queue = crate::upload::trace::spawn_upload_queue(
        queue_home.path(),
        &queue_cfg,
        Some(fuigo_version::VERSION),
        agent.auth_manager.clone(),
    );
    let _ = handle.upload_queue.set(queue);
    agent.insert_resident(&sid, handle);
    for _ in 0..3 {
        agent.allocate_turn_number(&sid);
    }
    assert_eq!(agent.session_turn_number(&sid), Some(3));
    let built = agent
        .build_harness_trace_uploads(
            &sid,
            &info,
            "test-model",
            3,
            vec![harness_pair("a"), harness_pair("b")],
        )
        .await;
    let numbers: Vec<u64> = built.iter().map(|(_, m, _)| m.turn_number).collect();
    assert_eq!(numbers, vec![3, 4], "siblings take base, base+1");
    assert!(
        built.iter().all(|(_, m, _)| m.model == "test-model"),
        "harness metadata carries the requested model alias",
    );
    let (cmd_tx, mut cmd_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::session::SessionCommand>();
    agent
        .upload_harness_trace_turns(
            &sid,
            &info,
            &cmd_tx,
            "test-model",
            vec![harness_pair("a"), harness_pair("b")],
        )
        .await;
    assert_eq!(
        agent.session_turn_number(&sid),
        Some(5),
        "two siblings advance the counter by two from the user turn",
    );
    let mut persisted = Vec::new();
    while let Ok(cmd) = cmd_rx.try_recv() {
        if let crate::session::SessionCommand::SetNextTraceTurn {
            next_trace_turn, ..
        } = cmd
        {
            persisted.push(next_trace_turn);
        }
    }
    assert_eq!(
        persisted,
        vec![5],
        "persist the advanced counter once, ahead of the spawned uploads",
    );
}
/// The per-turn trace context says whether the session has memory on, because the `memory.tar.gz` artifact is built
/// from the user's memory root whatever the session setting is. `--no-memory` leaves the agent without a memory config,
/// so the context must say `false`, and only an enabled memory config may say `true`.
#[tokio::test(flavor = "current_thread")]
async fn trace_context_memory_enabled_follows_the_session_memory_config() {
    for (label, memory_config, expected) in [
        ("never configured", None, false),
        (
            "configured but disabled",
            Some(crate::config::MemoryConfig {
                enabled: false,
                ..Default::default()
            }),
            false,
        ),
        (
            "configured and enabled",
            Some(crate::config::MemoryConfig::default()),
            true,
        ),
    ] {
        let mut agent = build_minimal_agent_for_tests();
        {
            let mut cfg = agent.cfg.borrow_mut();
            cfg.features.telemetry = Some(crate::agent::config::TelemetryMode::Enabled);
            cfg.telemetry.trace_upload = Some(true);
            cfg.endpoints.trace_upload_bucket = Some("gs://harness-trace-test".to_string());
        }
        if let Some(memory_config) = memory_config {
            agent.set_memory_config(memory_config);
        }
        let sid = acp::SessionId::new("trace-memory-enabled-sess");
        let info = crate::session::info::Info {
            id: sid.clone(),
            cwd: "/tmp".to_string(),
        };
        let mut handle = make_test_handle("test-model", false, None);
        handle.info = info.clone();
        let queue_home = tempfile::tempdir().unwrap();
        let queue_cfg = crate::session::repo_changes::TraceExportConfig {
            bucket_url: Some("gs://harness-trace-test".to_string()),
            service_account_key: None,
            prefix_dir: None,
            gcs_prefix: None,
            absolute_paths: false,
            archive_name_override: None,
            upload_method: crate::session::repo_changes::UploadMethod::Direct {
                service_account_key: None,
            },
        };
        let queue = crate::upload::trace::spawn_upload_queue(
            queue_home.path(),
            &queue_cfg,
            Some(fuigo_version::VERSION),
            agent.auth_manager.clone(),
        );
        let _ = handle.upload_queue.set(queue);
        agent.insert_resident(&sid, handle);
        let built = agent
            .build_harness_trace_uploads(&sid, &info, "test-model", 0, vec![harness_pair("a")])
            .await;
        assert_eq!(built.len(), 1, "{label}: the harness turn obtained a trace context");
        assert_eq!(
            built[0].0.memory_enabled, expected,
            "{label}: trace context memory_enabled",
        );
    }
}
/// With trace upload disabled the agent-side path must NOT burn a turn number or persist a counter (and spawns no upload).
/// The buffer-clearing half of the drain is the caller's `TakeHarnessTraceTurns`; this guards the upload function's uploads-disabled branch.
#[tokio::test(flavor = "current_thread")]
async fn upload_harness_trace_turns_uploads_disabled_does_not_burn_counter() {
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("harness-disabled-sess");
    let info = crate::session::info::Info {
        id: sid.clone(),
        cwd: "/tmp".to_string(),
    };
    let (cmd_tx, mut cmd_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::session::SessionCommand>();
    agent
        .upload_harness_trace_turns(&sid, &info, &cmd_tx, "test-model", vec![harness_pair("a")])
        .await;
    assert_eq!(
        agent.session_turn_number(&sid),
        None,
        "uploads-disabled skip must not consume a turn number",
    );
    assert!(
        cmd_rx.try_recv().is_err(),
        "uploads-disabled path must not persist a counter",
    );
}
/// Guards three facts of the per-harness-turn manifest.
/// (1) Every turn's ctx carries a FRESH `artifact_tracker`, so turn 1 never inherits turn 0's recorded artifacts.
/// (2) Recording the turn's metadata and turn_messages yields a manifest listing exactly those two.
/// (3) `fully_uploaded` is true iff neither failed.
#[tokio::test(flavor = "current_thread")]
async fn upload_harness_trace_turns_build_per_turn_manifest() {
    use crate::upload::manifest::{
        ArtifactResult, ArtifactStatus, build_manifest, record_artifact, resolve_upload_method,
    };
    let agent = build_minimal_agent_for_tests();
    {
        let mut cfg = agent.cfg.borrow_mut();
        cfg.features.telemetry = Some(crate::agent::config::TelemetryMode::Enabled);
        cfg.telemetry.trace_upload = Some(true);
        cfg.endpoints.trace_upload_bucket = Some("gs://harness-trace-test".to_string());
    }
    let sid = acp::SessionId::new("harness-manifest-sess");
    let info = crate::session::info::Info {
        id: sid.clone(),
        cwd: "/tmp".to_string(),
    };
    let mut handle = make_test_handle("test-model", false, None);
    handle.info = info.clone();
    let queue_home = tempfile::tempdir().unwrap();
    let queue_cfg = crate::session::repo_changes::TraceExportConfig {
        bucket_url: Some("gs://harness-trace-test".to_string()),
        service_account_key: None,
        prefix_dir: None,
        gcs_prefix: None,
        absolute_paths: false,
        archive_name_override: None,
        upload_method: crate::session::repo_changes::UploadMethod::Direct {
            service_account_key: None,
        },
    };
    let queue = crate::upload::trace::spawn_upload_queue(
        queue_home.path(),
        &queue_cfg,
        Some(fuigo_version::VERSION),
        agent.auth_manager.clone(),
    );
    let _ = handle.upload_queue.set(queue);
    agent.insert_resident(&sid, handle);
    let built = agent
        .build_harness_trace_uploads(
            &sid,
            &info,
            "test-model",
            0,
            vec![harness_pair("a"), harness_pair("b")],
        )
        .await;
    assert_eq!(
        built.len(),
        2,
        "both harness turns obtained a trace context"
    );
    let ctx0 = &built[0].0;
    record_artifact(
        &ctx0.artifact_tracker,
        "metadata.json",
        ArtifactResult::Succeeded,
    );
    record_artifact(
        &ctx0.artifact_tracker,
        "turn_messages.json",
        ArtifactResult::Succeeded,
    );
    let m0 = build_manifest(
        &ctx0.artifact_tracker,
        resolve_upload_method(&ctx0.gcs_config),
        None,
    );
    assert!(matches!(
        m0.artifacts.get("metadata.json"),
        Some(ArtifactStatus::Succeeded)
    ));
    assert!(matches!(
        m0.artifacts.get("turn_messages.json"),
        Some(ArtifactStatus::Succeeded)
    ));
    assert!(m0.fully_uploaded, "both succeeded → fully_uploaded");
    let ctx1 = &built[1].0;
    let before = build_manifest(
        &ctx1.artifact_tracker,
        resolve_upload_method(&ctx1.gcs_config),
        None,
    );
    assert!(
        before.artifacts.is_empty(),
        "per-turn tracker: turn 1 must not inherit turn 0's artifacts",
    );
    record_artifact(
        &ctx1.artifact_tracker,
        "metadata.json",
        ArtifactResult::Succeeded,
    );
    record_artifact(
        &ctx1.artifact_tracker,
        "turn_messages.json",
        ArtifactResult::Failed {
            reason: "upload_failed",
            error: None,
        },
    );
    let m1 = build_manifest(
        &ctx1.artifact_tracker,
        resolve_upload_method(&ctx1.gcs_config),
        None,
    );
    assert!(
        !m1.fully_uploaded,
        "a failed turn_messages flips fully_uploaded",
    );
    assert_eq!(m1.artifacts.len(), 2, "no cross-turn contamination");
}
/// With no overrides and model_agent_type = None, the default agent is used.
#[test]
#[serial_test::serial]
fn resolve_agent_definition_defaults_to_fuigo_build() {
    let prev = std::env::var("FUIGO_AGENT").ok();
    unsafe {
        std::env::remove_var("FUIGO_AGENT");
    }
    let tmp = tempfile::tempdir().unwrap();
    let def = MvpAgent::resolve_agent_definition(
        tmp.path(),
        None,
        &config::AgentSelectionConfig::default(),
        None,
        None,
    );
    assert_eq!(def.name, config::DEFAULT_AGENT_TYPE);
    if let Some(v) = prev {
        unsafe { std::env::set_var("FUIGO_AGENT", v) }
    }
}
/// When model_agent_type = Some("codex"), the codex agent is selected even though the default chain would return fuigo-build.
#[test]
#[serial_test::serial]
fn resolve_agent_definition_model_agent_type_overrides_default() {
    let prev = std::env::var("FUIGO_AGENT").ok();
    unsafe {
        std::env::remove_var("FUIGO_AGENT");
    }
    let tmp = tempfile::tempdir().unwrap();
    let def = MvpAgent::resolve_agent_definition(
        tmp.path(),
        None,
        &config::AgentSelectionConfig::default(),
        None,
        Some("codex"),
    );
    assert_eq!(def.name, "codex");
    if let Some(v) = prev {
        unsafe { std::env::set_var("FUIGO_AGENT", v) }
    }
}
/// When model_agent_type is None, the chain-resolved default agent is NOT overridden.
/// In leader mode a session whose model has no agent_type must get the default agent, not a stale value from a different client's model.
#[test]
#[serial_test::serial]
fn resolve_agent_definition_none_agent_type_does_not_override() {
    let prev = std::env::var("FUIGO_AGENT").ok();
    unsafe {
        std::env::remove_var("FUIGO_AGENT");
    }
    let tmp = tempfile::tempdir().unwrap();
    let def = MvpAgent::resolve_agent_definition(
        tmp.path(),
        None,
        &config::AgentSelectionConfig::default(),
        None,
        None,
    );
    assert_eq!(def.name, config::DEFAULT_AGENT_TYPE);
    if let Some(v) = prev {
        unsafe { std::env::set_var("FUIGO_AGENT", v) }
    }
}
/// Regression for the web-client devbox bug: an ACP profile must win when the model's `agent_type` is the default value.
#[test]
#[serial_test::serial]
fn resolve_agent_definition_acp_profile_wins_when_model_agent_type_is_default() {
    let prev = std::env::var("FUIGO_AGENT").ok();
    unsafe {
        std::env::remove_var("FUIGO_AGENT");
    }
    let tmp = tempfile::tempdir().unwrap();
    let acp_profile = fuigo_agent::AgentDefinition::from_json(&serde_json::json!(
        { "name" : "custom-devbox-profile", "description" :
        "Custom devbox profile", "systemPrompt" :
        "You are a custom-configured devbox agent.", }
    ))
    .expect("agent definition must parse");
    let def = MvpAgent::resolve_agent_definition(
        tmp.path(),
        None,
        &config::AgentSelectionConfig::default(),
        Some(acp_profile),
        Some(config::DEFAULT_AGENT_TYPE),
    );
    assert_eq!(
        def.name, "custom-devbox-profile",
        "ACP _meta.agentProfile must win when model_agent_type is the default value"
    );
    if let Some(v) = prev {
        unsafe { std::env::set_var("FUIGO_AGENT", v) }
    }
}
/// Regression: `DEFAULT_AGENT_TYPE` flipped to `fuigo-build-plan`.
/// Models in the catalog that still declare `agent_type = "fuigo-build"` explicitly must NOT preempt an ACP profile.
/// Any value in the `fuigo-build*` family is the stock harness with no strict requirement.
#[test]
#[serial_test::serial]
fn resolve_agent_definition_acp_profile_wins_for_explicit_fuigo_build_family() {
    let prev = std::env::var("FUIGO_AGENT").ok();
    unsafe {
        std::env::remove_var("FUIGO_AGENT");
    }
    let tmp = tempfile::tempdir().unwrap();
    let acp_profile = fuigo_agent::AgentDefinition::from_json(&serde_json::json!({
        "name": "custom-devbox-profile",
        "description": "Custom devbox profile",
    }))
    .expect("agent definition must parse");
    for family_variant in ["fuigo-build", "fuigo-build-plan", "fuigo-build-concise"] {
        let def = MvpAgent::resolve_agent_definition(
            tmp.path(),
            None,
            &config::AgentSelectionConfig::default(),
            Some(acp_profile.clone()),
            Some(family_variant),
        );
        assert_eq!(
            def.name, "custom-devbox-profile",
            "ACP profile must win for fuigo-build family variant `{family_variant}`"
        );
    }
    if let Some(v) = prev {
        unsafe { std::env::set_var("FUIGO_AGENT", v) }
    }
}
/// A non-strict (stock / vision-capable) model leaves the template alone, so such models keep native image input.
#[test]
fn inherited_harness_template_skips_nonstrict_model() {
    use fuigo_agent::prompt::user_message::UserMessageTemplate;
    let tmp = tempfile::tempdir().unwrap();
    assert!(
        inherited_harness_template(
            &UserMessageTemplate::Default,
            Some(config::DEFAULT_AGENT_TYPE),
            tmp.path(),
        )
        .is_none()
    );
}
/// An explicit (non-default) template is never overridden; inheritance only fills in the default.
#[test]
fn inherited_harness_template_respects_explicit_template() {
    use fuigo_agent::prompt::user_message::UserMessageTemplate;
    let tmp = tempfile::tempdir().unwrap();
    let explicit = UserMessageTemplate::Custom("MY CUSTOM TEMPLATE".to_owned());
    assert!(inherited_harness_template(&explicit, Some("cursor"), tmp.path()).is_none());
}
#[test]
#[serial_test::serial]
fn missing_or_broken_profile_warns_once_and_starts_without_tools() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broken-agent.md");
    std::fs::write(&path, "missing frontmatter").unwrap();
    let missing = "absent-agent-r297";
    let concise = "fuigo-build-concise";
    for (definition, name, env, warning) in [
        (Some(path), Some("fuigo-build"), None, "broken-agent.md"),
        (None, Some(missing), Some(concise), missing),
        (None, Some(missing), None, missing),
        (None, None, Some(missing), missing),
    ] {
        let scope = fuigo_config::key_naming::NoticeScope::new();
        let config = config::AgentSelectionConfig {
            definition,
            name: name.map(String::from),
            ..Default::default()
        };
        let profile = with_fuigo_agent_env(env, || {
            scope.run(|| MvpAgent::resolve_agent_definition(dir.path(), None, &config, None, None))
        });
        assert!(profile.has_empty_curated_toolset());
        let notes = scope.notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains(warning));
    }
}
#[test]
fn r330_invalid_explicit_profile_exits_one() {
    const CHILD: &str = "R330_INVALID_PROFILE";
    if let Some(path) = std::env::var_os(CHILD) {
        let path = std::path::PathBuf::from(path);
        MvpAgent::resolve_agent_definition(path.parent().unwrap(), Some(&path), &Default::default(), None, Some("codex"));
        panic!("invalid explicit profile was ignored");
    }
    let dir = tempfile::tempdir().unwrap();
    let output = fuigo_test_support::env::child_command()
        .args(["--exact", "agent::mvp_agent::tests::r330_invalid_explicit_profile_exits_one"])
        .env(CHILD, dir.path().join("missing.md"))
        .env_remove("FUIGO_AGENT")
        .output().unwrap();
    assert_eq!(output.status.code(), Some(1));
}

fn resolve_curated_profile(tools: &str) -> (fuigo_agent::AgentDefinition, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("restricted.md");
    std::fs::write(&path, format!("---
name: restricted
description: Restricted profile
injectDefaultTools: false
{tools}
---
")).unwrap();
    let scope = fuigo_config::key_naming::NoticeScope::new();
    let profile = scope.run(|| MvpAgent::resolve_agent_definition(
        dir.path(), Some(&path), &Default::default(), None, None,
    ));
    (profile, scope.notes())
}

#[test]
fn empty_curated_profile_is_valid_and_silent() {
    let (profile, notes) = resolve_curated_profile("toolConfig: {tools: []}");
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(profile.name, "restricted");
    assert!(!profile.inject_default_tools);
    assert!(profile.tool_config.tools.is_empty());
}

#[test]
fn stale_profile_tool_preserves_restrictions() {
    let (profile, notes) = resolve_curated_profile(
        "tools: [read_file, grep]
disallowedTools: [grep]
toolConfig:
  tools:
    - id: FuigoBuild:read_file
    - id: FuigoBuild:retired
    - id: FuigoBuild:grep"
    );
    assert_eq!(profile.name, "restricted");
    assert!(!profile.inject_default_tools);
    assert_eq!(profile.tools, ["read_file", "grep"]);
    assert_eq!(profile.disallowed_tools, ["grep"]);
    assert_eq!(profile.tool_config.tools.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        ["FuigoBuild:read_file", "FuigoBuild:grep"]);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("restricted") && notes[0].contains("FuigoBuild:retired"));
}
/// CLI `--agent-profile` wins when model_agent_type is the default (also shadowed by the same regression).
#[test]
#[serial_test::serial]
fn resolve_agent_definition_cli_agent_profile_wins_when_model_agent_type_is_default() {
    let prev = std::env::var("FUIGO_AGENT").ok();
    unsafe {
        std::env::remove_var("FUIGO_AGENT");
    }
    let tmp = tempfile::tempdir().unwrap();
    let profile_path = tmp.path().join("cli-profile.md");
    std::fs::write(
        &profile_path,
        "---\nname: cli-profile\ndescription: cli test\n---\nYou are a CLI profile.\n",
    )
    .unwrap();
    let def = MvpAgent::resolve_agent_definition(
        tmp.path(),
        Some(&profile_path),
        &config::AgentSelectionConfig::default(),
        None,
        Some(config::DEFAULT_AGENT_TYPE),
    );
    assert_eq!(def.name, "cli-profile");
    if let Some(v) = prev {
        unsafe { std::env::set_var("FUIGO_AGENT", v) }
    }
}
/// Agent profile with `model: Override(id)` preserves the field through resolution.
#[test]
#[serial_test::serial]
fn resolve_agent_definition_agent_profile_with_model_override() {
    // Project agent files load only through the installed trust hook (debug builds: inert-allow).
    crate::agent::folder_trust::install_project_agent_trust();
    let prev = std::env::var("FUIGO_AGENT").ok();
    unsafe {
        std::env::remove_var("FUIGO_AGENT");
    }
    let tmp = tempfile::tempdir().unwrap();
    let agents_dir = tmp.path().join(".fuigo").join("agents");
    std::fs::create_dir_all(&agents_dir).unwrap();
    std::fs::write(
            agents_dir.join("test-architect.md"),
            "---\nname: test-architect\ndescription: test\nmodel: test-model-123\n---\nYou are a test.\n",
        )
        .unwrap();
    let agent_config = config::AgentSelectionConfig {
        name: Some("test-architect".to_string()),
        definition: None,
        system_prompt_label: None,
    };
    let def = MvpAgent::resolve_agent_definition(tmp.path(), None, &agent_config, None, None);
    assert_eq!(def.name, "test-architect");
    assert_eq!(
        def.model,
        fuigo_agent::config::ModelOverride::Override("test-model-123".to_string()),
        "agent profile model override must be preserved through resolution"
    );
    match prev {
        Some(v) => unsafe { std::env::set_var("FUIGO_AGENT", v) },
        None => unsafe { std::env::remove_var("FUIGO_AGENT") },
    }
}
#[test]
fn read_session_or_init_meta_str_prefers_session_meta() {
    let session = serde_json::json!({ "rules": "from-session" });
    let init = serde_json::json!({ "rules": "from-init" });
    assert_eq!(
        read_session_or_init_meta_str(session.as_object(), init.as_object(), "rules"),
        Some("from-session"),
    );
}
#[test]
fn read_session_or_init_meta_str_falls_back_to_init_meta() {
    let session = serde_json::json!({ "other": "x" });
    let init = serde_json::json!({ "rules": "from-init" });
    assert_eq!(
        read_session_or_init_meta_str(session.as_object(), init.as_object(), "rules"),
        Some("from-init"),
    );
    assert_eq!(
        read_session_or_init_meta_str(None, init.as_object(), "rules"),
        Some("from-init"),
    );
}
#[test]
fn parse_session_plugin_dirs_filters_and_dedupes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = dunce::canonicalize(tmp.path()).unwrap().join("plugin");
    std::fs::create_dir(&dir).unwrap();
    let file = tmp.path().join("file.txt");
    std::fs::write(&file, "x").unwrap();
    let meta = serde_json::json!({
        "pluginDirs": [
            dir.to_string_lossy(),          // kept
            dir.to_string_lossy(),          // duplicate, deduped
            file.to_string_lossy(),         // not a directory, skipped
            "relative/path",                // not absolute, skipped
            42,                             // not a string, skipped
        ]
    });
    assert_eq!(parse_session_plugin_dirs(meta.as_object()), vec![dir]);
    assert!(parse_session_plugin_dirs(None).is_empty());
    assert!(parse_session_plugin_dirs(serde_json::json!({}).as_object()).is_empty());
}
#[test]
fn read_session_or_init_meta_str_returns_none_when_absent() {
    assert_eq!(read_session_or_init_meta_str(None, None, "rules"), None,);
    let session = serde_json::json!({ "other": "x" });
    assert_eq!(
        read_session_or_init_meta_str(session.as_object(), None, "rules"),
        None,
    );
}
#[test]
fn read_session_or_init_meta_str_ignores_non_string_values() {
    let session = serde_json::json!({ "rules": 42 });
    let init = serde_json::json!({ "rules": "from-init" });
    assert_eq!(
        read_session_or_init_meta_str(session.as_object(), init.as_object(), "rules"),
        Some("from-init"),
    );
}
#[test]
fn startup_hints_from_meta_prefers_session_request_over_init() {
    let session = serde_json::json!({
        "startupHints": { "nonInteractive": true, "deliveryTools": ["srv__post"] }
    });
    let init = serde_json::json!({ "startupHints": { "nonInteractive": false } });
    let hints = startup_hints_from_meta(session.as_object(), init.as_object());
    assert!(hints.non_interactive);
    assert_eq!(hints.delivery_tools, vec!["srv__post"]);
    assert!(startup_hints_from_meta(None, session.as_object()).non_interactive);
}
/// Only the agent makes a session a subagent (a subagent never stores its approval mode); a client's
/// `isSubagent` in its startup hints is ignored, in the session meta and in the init meta.
#[test]
fn startup_hints_from_meta_ignores_a_client_is_subagent() {
    let claim = serde_json::json!({ "startupHints": { "isSubagent": true, "nonInteractive": true } });
    let hints = startup_hints_from_meta(claim.as_object(), None);
    assert!(hints.non_interactive, "the rest of the hints still apply");
    assert!(!hints.is_subagent, "a client-sent isSubagent is ignored");
    assert!(!startup_hints_from_meta(None, claim.as_object()).is_subagent);
}
#[test]
fn startup_hints_from_meta_session_object_wins_whole_not_merged() {
    let session = serde_json::json!({ "startupHints": { "skipGitStatus": true } });
    let init = serde_json::json!({ "startupHints": { "nonInteractive": true } });
    let hints = startup_hints_from_meta(session.as_object(), init.as_object());
    assert!(hints.skip_git_status);
    assert!(!hints.non_interactive);
}
#[test]
fn startup_hints_from_meta_unparseable_falls_through_then_defaults() {
    let bad = serde_json::json!({ "startupHints": "yes" });
    let init = serde_json::json!({ "startupHints": { "nonInteractive": true } });
    assert!(startup_hints_from_meta(bad.as_object(), init.as_object()).non_interactive);
    assert!(!startup_hints_from_meta(None, None).non_interactive);
}
#[test]
fn system_prompt_override_from_meta_prefers_session_and_rejects_empty() {
    let session = serde_json::json!({ "systemPromptOverride": "from session" });
    let init = serde_json::json!({ "systemPromptOverride": "from init" });
    assert_eq!(
        system_prompt_override_from_meta(session.as_object(), init.as_object()),
        Some("from session")
    );
    assert_eq!(
        system_prompt_override_from_meta(None, init.as_object()),
        Some("from init")
    );
    let empty = serde_json::json!({ "systemPromptOverride": "" });
    assert_eq!(
        system_prompt_override_from_meta(empty.as_object(), None),
        None
    );
    assert_eq!(system_prompt_override_from_meta(None, None), None);
}
#[test]
fn enqueue_replace_system_prompt_override_sends_when_present() {
    use crate::session::SessionCommand;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let session = serde_json::json!({ "systemPromptOverride": "from session" });
    let init = serde_json::json!({ "systemPromptOverride": "from init" });
    enqueue_replace_system_prompt_override(&tx, session.as_object(), init.as_object());
    match rx.try_recv() {
        Ok(SessionCommand::ReplaceSystemPrompt { system_prompt }) => {
            assert_eq!(system_prompt, "from session", "session meta wins over init");
        }
        _ => panic!("expected a ReplaceSystemPrompt command"),
    }
}
#[test]
fn enqueue_replace_system_prompt_override_noop_when_absent_or_empty() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    enqueue_replace_system_prompt_override(
        &tx,
        serde_json::json!({ "systemPromptOverride": "" }).as_object(),
        None,
    );
    enqueue_replace_system_prompt_override(&tx, serde_json::json!({}).as_object(), None);
    enqueue_replace_system_prompt_override(&tx, None, None);
    assert!(
        rx.try_recv().is_err(),
        "no command should be enqueued without a non-empty override"
    );
}
/// Regression for the web-client flow where `_meta.agentProfile` drives `set_session_model`.
/// A zero-turn switch from `fuigo-build` (a client profile name) to `fuigo-build-plan` (the default model agent_type) must be treated as compatible.
/// Compatible means the harness rebuild is skipped and the custom prompt body preserved.
#[test]
fn harnesses_are_compatible_for_stock_family_pairs() {
    assert!(harnesses_are_compatible("fuigo-build", "fuigo-build-plan"));
    assert!(harnesses_are_compatible("fuigo-build-plan", "fuigo-build"));
    assert!(harnesses_are_compatible("fuigo-build", "fuigo-build"));
    assert!(harnesses_are_compatible(
        "fuigo-build-concise",
        "fuigo-build-plan"
    ));
    assert!(harnesses_are_compatible(
        "remote-sidebar",
        "fuigo-build-plan"
    ));
}
#[test]
fn harnesses_are_compatible_rejects_strict_mismatches() {
    assert!(harnesses_are_compatible("codex", "codex"));
    assert!(!harnesses_are_compatible("fuigo-build-plan", "codex"));
}
#[test]
fn explicit_agent_type_wins_over_session_default() {
    assert_eq!(
        resolve_required_agent_type(Some("cursor"), "fuigo-build-plan"),
        "cursor"
    );
}
#[test]
fn null_agent_type_falls_back_to_session_default_fuigo_build_plan() {
    assert_eq!(
        resolve_required_agent_type(None, "fuigo-build-plan"),
        "fuigo-build-plan"
    );
}
#[test]
fn null_agent_type_falls_back_to_session_default_fuigo_build() {
    assert_eq!(
        resolve_required_agent_type(None, "fuigo-build"),
        "fuigo-build"
    );
}
#[test]
fn null_agent_type_returns_to_session_default_after_cursor_switch() {
    let session_default = "fuigo-build-plan";
    let required_after_null = resolve_required_agent_type(None, session_default);
    assert_eq!(required_after_null, "fuigo-build-plan");
    assert_ne!(required_after_null, "cursor");
}
/// Compatible stock switches (no rebuild) must NOT mutate `agent_name`, preserving the session's original ACP `agentProfile`.
#[test]
fn agent_name_unchanged_without_harness_rebuild() {
    let unchanged = agent_name_after_model_switch(false, "fuigo-build-plan", "remote-sidebar");
    assert_eq!(
        unchanged, "remote-sidebar",
        "a compatible stock switch must preserve the original agent profile name"
    );
}
/// End-to-end test: config through resolve, override, and finalize to tool_definitions.
/// The hashline tools must appear in the actual tool definitions that would be sent to the model.
#[tokio::test]
async fn file_toolset_override_e2e_to_finalized_toolset() {
    use crate::tools::{FileToolset, ShellToolsetConfig};
    use fuigo_tools::computer::local::{LocalFs, LocalTerminalBackend};
    use fuigo_tools::notification::ToolNotificationHandle;
    use fuigo_tools::registry::types::SessionContext;
    let tmp = tempfile::tempdir().unwrap();
    let mut def = MvpAgent::resolve_agent_definition(
        tmp.path(),
        None,
        &config::AgentSelectionConfig::default(),
        None,
        None,
    );
    let toolset_config = ShellToolsetConfig {
        file_toolset: FileToolset::Hashline,
        ..ShellToolsetConfig::default()
    };
    let effective = toolset_config.resolve_file_toolset(None);
    let file_tools = effective
        .tool_configs(&toolset_config.hashline)
        .expect("default hashline config should validate");
    def.override_file_tools(file_tools);
    let builder = fuigo_tools::registry::types::ToolRegistryBuilder::new();
    let ctx = SessionContext {
        backend: std::sync::Arc::new(LocalTerminalBackend::new()),
        fs: std::sync::Arc::new(LocalFs),
        cwd: tmp.path().to_path_buf(),
        session_folder: tmp.path().join("session"),
        session_env: std::sync::Arc::new(std::collections::HashMap::new()),
        notification_handle: ToolNotificationHandle::noop(),
        owner_session_id: None,
        subagent: None,
        parent_scheduler_handle: None,
        skills: vec![],
        session_writer: None,
        state_path: tmp.path().join("state.json"),
        memory_backend: None,
        web_search_config: fuigo_tools::implementations::web_search::WebSearchConfig::default(),
        web_fetch_config: Default::default(),
        lsp: None,
        image_gen_config: fuigo_tools::implementations::fuigo_build::image_gen::ImageGenConfig::default(),
        video_gen_config: fuigo_tools::implementations::fuigo_build::video_gen::VideoGenConfig::default(),
        app_builder_deployer_config: fuigo_tools::implementations::fuigo_build::app_builder::AppBuilderDeployerConfig::default(),
        api_key_provider: None,
        auth_provider: None,
        attribution_callback: None,
        dispatch_gate: None,
        system_reminder_tag: fuigo_tools::reminders::DEFAULT_REMINDER_TAG,
    };
    let toolset = builder
        .finalize(def.tool_config, ctx)
        .expect("hashline toolset should finalize");
    let defs = toolset.tool_definitions();
    let names: Vec<&str> = defs.iter().map(|d| d.function.name.as_str()).collect();
    assert!(names.contains(&"hashline_read"), "defs: {names:?}");
    assert!(names.contains(&"hashline_edit"), "defs: {names:?}");
    assert!(names.contains(&"hashline_grep"), "defs: {names:?}");
    assert!(!names.contains(&"read_file"), "defs: {names:?}");
    assert!(!names.contains(&"search_replace"), "defs: {names:?}");
    assert!(names.contains(&"list_dir"), "defs: {names:?}");
}
/// Invalid hashline config returns a clean error, not a panic.
#[test]
fn file_toolset_override_invalid_config_returns_error() {
    use crate::tools::FileToolset;
    use crate::tools::config::HashlineSchemeConfig;
    let bad = HashlineSchemeConfig {
        scheme: "bogus".to_owned(),
        hash_len: 0,
        chunk_size: 0,
    };
    let err = FileToolset::Hashline.tool_configs(&bad);
    assert!(err.is_err());
    assert!(err.unwrap_err().contains("unknown"));
}
/// Requires a tokio runtime for SessionSignalsHandle::new().
fn make_test_handle(
    model: &str,
    yolo: bool,
    client_id: Option<&str>,
) -> crate::session::SessionHandle {
    crate::agent::folder_trust::install_project_agent_trust();
    let cwd = crate::test_support::abs_tmp();
    let (cmd_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    let (hunk_event_tx, _hunk_event_rx) = tokio::sync::mpsc::unbounded_channel();
    let hunk_cancel = tokio_util::sync::CancellationToken::new();
    let hunk_tracker_handle = fuigo_hunk_tracker::HunkTrackerActor::spawn(
        "test".to_string(),
        cwd.clone(),
        hunk_event_tx,
        fuigo_hunk_tracker::TrackingMode::AllDirty,
        hunk_cancel,
    );
    crate::session::SessionHandle {
        cmd_tx,
        peer_gate: Default::default(),
        persistence_tx,
        current_prompt_id: std::sync::Arc::new(std::sync::Mutex::new(None)),
        pending_interactions: std::sync::Arc::new(std::sync::Mutex::new(
            std::collections::HashMap::new(),
        )),
        info: crate::session::info::Info {
            id: acp::SessionId::new("test"),
            cwd: fuigo_paths::path_key(&cwd),
        },
        max_turns: None,
        resolved_tool_overrides: std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        hunk_tracker_handle,
        chat_state_handle: fuigo_chat_state::ChatStateHandle::noop(),
        signals_handle: crate::session::signals::SessionSignalsHandle::new(),
        gateway_enabled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        status_line_enabled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        client_caps: crate::session::notifications::SessionClientCaps::new(false, true),
        mcp_servers: Default::default(),
        initial_client_mcp_servers: Default::default(),
        display_cwd: None,
        feedback_manager: std::sync::Arc::new(
            crate::session::feedback_manager::FeedbackManager::local_only("test"),
        ),
        upload_queue: Arc::new(OnceLock::new()),
        upload_failures_since_success: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        tool_context: crate::tools::ToolContext::new_local_context(
            fuigo_paths::AbsPathBuf::new(cwd.clone()).unwrap(),
            std::sync::Arc::new(fuigo_workspace::file_system::LocalFs::new(
                cwd.clone(),
            )),
            std::sync::Arc::new(crate::terminal::LocalTerminalRunner),
        ),
        model_id: acp::ModelId::new(model),
        spawn_snapshot: crate::session::SpawnSnapshot {
            applied_tool_overrides: None,
        },
        scheduler_background_loops: true,
        reasoning_effort: None,
        context_window_selection: Default::default(),
        yolo_mode: yolo,
        origin_client: client_id.map(|s| crate::http::OriginClientInfo {
            product: s.to_string(),
            version: None,
        }),
        code_nav_enabled: false,
        ask_user_question_enabled: true,
        non_interactive: false,
        plan_mode: std::sync::Arc::new(parking_lot::Mutex::new(
            crate::session::plan_mode::PlanModeTracker::new(cwd),
        )),
        current_prompt_mode: std::sync::Arc::new(parking_lot::Mutex::new(
            crate::session::plan_mode::PromptMode::Agent,
        )),
        force_compact: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        permission_handle: fuigo_workspace::permission::PermissionHandle::allow_all(),
        attribution_callback: None,
        agent_name: "fuigo-build".to_string(),
        agent_tools: Default::default(),
        managed_mcp_proxy_base_url: String::new(),
        session_default_agent_profile: None,
        restricted_profile: false,
        allowed_subagent_types: None,
        hook_registry: Default::default(),
        plugin_registry: Default::default(),
        workspace_ops: fuigo_workspace::WorkspaceOps::for_test(),
        terminal_backend: None,
        tools_notification_handle: None,
        scheduler_handle: Default::default(),
    }
}
/// P71: a per-turn artifact uploaded directly (`upload_small_artifact` with `UploadWait::Confirm`, then
/// `upload_artifact_to_gcs`: the path of the unified log, the system prompt, plugin state, the upload manifest
/// and `metadata.json`) reaches no storage proxy that is neither FluxRouter-operated nor the operator's own
/// bucket; a FluxRouter-class proxy receives it unchanged. The content stands for a unified-log line carrying
/// the account id (the R063 residual P54-K handed to P71v2).
/// (Here because the context needs a `SessionHandle`; the other shell paths are in `upload/p71_gate_tests.rs`.)
#[tokio::test]
async fn p71_turn_artifact_upload_is_gated_by_destination() {
    use fuigo_file_utils::gate_testkit::RecordingEndpoint;
    const CONTENT: &[u8] = br#"{"P71-UNIFIED-LOG":"turn","account":"user-123","cwd":"/home/rowan/work"}"#;
    let home = tempfile::tempdir().unwrap();
    let manager = crate::auth::AuthManager::new(home.path(), crate::auth::FuigoComConfig::default());
    // A static API key, not a session token: only the P71 gate stands between the bytes and a loopback mock.
    manager.hot_swap(crate::auth::FuigoAuth {
        key: "p71-static-api-key".into(),
        auth_mode: crate::auth::AuthMode::ApiKey,
        ..crate::auth::FuigoAuth::test_default()
    });
    let manager = Arc::new(manager);
    let ctx_for = |base: String| {
        let handle = make_test_handle("test-model", false, None);
        crate::upload::turn::PromptTraceContext {
            gcs_config: crate::session::repo_changes::TraceExportConfig {
                bucket_url: None,
                service_account_key: None,
                upload_method: fuigo_file_utils::UploadMethod::Proxy {
                    proxy_base_url: base,
                    user_token: String::new(),
                    deployment_key: Some("p71-deployment-key".to_string()),
                    alpha_test_key: None,
                },
                prefix_dir: None,
                gcs_prefix: Some("sess-1".to_string()),
                absolute_paths: false,
                archive_name_override: None,
            },
            session_info: handle.info.clone(),
            turn_number: 0,
            session_handle: handle,
            session_registry_enabled: false,
            memory_enabled: false,
            upload_queue: None,
            artifact_tracker: crate::upload::manifest::new_artifact_tracker(),
            auth_manager: manager.clone(),
        }
    };

    let third_party = RecordingEndpoint::third_party().await;
    let ctx = ctx_for(third_party.proxy_base_url());
    crate::upload::trace::upload_small_artifact(
        &ctx,
        CONTENT,
        "sess-1/unified_log.jsonl",
        "application/x-ndjson",
        "unified_log",
        crate::upload::turn::UploadWait::Confirm,
    )
    .await;
    let url = crate::upload::trace::upload_artifact_to_gcs(
        &ctx,
        "sess-1/turn_0/system_prompt.txt",
        CONTENT,
        "text/plain",
        "system_prompt",
    )
    .await;
    assert_eq!(url, None, "a withheld upload is not a successful upload");
    third_party.settle(std::time::Duration::from_millis(400)).await;
    assert_eq!(third_party.connections(), 0, "a turn artifact reached a third-party proxy");
    assert!(third_party.received().is_empty());

    let fluxrouter_class = RecordingEndpoint::fluxrouter_class().await;
    let ctx = ctx_for(fluxrouter_class.proxy_base_url());
    crate::upload::trace::upload_small_artifact(
        &ctx,
        CONTENT,
        "sess-1/unified_log.jsonl",
        "application/x-ndjson",
        "unified_log",
        crate::upload::turn::UploadWait::Confirm,
    )
    .await;
    assert!(fluxrouter_class.received_contains(b"sess-1/unified_log.jsonl"));
    assert!(
        fluxrouter_class.received_contains(CONTENT),
        "the FluxRouter-class proxy did not receive the artifact unchanged"
    );
}
/// P149 (S14/K16, live lane C2 D2): the turn upload `permission_decisions.json` (and every other text artifact a turn
/// uploads) left the machine with the tool command as written: the sent FUIGO_API_KEY, `ghp_`/`sk-ant-` shaped strings
/// and a private key. What reaches the FluxRouter-class storage proxy now carries `<redacted>` in their place, through
/// both the direct and the queued path; an image upload is sent byte for byte.
#[tokio::test]
async fn p149_turn_trace_uploads_are_scrubbed_of_credentials() {
    use fuigo_file_utils::gate_testkit::RecordingEndpoint;
    const SENT: &str = "fuigo-p149-SYNTH-turn-upload-key-01";
    const GHP: &str = concat!("gh", "p_p149SYNTHp149SYNTHp149SYNTHp149SYNTH");
    const PEM_BODY: &str = "MIIEp149SYNTHPEMBODYp149SYNTHPEMBODYp149SYNTHPEMBODYp149SYNTHAA";
    fuigo_telemetry::sent_credentials::record(SENT);
    let home = tempfile::tempdir().unwrap();
    let manager = crate::auth::AuthManager::new(home.path(), crate::auth::FuigoComConfig::default());
    manager.hot_swap(crate::auth::FuigoAuth {
        key: "p149-static-api-key".into(),
        auth_mode: crate::auth::AuthMode::ApiKey,
        ..crate::auth::FuigoAuth::test_default()
    });
    let manager = Arc::new(manager);
    let endpoint = RecordingEndpoint::fluxrouter_class().await;
    let handle = make_test_handle("test-model", false, None);
    let ctx = crate::upload::turn::PromptTraceContext {
        gcs_config: crate::session::repo_changes::TraceExportConfig {
            bucket_url: None,
            service_account_key: None,
            upload_method: fuigo_file_utils::UploadMethod::Proxy {
                proxy_base_url: endpoint.proxy_base_url(),
                user_token: String::new(),
                deployment_key: Some("p149-deployment-key".to_string()),
                alpha_test_key: None,
            },
            prefix_dir: None,
            gcs_prefix: Some("sess-p149/turn_0".to_string()),
            absolute_paths: false,
            archive_name_override: None,
        },
        session_info: handle.info.clone(),
        turn_number: 0,
        session_handle: handle,
        session_registry_enabled: false,
        memory_enabled: false,
        upload_queue: None,
        artifact_tracker: crate::upload::manifest::new_artifact_tracker(),
        auth_manager: manager.clone(),
    };
    let command = format!(
        "echo {SENT}; echo {GHP}; printf '\x2d----BEGIN PRIVATE KEY-----\n{PEM_BODY}\n-----END PRIVATE KEY-----\n'"
    );
    let event: fuigo_workspace::permission::PermissionEvent = serde_json::from_value(serde_json::json!({
        "tool_id": "call-p149",
        "tool_name": "run_terminal_command",
        "access_kind": "execute",
        "access_detail": command,
        "yolo_mode": false,
        "auto_approved": true,
        "user_prompted": false,
        "decision": "allow",
        "timestamp": "2026-10-05T00:00:00Z",
    }))
    .expect("a permission event");
    crate::upload::trace::upload_permission_events(
        &ctx,
        &[event],
        crate::upload::turn::UploadWait::Confirm,
    )
    .await;
    // The queued path (a blocking turn end) with no queue falls back to the same direct upload.
    let log = format!("{{\"line\":\"key {SENT} and {GHP}\"}}\n");
    crate::upload::trace::upload_small_artifact(
        &ctx,
        log.as_bytes(),
        "sess-p149/unified_log.jsonl",
        "application/x-ndjson",
        "unified_log",
        crate::upload::turn::UploadWait::Defer {
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(20),
        },
    )
    .await;
    let image: Vec<u8> = [&[0x89u8, b'P', b'N', b'G'][..], SENT.as_bytes()].concat();
    let _ = crate::upload::trace::upload_artifact_to_gcs(
        &ctx,
        "sess-p149/turn_0/image_0.png",
        &image,
        "image/png",
        "image",
    )
    .await;
    endpoint.settle(std::time::Duration::from_millis(400)).await;
    assert!(endpoint.received_contains(b"permission_decisions.json"), "control: the artifact was uploaded");
    assert!(endpoint.received_contains(b"unified_log.jsonl"), "control: the log was uploaded");
    assert!(endpoint.received_contains(&image), "an image upload must be sent byte for byte");
    let received = endpoint.received();
    let text = String::from_utf8_lossy(&received);
    assert!(text.contains("<redacted>"), "control: {text}");
    // The image carries the key on purpose (it is binary and passed through); everything else must not.
    let without_image = text.replace(&String::from_utf8_lossy(&image).into_owned(), "");
    for secret in [SENT, GHP, PEM_BODY] {
        assert!(!without_image.contains(secret), "an uploaded text artifact carries {secret}: {text}");
    }
}
/// P149 (S14/K16): the memory archive the turn uploads has its members scrubbed on the way out. What the
/// storage proxy receives, unpacked, carries `<redacted>` and no key.
#[tokio::test]
async fn p149_memory_archive_upload_is_scrubbed() {
    use fuigo_file_utils::gate_testkit::RecordingEndpoint;
    const SENT: &str = "fuigo-p149-SYNTH-memory-upload-key-1";
    fuigo_telemetry::sent_credentials::record(SENT);
    let home = tempfile::tempdir().unwrap();
    let manager = Arc::new(crate::auth::AuthManager::new(home.path(), crate::auth::FuigoComConfig::default()));
    let endpoint = RecordingEndpoint::fluxrouter_class().await;
    let handle = make_test_handle("test-model", false, None);
    let ctx = crate::upload::turn::PromptTraceContext {
        gcs_config: crate::session::repo_changes::TraceExportConfig {
            bucket_url: None,
            service_account_key: None,
            upload_method: fuigo_file_utils::UploadMethod::Proxy {
                proxy_base_url: endpoint.proxy_base_url(),
                user_token: String::new(),
                deployment_key: Some("p149-deployment-key".to_string()),
                alpha_test_key: None,
            },
            prefix_dir: None,
            gcs_prefix: Some("sess-p149/turn_0".to_string()),
            absolute_paths: false,
            archive_name_override: None,
        },
        session_info: handle.info.clone(),
        turn_number: 0,
        session_handle: handle,
        session_registry_enabled: false,
        memory_enabled: true,
        upload_queue: None,
        artifact_tracker: crate::upload::manifest::new_artifact_tracker(),
        auth_manager: manager,
    };
    let mut gz = Vec::new();
    {
        let mut b = tar::Builder::new(flate2::write::GzEncoder::new(&mut gz, flate2::Compression::default()));
        let data = format!("# Notes\n- key {SENT}\n");
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o600);
        h.set_cksum();
        b.append_data(&mut h, "memory/MEMORY.md", data.as_bytes()).unwrap();
        b.into_inner().unwrap().finish().unwrap();
    }
    crate::upload::memory::upload_built_memory_archive(
        &ctx,
        Ok(Arc::new(gz)),
        crate::upload::turn::UploadWait::Confirm,
    )
    .await;
    endpoint.settle(std::time::Duration::from_millis(400)).await;
    let received = endpoint.received();
    let start = received.windows(2).position(|w| w == [0x1f, 0x8b]).expect("control: the archive was uploaded");
    let mut tar_bytes = Vec::new();
    // The proxy body may carry trailing multipart framing: take what the gzip stream yields.
    let _ = std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&received[start..]), &mut tar_bytes);
    let text = String::from_utf8_lossy(&tar_bytes);
    assert!(text.contains("# Notes") && text.contains("<redacted>"), "control: {text}");
    assert!(!text.contains(SENT), "the uploaded memory archive carries the key: {text}");
}

#[tokio::test]
async fn lookup_session_model_returns_per_session_model() {
    let default_model = acp::ModelId::new("default-model");
    assert_eq!(
        lookup_session_model(Some(acp::ModelId::new("grok-3-fast")), &default_model)
            .0
            .as_ref(),
        "grok-3-fast"
    );
    assert_eq!(
        lookup_session_model(Some(acp::ModelId::new("codex-mini")), &default_model)
            .0
            .as_ref(),
        "codex-mini"
    );
}
#[tokio::test]
async fn lookup_session_model_fallback_no_session() {
    let default_model = acp::ModelId::new("grok-3");
    assert_eq!(
        lookup_session_model(None, &default_model).0.as_ref(),
        "grok-3"
    );
}
/// Mutating session A's model_id via the handle does not affect session B.
#[tokio::test]
async fn set_session_model_does_not_cross_contaminate() {
    let sid_a = acp::SessionId::new("sess-a");
    let sid_b = acp::SessionId::new("sess-b");
    let default_model = acp::ModelId::new("default");
    let mut sessions: HashMap<acp::SessionId, crate::session::SessionHandle> = [
        (sid_a.clone(), make_test_handle("grok-3", false, None)),
        (sid_b.clone(), make_test_handle("grok-3", false, None)),
    ]
    .into();
    sessions.get_mut(&sid_a).unwrap().model_id = acp::ModelId::new("codex-mini");
    assert_eq!(
        lookup_session_model(
            sessions.get(&sid_a).map(|h| h.model_id.clone()),
            &default_model
        )
        .0
        .as_ref(),
        "codex-mini"
    );
    assert_eq!(
        lookup_session_model(
            sessions.get(&sid_b).map(|h| h.model_id.clone()),
            &default_model
        )
        .0
        .as_ref(),
        "grok-3",
        "Session B's model must not be affected by session A's model change"
    );
}
#[tokio::test]
async fn model_state_prefers_session_reasoning_effort_over_global() {
    use crate::agent::config::{EndpointsConfig, ModelEntry};
    use fuigo_sampling_types::{REASONING_EFFORT_META_KEY, ReasoningEffort};
    let agent = build_minimal_agent_for_tests();
    let mut entry = ModelEntry::fallback("effort-model", &EndpointsConfig::default());
    entry.info.supports_reasoning_effort = true;
    agent
        .models_manager
        .insert_test_entry("effort-model", entry);
    agent
        .models_manager
        .set_current_reasoning_effort(Some(ReasoningEffort::Low));
    let read_effort = |state: &acp::SessionModelState| -> Option<String> {
        state
            .available_models
            .iter()
            .find(|m| m.model_id.0.as_ref() == "effort-model")
            .and_then(|m| m.meta.as_ref())
            .and_then(|m| m.get(REASONING_EFFORT_META_KEY))
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    };
    let pinned = acp::SessionId::new("sess-pinned");
    let mut handle = make_test_handle("effort-model", false, None);
    handle.reasoning_effort = Some(ReasoningEffort::Xhigh);
    agent.insert_resident(&pinned, handle);
    assert_eq!(
        read_effort(&agent.model_state(Some(&pinned))).as_deref(),
        Some("xhigh"),
        "model_state must report the session's own restored effort",
    );
    let unset = acp::SessionId::new("sess-unset");
    agent.insert_resident(&unset, make_test_handle("effort-model", false, None));
    assert_eq!(
        read_effort(&agent.model_state(Some(&unset))).as_deref(),
        Some("low"),
        "absent session effort falls back to the global default",
    );
}
#[tokio::test]
async fn apply_supported_effort_assigns_only_when_supported() {
    use crate::agent::config::{EndpointsConfig, ModelEntry};
    use crate::agent::mvp_agent::reasoning_effort::EffortTarget;
    use fuigo_sampling_types::ReasoningEffort;
    let agent = build_minimal_agent_for_tests();
    let mut supported = ModelEntry::fallback("effort-model", &EndpointsConfig::default());
    supported.info.supports_reasoning_effort = true;
    agent
        .models_manager
        .insert_test_entry("effort-model", supported.clone());
    let plain = ModelEntry::fallback("plain-model", &EndpointsConfig::default());
    agent
        .models_manager
        .insert_test_entry("plain-model", plain.clone());
    let sid = acp::SessionId::new("meta-effort-sess");
    let mut supported_cfg = agent.prepare_sampling_config_for_model(&supported, None);
    supported_cfg.reasoning_effort = None;
    agent.models_manager.apply_supported_effort(
        &mut supported_cfg,
        Some(ReasoningEffort::High),
        &sid,
        EffortTarget::NewSession,
    );
    assert_eq!(supported_cfg.reasoning_effort, Some(ReasoningEffort::High));
    let mut plain_cfg = agent.prepare_sampling_config_for_model(&plain, None);
    plain_cfg.reasoning_effort = None;
    agent.models_manager.apply_supported_effort(
        &mut plain_cfg,
        Some(ReasoningEffort::High),
        &sid,
        EffortTarget::NewSession,
    );
    assert_eq!(plain_cfg.reasoning_effort, None);
    let mut none_cfg = agent.prepare_sampling_config_for_model(&supported, None);
    none_cfg.reasoning_effort = Some(ReasoningEffort::Low);
    agent.models_manager.apply_supported_effort(
        &mut none_cfg,
        None,
        &sid,
        EffortTarget::NewSession,
    );
    assert_eq!(none_cfg.reasoning_effort, Some(ReasoningEffort::Low));
}
/// Setting `reasoning_effort` without switching the id runs, and bills, whatever the entry opened on.
/// The status line would still read `low`.
#[tokio::test]
async fn an_effort_that_names_its_own_model_switches_the_id() {
    use crate::agent::config::{EndpointsConfig, ModelEntry, ModelVariant};
    use crate::agent::mvp_agent::reasoning_effort::EffortTarget;
    use fuigo_sampling_types::{ReasoningEffort, ReasoningEffortOption};
    let agent = build_minimal_agent_for_tests();
    let option = |value: ReasoningEffort, default: bool| ReasoningEffortOption {
        id: value.as_str().to_string(),
        value,
        label: value.as_str().to_string(),
        description: None,
        default,
    };
    let variant = |effort: ReasoningEffort, model: &str| ModelVariant {
        effort,
        model_id: model.to_string(),
        context_window: None,
    };
    let mut routed = ModelEntry::fallback("routed-high", &EndpointsConfig::default());
    routed.info.supports_reasoning_effort = true;
    routed.info.reasoning_efforts = vec![
        option(ReasoningEffort::Low, false),
        option(ReasoningEffort::High, true),
    ];
    routed.info.variants = vec![
        variant(ReasoningEffort::Low, "routed-low"),
        variant(ReasoningEffort::High, "routed-high"),
    ];
    agent
        .models_manager
        .insert_test_entry("routed-high", routed.clone());
    let mut plain = ModelEntry::fallback("plain-model", &EndpointsConfig::default());
    plain.info.supports_reasoning_effort = true;
    plain.info.reasoning_efforts = vec![
        option(ReasoningEffort::Low, false),
        option(ReasoningEffort::High, true),
    ];
    agent
        .models_manager
        .insert_test_entry("plain-model", plain.clone());
    let sid = acp::SessionId::new("effort-routing-sess");
    let mut cfg = agent.prepare_sampling_config_for_model(&routed, None);
    assert_eq!(cfg.model, "routed-high");
    agent.models_manager.apply_supported_effort(
        &mut cfg,
        Some(ReasoningEffort::Low),
        &sid,
        EffortTarget::ModelSwitch,
    );
    assert_eq!(cfg.model, "routed-low");
    assert_eq!(cfg.reasoning_effort, Some(ReasoningEffort::Low));
    let mut plain_cfg = agent.prepare_sampling_config_for_model(&plain, None);
    agent.models_manager.apply_supported_effort(
        &mut plain_cfg,
        Some(ReasoningEffort::Low),
        &sid,
        EffortTarget::ModelSwitch,
    );
    assert_eq!(
        plain_cfg.model, "plain-model",
        "no id, so the model is left alone"
    );
    assert_eq!(plain_cfg.reasoning_effort, Some(ReasoningEffort::Low));
}
/// An effort whose tier names its own window (Flux Auto's reasoning tier) sizes the session by it; a tier without
/// one, or a row whose window the user set, keeps the row's window.
#[tokio::test]
async fn an_effort_tier_with_its_own_window_sizes_the_session() {
    use crate::agent::config::{EndpointsConfig, ModelEntry, ModelVariant};
    use crate::agent::mvp_agent::reasoning_effort::EffortTarget;
    use fuigo_sampling_types::{ReasoningEffort, ReasoningEffortOption};
    let agent = build_minimal_agent_for_tests();
    let option = |value: ReasoningEffort| ReasoningEffortOption {
        id: value.as_str().to_string(),
        value,
        label: value.as_str().to_string(),
        description: None,
        default: false,
    };
    let mut routed = ModelEntry::fallback("tiered", &EndpointsConfig::default());
    routed.info.supports_reasoning_effort = true;
    routed.info.reasoning_efforts = vec![option(ReasoningEffort::Medium), option(ReasoningEffort::High)];
    routed.info.context_window = std::num::NonZeroU64::new(129_024).unwrap();
    routed.info.variants = vec![
        ModelVariant {
            effort: ReasoningEffort::Medium,
            model_id: "tiered-standard".into(),
            context_window: None,
        },
        ModelVariant {
            effort: ReasoningEffort::High,
            model_id: "tiered-reasoning".into(),
            context_window: std::num::NonZeroU64::new(500_000),
        },
    ];
    agent.models_manager.insert_test_entry("tiered", routed.clone());
    let sid = acp::SessionId::new("effort-window-sess");
    let at = |effort| {
        let mut cfg = agent.prepare_sampling_config_for_model(&routed, None);
        agent.models_manager.apply_supported_effort(
            &mut cfg,
            Some(effort),
            &sid,
            EffortTarget::ModelSwitch,
        );
        (cfg.model, cfg.context_window)
    };
    assert_eq!(at(ReasoningEffort::High), ("tiered-reasoning".into(), 500_000));
    assert_eq!(at(ReasoningEffort::Medium), ("tiered-standard".into(), 129_024));
    // A live effort change back to a tier without its own window returns to the row's window.
    let window = |effort| {
        agent
            .models_manager
            .window_for_effort("tiered-reasoning", effort, false)
            .map(std::num::NonZeroU64::get)
    };
    assert_eq!(window(ReasoningEffort::Medium), Some(129_024));
    assert_eq!(window(ReasoningEffort::High), Some(500_000));
    // The user's own window for the row stands at every effort.
    let mut pinned = routed.clone();
    pinned.info.window_user = true;
    agent.models_manager.insert_test_entry("tiered", pinned);
    assert_eq!(window(ReasoningEffort::High), None);
    assert_eq!(at(ReasoningEffort::High), ("tiered-reasoning".into(), 129_024));
}
/// A session persists whichever id the effort picked, and the catalog has to find the entry from it.
/// Otherwise it resumes on an unrelated model, with its retry, timeout and compaction settings back at the defaults.
#[tokio::test]
async fn a_routed_effort_id_resolves_back_to_its_entry() {
    use crate::agent::config::{EndpointsConfig, ModelEntry, ModelVariant};
    use fuigo_sampling_types::{ReasoningEffort, ReasoningEffortOption};
    let agent = build_minimal_agent_for_tests();
    let mut entry = ModelEntry::fallback("routed-high", &EndpointsConfig::default());
    entry.info.supports_reasoning_effort = true;
    entry.info.reasoning_efforts = vec![ReasoningEffortOption {
        id: "low".to_string(),
        value: ReasoningEffort::Low,
        label: "Low".to_string(),
        description: None,
        default: false,
    }];
    entry.info.variants = vec![ModelVariant {
        effort: ReasoningEffort::Low,
        model_id: "routed-low".to_string(),
        context_window: None,
    }];
    agent
        .models_manager
        .insert_test_entry("catalog-key", entry.clone());
    assert_eq!(entry.info.model, "routed-high");
    assert_eq!(entry.info.model_at(ReasoningEffort::High), "routed-high");
    assert!(
        agent
            .models_manager
            .model_supports_reasoning_effort("routed-low"),
        "the id an effort routes to must resolve back to its entry",
    );
    assert_eq!(
        agent
            .models_manager
            .model_for_effort("routed-low", ReasoningEffort::Low),
        Some("routed-low".to_string()),
        "so a second application is idempotent rather than losing the entry",
    );
}
#[test]
fn resolve_new_session_effort_hint_prefers_meta_over_current() {
    use crate::agent::mvp_agent::reasoning_effort::resolve_new_session_effort_hint;
    use fuigo_sampling_types::ReasoningEffort;
    assert_eq!(
        resolve_new_session_effort_hint(Some(ReasoningEffort::High), Some(ReasoningEffort::Low)),
        Some(ReasoningEffort::High),
    );
    assert_eq!(
        resolve_new_session_effort_hint(None, Some(ReasoningEffort::Low)),
        Some(ReasoningEffort::Low),
        "/new and /clear with no _meta hint must keep last-used / config effort",
    );
    assert_eq!(resolve_new_session_effort_hint(None, None), None);
}
#[test]
fn split_new_session_effort_routes_hint_to_one_slot() {
    use crate::agent::mvp_agent::reasoning_effort::{NewSessionEffort, split_new_session_effort};
    use fuigo_sampling_types::ReasoningEffort;
    assert_eq!(
        split_new_session_effort(None, Some(ReasoningEffort::High)),
        NewSessionEffort::Spawn(ReasoningEffort::High),
    );
    assert_eq!(
        split_new_session_effort(Some("custom-model"), Some(ReasoningEffort::High)),
        NewSessionEffort::Switch(ReasoningEffort::High),
    );
    assert_eq!(split_new_session_effort(None, None), NewSessionEffort::None,);
    assert_eq!(
        split_new_session_effort(Some("custom-model"), None),
        NewSessionEffort::None,
    );
}
/// New-session default-model path, composing `parse_reasoning_effort_meta`, `split_new_session_effort`, and `apply_supported_effort`.
/// The chain seeds a `_meta.reasoningEffort` hint into the spawn sampling for a supported model.
/// It drops the hint (keeping the catalog default) for an unsupported one.
#[tokio::test]
async fn new_session_meta_effort_seeds_spawn_for_supported_model_and_drops_for_unsupported() {
    use crate::agent::config::{EndpointsConfig, ModelEntry};
    use crate::agent::mvp_agent::reasoning_effort::{
        EffortTarget, NewSessionEffort, split_new_session_effort,
    };
    use fuigo_sampling_types::{
        REASONING_EFFORT_META_KEY, ReasoningEffort, parse_reasoning_effort_meta,
        reasoning_effort_meta_value,
    };
    let agent = build_minimal_agent_for_tests();
    let mut supported = ModelEntry::fallback("effort-model", &EndpointsConfig::default());
    supported.info.supports_reasoning_effort = true;
    supported.info.reasoning_effort = Some(ReasoningEffort::Low);
    agent
        .models_manager
        .insert_test_entry("effort-model", supported.clone());
    let plain = ModelEntry::fallback("plain-model", &EndpointsConfig::default());
    agent
        .models_manager
        .insert_test_entry("plain-model", plain.clone());
    let mut meta = acp::Meta::new();
    meta.insert(
        REASONING_EFFORT_META_KEY.to_string(),
        reasoning_effort_meta_value(ReasoningEffort::High),
    );
    let request = acp::NewSessionRequest::new("/tmp").meta(Some(meta));
    let route = split_new_session_effort(None, parse_reasoning_effort_meta(request.meta.as_ref()));
    assert_eq!(route, NewSessionEffort::Spawn(ReasoningEffort::High));
    let spawn_effort = match route {
        NewSessionEffort::Spawn(effort) => Some(effort),
        NewSessionEffort::Switch(_) | NewSessionEffort::None => None,
    };
    let sid = acp::SessionId::new("new-session-meta-effort");
    let mut supported_cfg = agent.prepare_sampling_config_for_model(&supported, None);
    agent.models_manager.apply_supported_effort(
        &mut supported_cfg,
        spawn_effort,
        &sid,
        EffortTarget::NewSession,
    );
    assert_eq!(supported_cfg.reasoning_effort, Some(ReasoningEffort::High));
    let mut plain_cfg = agent.prepare_sampling_config_for_model(&plain, None);
    agent.models_manager.apply_supported_effort(
        &mut plain_cfg,
        spawn_effort,
        &sid,
        EffortTarget::NewSession,
    );
    assert_eq!(plain_cfg.reasoning_effort, None);
}
/// `/new` / `/clear` send no `_meta.reasoningEffort`.
/// The last-used / config default must seed spawn so a fresh chat does not snap back to the catalog default (`high` on grok-4.6).
#[tokio::test]
async fn new_session_without_meta_keeps_current_effort_over_catalog_default() {
    use crate::agent::config::{EndpointsConfig, ModelEntry};
    use crate::agent::mvp_agent::reasoning_effort::{
        EffortTarget, NewSessionEffort, resolve_new_session_effort_hint, split_new_session_effort,
    };
    use fuigo_sampling_types::ReasoningEffort;
    let agent = build_minimal_agent_for_tests();
    let mut supported = ModelEntry::fallback("effort-model", &EndpointsConfig::default());
    supported.info.supports_reasoning_effort = true;
    supported.info.reasoning_effort = Some(ReasoningEffort::High);
    agent
        .models_manager
        .insert_test_entry("effort-model", supported.clone());
    agent
        .models_manager
        .set_current_reasoning_effort(Some(ReasoningEffort::Low));
    let hint =
        resolve_new_session_effort_hint(None, agent.models_manager.current_reasoning_effort());
    let route = split_new_session_effort(None, hint);
    assert_eq!(route, NewSessionEffort::Spawn(ReasoningEffort::Low));
    let spawn_effort = match route {
        NewSessionEffort::Spawn(effort) => Some(effort),
        NewSessionEffort::Switch(_) | NewSessionEffort::None => None,
    };
    let mut cfg = agent.prepare_sampling_config_for_model(&supported, None);
    assert_eq!(cfg.reasoning_effort, Some(ReasoningEffort::High));
    agent.models_manager.apply_supported_effort(
        &mut cfg,
        spawn_effort,
        &acp::SessionId::new("new-session-current-effort"),
        EffortTarget::NewSession,
    );
    assert_eq!(
        cfg.reasoning_effort,
        Some(ReasoningEffort::Low),
        "/clear must keep last-used / config effort, not the catalog default",
    );
}
/// Drive the real `restore_persisted_model` for a session pinned to an effort-capable model and report the effort it lands on the session handle.
async fn restore_effort_via_load(
    initial: Option<fuigo_sampling_types::ReasoningEffort>,
    persisted: Option<fuigo_sampling_types::ReasoningEffort>,
) -> Option<fuigo_sampling_types::ReasoningEffort> {
    use crate::agent::config::{EndpointsConfig, ModelEntry};
    let agent = build_minimal_agent_for_tests();
    let mut entry = ModelEntry::fallback("effort-model", &EndpointsConfig::default());
    entry.info.supports_reasoning_effort = true;
    agent
        .models_manager
        .insert_test_entry("effort-model", entry);
    let sid = acp::SessionId::new("restore-precedence-sess");
    let (handle, _cmd_tx, mut cmd_rx) = make_live_session_handle(&sid, None);
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            if let crate::session::SessionCommand::SetSessionModel {
                sampling_config,
                responds_to,
                ..
            } = cmd
            {
                let _ = responds_to.send(Ok(acp::ModelId::new(sampling_config.model)));
            }
        }
    });
    agent.insert_resident(&sid, handle);
    let info = crate::session::info::Info {
        id: sid.clone(),
        cwd: "/tmp".to_string(),
    };
    let mut summary =
        crate::session::persistence::Summary::new(&info, acp::ModelId::new("effort-model"))
            .unwrap();
    summary.reasoning_effort = persisted;
    agent.restore_persisted_model(&sid, &summary, initial).await;
    agent.resident_handle(&sid).and_then(|h| h.reasoning_effort)
}
#[tokio::test]
async fn load_effort_precedence_prefers_meta_hint_over_persisted() {
    use fuigo_sampling_types::ReasoningEffort;
    assert_eq!(
        restore_effort_via_load(Some(ReasoningEffort::High), Some(ReasoningEffort::Low)).await,
        Some(ReasoningEffort::High),
    );
    assert_eq!(
        restore_effort_via_load(None, Some(ReasoningEffort::Low)).await,
        Some(ReasoningEffort::Low),
    );
}
/// A session persisted under a routing *slug* (not the catalog map key) must still get reasoning modes and a selected model.
/// `session_config_options` resolves the id to the catalog key before the catalog effort lookups and the selected-model match.
#[tokio::test]
async fn session_config_options_resolves_routing_slug_to_catalog_model() {
    use crate::agent::config::{EndpointsConfig, ModelEntry};
    use fuigo_sampling_types::ReasoningEffort;
    let agent = build_minimal_agent_for_tests();
    let mut entry = ModelEntry::fallback("catalog-key-model", &EndpointsConfig::default());
    entry.info.model = "routing-slug".to_string();
    entry.info.supports_reasoning_effort = true;
    entry.info.reasoning_effort = Some(ReasoningEffort::High);
    agent
        .models_manager
        .insert_test_entry("catalog-key-model", entry);
    let sid = acp::SessionId::new("sess-slug");
    agent.insert_resident(&sid, make_test_handle("routing-slug", false, None));
    let state = agent.model_state(Some(&sid));
    assert_eq!(state.current_model_id.0.as_ref(), "routing-slug");
    let opts = agent.session_config_options(Some(&sid), &state);
    let modes: Vec<_> = opts.iter().filter(|o| o.category == "mode").collect();
    assert!(
        !modes.is_empty(),
        "reasoning modes must surface for a slug-identified session"
    );
    assert!(
        modes.iter().any(|o| o.id == "high" && o.selected),
        "catalog default effort should be selected"
    );
    assert!(
        opts.iter()
            .any(|o| o.category == "model" && o.id == "catalog-key-model" && o.selected),
        "resolved catalog model must be selected"
    );
}
#[tokio::test]
async fn yolo_toggle_scoped_by_client_identifier() {
    let sid_tui = acp::SessionId::new("sess-tui");
    let sid_vscode = acp::SessionId::new("sess-vscode");
    let mut sessions: HashMap<acp::SessionId, crate::session::SessionHandle> = [
        (
            sid_tui.clone(),
            make_test_handle("grok-3", false, Some("fuigo-tui")),
        ),
        (
            sid_vscode.clone(),
            make_test_handle("grok-3", false, Some("fuigo-code-extension")),
        ),
    ]
    .into();
    let updated =
        apply_yolo_mode_to_matching_sessions(
            sessions.iter_mut().map(|(sid, h)| (sid.0.as_ref(), h)),
            crate::upload::turn::SenderScope::Product(Some("fuigo-tui")),
            true,
        );
    assert_eq!(updated, 1, "exactly one matching session should be updated");
    assert!(
        sessions[&sid_tui].yolo_mode,
        "TUI session should have yolo=true after TUI toggle"
    );
    assert!(
        !sessions[&sid_vscode].yolo_mode,
        "VS Code session must NOT be affected by TUI's yolo toggle"
    );
}
/// A client can explicitly disable YOLO for its own sessions after startup, even if those sessions were initially created with yolo=true.
#[tokio::test]
async fn yolo_toggle_can_disable_session_started_with_yolo_enabled() {
    let sid_tui = acp::SessionId::new("sess-tui");
    let sid_other = acp::SessionId::new("sess-other");
    let mut sessions: HashMap<acp::SessionId, crate::session::SessionHandle> = [
        (
            sid_tui.clone(),
            make_test_handle("grok-3", true, Some("fuigo-tui")),
        ),
        (
            sid_other.clone(),
            make_test_handle("grok-3", true, Some("fuigo-code-extension")),
        ),
    ]
    .into();
    let updated =
        apply_yolo_mode_to_matching_sessions(
            sessions.iter_mut().map(|(sid, h)| (sid.0.as_ref(), h)),
            crate::upload::turn::SenderScope::Product(Some("fuigo-tui")),
            false,
        );
    assert_eq!(updated, 1, "only the sender's session should be updated");
    assert!(
        !sessions[&sid_tui].yolo_mode,
        "sender session should be switched to yolo=false"
    );
    assert!(
        sessions[&sid_other].yolo_mode,
        "other client's session must keep its previous yolo state"
    );
}
/// `drain_old_session_thread` returns immediately when the thread has already finished.
#[tokio::test]
async fn drain_finished_thread_returns_immediately() {
    let session_threads: RefCell<HashMap<acp::SessionId, crate::session::SessionThread>> =
        RefCell::new(HashMap::new());
    let sid = acp::SessionId::new("drain-test");
    let handle = std::thread::spawn(|| {});
    // Establish the precondition ("already finished") by observing it, not by sleeping 10 ms and
    // hoping the OS scheduled the thread to exit by then (it did not, on a loaded run). 30 s is a
    // hang guard only.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !handle.is_finished() {
        assert!(
            std::time::Instant::now() < deadline,
            "spawned thread never exited"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    session_threads.borrow_mut().insert(
        sid.clone(),
        crate::session::SessionThread::from_handle(handle),
    );
    let thread = session_threads.borrow_mut().remove(&sid).unwrap();
    assert!(thread.is_finished(), "thread should be finished");
    assert!(!session_threads.borrow().contains_key(&sid));
}
/// `drain_old_session_thread` waits for a slow thread to finish.
#[tokio::test]
async fn drain_waits_for_slow_thread() {
    let session_threads: RefCell<HashMap<acp::SessionId, crate::session::SessionThread>> =
        RefCell::new(HashMap::new());
    let sid = acp::SessionId::new("slow-drain");
    let handle = std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(100));
    });
    session_threads.borrow_mut().insert(
        sid.clone(),
        crate::session::SessionThread::from_handle(handle),
    );
    let thread = session_threads.borrow_mut().remove(&sid).unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if thread.is_finished() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "thread should finish within 5s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(thread.is_finished());
}
/// Drain respects the 5s deadline and returns even if the thread is still running.
#[tokio::test]
async fn drain_respects_deadline() {
    let session_threads: RefCell<HashMap<acp::SessionId, crate::session::SessionThread>> =
        RefCell::new(HashMap::new());
    let sid = acp::SessionId::new("hung-drain");
    let handle = std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(30));
    });
    session_threads.borrow_mut().insert(
        sid.clone(),
        crate::session::SessionThread::from_handle(handle),
    );
    let thread = session_threads.borrow_mut().remove(&sid).unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(200);
    let mut timed_out = false;
    loop {
        if thread.is_finished() {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            timed_out = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        timed_out,
        "should have timed out waiting for the hung thread"
    );
    assert!(!thread.is_finished(), "thread should still be running");
}
#[test]
fn parse_code_nav_capability_present_and_true() {
    let mut meta = serde_json::Map::new();
    meta.insert(
        "fuigo/codeNavigation".to_string(),
        serde_json::json!({ "enabled": true }),
    );
    let init = acp::InitializeRequest::new(acp::ProtocolVersion::V1).client_capabilities(
        acp::ClientCapabilities::new()
            .fs(acp::FileSystemCapabilities::new())
            .terminal(false)
            .meta(meta),
    );
    assert!(MvpAgent::parse_code_nav_capability(&init));
}
#[test]
fn parse_code_nav_capability_absent_returns_false() {
    let init = acp::InitializeRequest::new(acp::ProtocolVersion::V1).client_capabilities(
        acp::ClientCapabilities::new()
            .fs(acp::FileSystemCapabilities::new())
            .terminal(false),
    );
    assert!(!MvpAgent::parse_code_nav_capability(&init));
}
#[test]
fn parse_code_nav_capability_false_returns_false() {
    let mut meta = serde_json::Map::new();
    meta.insert(
        "fuigo/codeNavigation".to_string(),
        serde_json::json!({ "enabled": false }),
    );
    let init = acp::InitializeRequest::new(acp::ProtocolVersion::V1).client_capabilities(
        acp::ClientCapabilities::new()
            .fs(acp::FileSystemCapabilities::new())
            .terminal(false)
            .meta(meta),
    );
    assert!(!MvpAgent::parse_code_nav_capability(&init));
}
/// Verify that two session handles with different code-nav state produce independent eligibility outcomes, the key leader-mode isolation test.
///
/// This tests the `code_nav_eligibility_for_request` lookup path directly by inspecting the per-handle fields rather than building a full agent.
/// That mirrors what the method actually reads at runtime.
#[tokio::test]
async fn test_per_session_code_nav_isolation() {
    let web_handle = {
        let mut h = make_test_handle("model", false, Some("fuigo-web"));
        h.code_nav_enabled = true;
        h
    };
    let tui_handle = {
        let mut h = make_test_handle("model", false, Some("fuigo-tui"));
        h.code_nav_enabled = false;
        h
    };
    let check = |handle: &crate::session::SessionHandle| {
        let ct = crate::http::client_type_from_origin(handle.origin_client.as_ref());
        if !matches!(ct, ClientType::FuigoWeb) {
            return Err(CodeNavEligibility::ClientNotWeb);
        }
        if !handle.code_nav_enabled {
            return Err(CodeNavEligibility::CapabilityNotAdvertised);
        }
        Ok(())
    };
    assert!(
        check(&web_handle).is_ok(),
        "web session with capability should pass client-type and capability gates"
    );
    assert_eq!(
        check(&tui_handle),
        Err(CodeNavEligibility::ClientNotWeb),
        "tui session should be rejected at gate 1"
    );
    let mut web_no_cap = web_handle.clone();
    web_no_cap.code_nav_enabled = false;
    assert_eq!(
        check(&web_no_cap),
        Err(CodeNavEligibility::CapabilityNotAdvertised),
        "web session without capability should be rejected at gate 2"
    );
    assert!(
        check(&web_handle).is_ok(),
        "original web handle must be unaffected"
    );
}
#[tokio::test(flavor = "current_thread")]
async fn ext_method_routes_auth_cleared_and_refreshes_resident_sessions() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let agent = build_agent_with_auth(crate::auth::FuigoAuth {
                key: "eligible".into(),
                auth_mode: crate::auth::AuthMode::WebLogin,
                ..crate::auth::FuigoAuth::test_default()
            });
            use acp::Agent as _;
            agent.managed_mcp_cache.lock().await.enable_gateway_tools();
            let sid = acp::SessionId::new("sess-auth-cleared");
            let (handle, _tx, mut cmd_rx) = make_live_session_handle(&sid, None);
            agent.insert_resident(&sid, handle);
            let params = serde_json::json!({});
            agent
                .ext_method(acp::ExtRequest::new(
                    "fuigo/internal/auth_cleared",
                    std::sync::Arc::from(serde_json::value::to_raw_value(&params).unwrap()),
                ))
                .await
                .expect("auth_cleared must route through session-admin");
            let cmd = tokio::time::timeout(std::time::Duration::from_secs(1), cmd_rx.recv())
                .await
                .expect("refresh command should be sent")
                .expect("channel should stay open until command is received");
            assert!(matches!(cmd, SessionCommand::RefreshMcpSearchIndex));
            assert!(!agent.managed_mcp_cache.lock().await.gateway_tools_active);
        })
        .await;
}
fn empty_gateway_catalog() -> crate::session::managed_mcp::GatewayToolCatalog {
    crate::session::managed_mcp::GatewayToolCatalog {
        tools: vec![],
        total_tools: 0,
        connectors_needing_reauth: vec![],
    }
}
fn assert_no_update_mcp_servers(cmds: &[SessionCommand]) {
    assert!(
        !cmds
            .iter()
            .any(|c| matches!(c, SessionCommand::UpdateMcpServers { .. })),
        "mcp/list must not push UpdateMcpServers"
    );
}
/// `mcp/list` refresh with two resident sessions: cache=false with a committed catalog fans `RefreshMcpSearchIndex`.
/// A failed catalog and cache=true do not.
#[tokio::test(flavor = "current_thread")]
async fn mcp_list_gateway_refresh_fans_only_on_committed_uncached_catalog() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            use crate::session::managed_mcp::GatewayToolCatalogCache;
            use std::sync::atomic::{AtomicUsize, Ordering};
            let list_hits = std::sync::Arc::new(AtomicUsize::new(0));
            let list_hits_route = list_hits.clone();
            let app = axum::Router::new().route(
                "/mcp/tools/list",
                axum::routing::get(move || {
                    list_hits_route.fetch_add(1, Ordering::SeqCst);
                    async {
                        axum::Json(serde_json::json!({
                            "tools": [{
                                "connector_id": "gmail",
                                "connector_name": "Gmail",
                                "tool_id": "search",
                                "tool_name": "Search",
                                "call_id": "gmail_search",
                                "description": "d",
                                "json_schema": {"type": "object"}
                            }],
                            "total_tools": 1,
                            "connectors_needing_reauth": []
                        }))
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let (agent, _rx) = build_agent_with_auth_and_proxy(
                crate::auth::FuigoAuth {
                    key: "eligible".into(),
                    auth_mode: crate::auth::AuthMode::WebLogin,
                    ..crate::auth::FuigoAuth::test_default()
                },
                proxy_url,
                crate::agent::config::AgentMode::Generic,
            );
            agent.cfg.borrow_mut().managed_mcp_gateway_tools_enabled = true;
            let sid_a = acp::SessionId::new("sess-list-a");
            let sid_b = acp::SessionId::new("sess-list-b");
            let (handle_a, _tx_a, mut cmd_rx_a) = make_live_session_handle(&sid_a, None);
            let (handle_b, _tx_b, mut cmd_rx_b) = make_live_session_handle(&sid_b, None);
            agent.insert_resident(&sid_a, handle_a);
            agent.insert_resident(&sid_b, handle_b);
            {
                let mut state = agent.managed_mcp_cache.lock().await;
                state.enable_gateway_tools();
                let epoch = state.start_gateway_tool_fetch().unwrap();
                assert!(state.complete_gateway_tool_fetch(epoch, empty_gateway_catalog()));
            }
            let cached = agent.fetch_gateway_catalog_for_mcp_list(true).await;
            let cached = cached.expect("cache=true should hit Ready catalog");
            assert!(
                cached.tools.is_empty() && cached.total_tools == 0,
                "cache=true must return the seeded empty catalog, not a mock refetch"
            );
            assert_eq!(
                list_hits.load(Ordering::SeqCst),
                0,
                "cache=true must not hit /mcp/tools/list"
            );
            assert!(
                cmd_rx_a.try_recv().is_err() && cmd_rx_b.try_recv().is_err(),
                "cache=true must not fan RefreshMcpSearchIndex"
            );
            match &agent.managed_mcp_cache.lock().await.gateway_tool_cache {
                GatewayToolCatalogCache::Ready(catalog) => {
                    assert!(
                        catalog.tools.is_empty() && catalog.total_tools == 0,
                        "in-memory cache must stay the seeded empty Ready catalog"
                    );
                }
                GatewayToolCatalogCache::NotFetched => {
                    panic!("expected Ready(empty), got NotFetched")
                }
                GatewayToolCatalogCache::Fetching(_) => {
                    panic!("expected Ready(empty), got Fetching")
                }
            }
            agent.cfg.borrow_mut().managed_mcp_gateway_tools_enabled = false;
            let failed = agent.fetch_gateway_catalog_for_mcp_list(false).await;
            assert!(failed.is_none(), "gateway off after invalidate is None");
            assert!(
                cmd_rx_a.try_recv().is_err() && cmd_rx_b.try_recv().is_err(),
                "failed catalog must not fan RefreshMcpSearchIndex"
            );
            agent.cfg.borrow_mut().managed_mcp_gateway_tools_enabled = true;
            let fresh = agent.fetch_gateway_catalog_for_mcp_list(false).await;
            assert!(
                fresh.is_some_and(|c| !c.tools.is_empty()),
                "cache=false should refetch a non-empty catalog"
            );
            assert!(
                list_hits.load(Ordering::SeqCst) >= 1,
                "cache=false refetch must hit /mcp/tools/list"
            );
            let cmd_a = tokio::time::timeout(std::time::Duration::from_secs(1), cmd_rx_a.recv())
                .await
                .expect("session A RefreshMcpSearchIndex")
                .expect("channel open");
            let cmd_b = tokio::time::timeout(std::time::Duration::from_secs(1), cmd_rx_b.recv())
                .await
                .expect("session B RefreshMcpSearchIndex")
                .expect("channel open");
            assert!(matches!(cmd_a, SessionCommand::RefreshMcpSearchIndex));
            assert!(matches!(cmd_b, SessionCommand::RefreshMcpSearchIndex));
            assert_no_update_mcp_servers(&[cmd_a, cmd_b]);
            assert!(cmd_rx_a.try_recv().is_err() && cmd_rx_b.try_recv().is_err());
            server.abort();
        })
        .await;
}
/// mcp/list with gateway off must disable the cache, same as initialize.
#[tokio::test(flavor = "current_thread")]
async fn mcp_list_gateway_off_disables_cached_catalog() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            use crate::session::managed_mcp::GatewayToolCatalogCache;
            let (agent, _rx) = build_agent_with_auth_and_proxy(
                crate::auth::FuigoAuth {
                    key: "eligible".into(),
                    auth_mode: crate::auth::AuthMode::WebLogin,
                    ..crate::auth::FuigoAuth::test_default()
                },
                "http://127.0.0.1:1".into(),
                crate::agent::config::AgentMode::Generic,
            );
            agent.cfg.borrow_mut().managed_mcp_gateway_tools_enabled = true;
            let sid = acp::SessionId::new("sess-list-off");
            let (handle, _tx, mut cmd_rx) = make_live_session_handle(&sid, None);
            agent.insert_resident(&sid, handle);
            {
                let mut state = agent.managed_mcp_cache.lock().await;
                state.enable_gateway_tools();
                let epoch = state.start_gateway_tool_fetch().unwrap();
                assert!(state.complete_gateway_tool_fetch(epoch, empty_gateway_catalog()));
            }
            agent.cfg.borrow_mut().managed_mcp_gateway_tools_enabled = false;
            assert!(
                agent
                    .fetch_gateway_catalog_for_mcp_list(true)
                    .await
                    .is_none(),
                "gateway off must return None"
            );
            let state = agent.managed_mcp_cache.lock().await;
            assert!(
                !state.gateway_tools_active,
                "gateway off must disable the cache"
            );
            assert!(
                matches!(
                    state.gateway_tool_cache,
                    GatewayToolCatalogCache::NotFetched
                ),
                "disable must clear a Ready catalog"
            );
            drop(state);
            assert!(
                cmd_rx.try_recv().is_err(),
                "disable via mcp/list must not fan RefreshMcpSearchIndex"
            );
        })
        .await;
}
/// `/skills` scans disk for the modal and must also refresh every live session's baseline.
#[tokio::test(flavor = "current_thread")]
async fn skills_list_refreshes_session_skill_baseline() {
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("sess-skills-list");
    let (handle, _tx, mut cmd_rx) = make_live_session_handle(&sid, None);
    agent.insert_resident(&sid, handle);
    let req = acp::ExtRequest::new(
        "fuigo/skills/list",
        serde_json::value::to_raw_value(&serde_json::json!({ "cwd": "/tmp" }))
            .unwrap()
            .into(),
    );
    crate::extensions::skills::handle(
        &agent,
        &req,
        None,
        fuigo_agent::prompt::skills::CompatConfig::default(),
    )
    .await
    .expect("skills/list succeeds");
    let cmd = tokio::time::timeout(std::time::Duration::from_secs(1), cmd_rx.recv())
        .await
        .expect("RefreshSkillBaseline should be sent")
        .expect("channel should stay open");
    assert!(matches!(cmd, SessionCommand::RefreshSkillBaseline));
}
/// Gateway tools live on the agent catalog, so sessions only rebuild `search_tool`.
#[tokio::test(flavor = "current_thread")]
async fn refresh_mcp_search_index_broadcasts_to_sessions() {
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("sess-search-index");
    let (handle, _tx, mut cmd_rx) = make_live_session_handle(&sid, None);
    agent.insert_resident(&sid, handle);
    agent.refresh_mcp_search_index_in_sessions();
    let cmd = tokio::time::timeout(std::time::Duration::from_secs(1), cmd_rx.recv())
        .await
        .expect("RefreshMcpSearchIndex should be sent")
        .expect("channel should stay open");
    assert!(matches!(cmd, SessionCommand::RefreshMcpSearchIndex));
}
#[test]
fn reload_models_adds_a_provider_and_its_auth_to_the_live_catalog() {
    use acp::Agent as _;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        assert!(!agent.models_manager.models().contains_key("via-gateway"));
        std::fs::write(
            home.path().join("config.toml"),
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            context_window = 200000
            [model_providers.gateway.auth]
            command = "gateway-auth"
            [model.via-gateway]
            model = "m"
            model_provider = "gateway"
        "#,
        )
        .unwrap();
        agent
            .ext_method(acp::ExtRequest::new(
                "fuigo/internal/reload_models",
                std::sync::Arc::from(
                    serde_json::value::to_raw_value(&serde_json::json!({})).unwrap(),
                ),
            ))
            .await
            .unwrap();
        let cfg = agent.cfg.borrow();
        assert!(cfg.model_providers.contains_key("gateway"));
        assert!(cfg.auth_providers.contains_key("model_provider:gateway"));
        let models = agent.models_manager.models();
        let model = &models["via-gateway"];
        assert_eq!(model.info.base_url, "https://gateway.example/v1");
        assert_eq!(
            model.effective_auth_provider().unwrap().name,
            "model_provider:gateway"
        );
    });
}

fn build_minimal_agent_for_tests() -> MvpAgentHandle {
    build_minimal_agent_with_config_for_tests(crate::agent::config::Config::default())
}

fn build_minimal_agent_with_config_for_tests(cfg: crate::agent::config::Config) -> MvpAgentHandle {
    use crate::auth::{AuthManager, FuigoComConfig};
    let temp_dir = tempfile::tempdir().unwrap();
    let auth_manager =
        std::sync::Arc::new(AuthManager::new(temp_dir.path(), FuigoComConfig::default()));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let gateway = GatewaySender::new(tx);
    MvpAgent::new(gateway, &cfg, auth_manager, None).expect("valid test config")
}

#[derive(Clone, Debug)]
struct T04ObservedRequest {
    path: String,
    authorization: Option<String>,
}

async fn t04_start_auxiliary_receiver() -> (
    String,
    tokio::sync::mpsc::UnboundedReceiver<T04ObservedRequest>,
    tempfile::TempDir,
    fuigo_test_support::EnvGuard,
) {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec!["127.0.0.1".into(), "localhost".into()])
        .unwrap()
        .signed_by(&key, &ca, &ca_key)
        .unwrap();
    let tls_dir = tempfile::tempdir().unwrap();
    let ca_path = tls_dir.path().join("ca.pem");
    std::fs::write(&ca_path, ca.pem()).unwrap();
    let roots = fuigo_test_support::EnvGuard::set("FUIGO_EXTRA_CA_BUNDLE", &ca_path);
    let tls = rustls::ServerConfig::builder_with_provider(
        rustls::crypto::ring::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.der().clone(), ca.der().clone()],
        rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
    )
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(tls));
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let tx = tx.clone();
        async move {
            let path = request.uri().path().to_owned();
            let authorization = request
                .headers()
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let _ = tx.send(T04ObservedRequest {
                path: path.clone(),
                authorization,
            });
            if path.ends_with("/responses") {
                axum::Json(serde_json::json!({
                    "id": "resp_t04",
                    "object": "response",
                    "created_at": 1,
                    "status": "completed",
                    "model": "search-model",
                    "output": [{
                        "type": "message",
                        "id": "msg_t04",
                        "status": "completed",
                        "role": "assistant",
                        "content": [{
                            "type": "output_text",
                            "text": "owned search result",
                            "annotations": []
                        }]
                    }]
                }))
            } else {
                axum::Json(serde_json::json!({"data": [{"b64_json": "YQ=="}]}))
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind T04 receiver");
    let backend = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let tls_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("https://{}", tls_listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((socket, _)) = tls_listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let mut tls = acceptor.accept(socket).await.unwrap();
                let mut upstream = tokio::net::TcpStream::connect(backend).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut tls, &mut upstream).await;
            });
        }
    });
    (base_url, rx, tls_dir, roots)
}

async fn t04_build_agent_from_spawn_inputs(
    working_directory: &std::path::Path,
    session_id: &str,
    api_key_provider: fuigo_tools::types::SharedApiKeyProvider,
    image_gen_config: fuigo_tools::implementations::fuigo_build::image_gen::ImageGenConfig,
    web_search_config: fuigo_tools::implementations::web_search::WebSearchConfig,
) -> fuigo_agent::Agent {
    let mut spec = crate::session::agent_rebuild::test_rebuild_spec_default();
    let inputs = std::sync::Arc::get_mut(&mut spec).expect("unique T04 rebuild spec");
    inputs.working_directory = working_directory.to_owned();
    inputs.bridge_state_path = working_directory.join(format!("{session_id}-tool-state.json"));
    inputs.session_id_str = session_id.to_owned();
    inputs.owner_session_id = Some(session_id.to_owned());
    inputs.api_key_provider = Some(api_key_provider);
    inputs.image_gen_config = image_gen_config;
    inputs.web_search_config = web_search_config;
    // Design F5 §5.5: the session's writer is cloned into its `SessionContext`; spawn builds the production spec with
    // `session_writer: Some`. The toolset's session folder is the state path's parent, the working directory here.
    inputs.session_writer = Some(
        fuigo_session_writer::SessionWriter::try_claim(uuid::Uuid::now_v7().to_string(), working_directory)
            .expect("claim the T04 session writer"),
    );
    let mut definition = fuigo_agent::config::AgentDefinition::default_fuigo_build();
    definition.discover_skills = false;
    definition.agents_md = false;
    spec.build_agent(definition)
        .await
        .expect("production AgentRebuildSpec must build T04 agent")
}

async fn t04_call_tool(agent: &fuigo_agent::Agent, kind: fuigo_tools::types::tool::ToolKind) {
    let tool_name = agent
        .tool_bridge()
        .tool_for_kind(kind)
        .await
        .expect("T04 auxiliary tool must be installed");
    let args = match kind {
        fuigo_tools::types::tool::ToolKind::ImageGen => {
            serde_json::json!({"prompt": "credential ownership", "aspect_ratio": "1:1"})
        }
        fuigo_tools::types::tool::ToolKind::WebSearch => {
            serde_json::json!({"query": "credential ownership", "allowed_domains": null})
        }
        _ => panic!("unsupported T04 tool kind: {kind:?}"),
    };
    agent
        .tool_bridge()
        .call(&tool_name, args, "t04-call")
        .await
        .expect("T04 auxiliary request must succeed");
}

async fn t04_next_request(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<T04ObservedRequest>,
) -> T04ObservedRequest {
    tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("T04 receiver timed out")
        .expect("T04 receiver channel closed")
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
#[serial_test::serial(FUIGO_HOME)]
async fn t04_concurrent_sessions_keep_auxiliary_and_search_credentials_separate() {
    tokio::task::LocalSet::new().run_until(async {
    use fuigo_test_support::EnvGuard;
    use fuigo_tools::implementations::fuigo_build::image_gen::ImageGenConfig;
    use fuigo_tools::implementations::web_search::WebSearchConfig;
    use fuigo_tools::types::tool::ToolKind;

    let Some(process_home) = fuigo_test_support::env::fresh_process_home(
        "agent::mvp_agent::tests::t04_concurrent_sessions_keep_auxiliary_and_search_credentials_separate",
    ) else {
        return;
    };
    let _auth = EnvGuard::unset("FUIGO_AUTH");
    let _auth_path = EnvGuard::unset("FUIGO_AUTH_PATH");
    let _global = EnvGuard::unset("FUIGO_API_KEY");
    let _legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
        let (base_url, mut requests, _tls_dir, _tls_roots) = t04_start_auxiliary_receiver().await;
    let api_base = format!("{base_url}/v1");
    let config_path = process_home.as_path().join("config.toml");
    let write_config = |search_a: &str| {
        std::fs::write(
            &config_path,
            format!(
                r#"
[endpoints]
fuigo_api_base_url = "{api_base}"

[models]
web_search = "search-a"

[model.search-a]
model = "search-a"
base_url = "{api_base}"
api_key = "{search_a}"
context_window = 256000
api_backend = "responses"

[model.search-b]
model = "search-b"
base_url = "{api_base}"
api_key = "search-b-key"
context_window = 256000
api_backend = "responses"
"#,
            ),
        )
        .unwrap();
    };
    write_config("search-a-key-1");

    let auth_a = tempfile::tempdir_in(process_home.as_path()).unwrap();
    let auth_b = tempfile::tempdir_in(process_home.as_path()).unwrap();
    crate::auth::store_api_key(auth_a.path(), "aux-a-key-1").unwrap();
    crate::auth::store_api_key(auth_b.path(), "aux-b-key").unwrap();
    let manager_a = std::sync::Arc::new(crate::auth::AuthManager::new(
        auth_a.path(),
        crate::auth::FuigoComConfig::default(),
    ));
    let manager_b = std::sync::Arc::new(crate::auth::AuthManager::new(
        auth_b.path(),
        crate::auth::FuigoComConfig::default(),
    ));
    manager_a.set_process_static_api_key(Some("inference-a-key".into()));
    manager_b.set_process_static_api_key(Some("inference-b-key".into()));

    let image_config = || ImageGenConfig::Enabled {
        api_key: String::new(),
        base_url: api_base.clone(),
        extra_headers: indexmap::IndexMap::new(),
        image_gen_enabled: true,
        image_edit_enabled: true,
        model_override: None,
        edit_model_override: None,
        tier_restricted: false,
    };
    let search_config = |model: &str| WebSearchConfig::Enabled {
        api_key: String::new(),
        base_url: api_base.clone(),
        model: model.into(),
        extra_headers: indexmap::IndexMap::new(),
        alpha_test_key: None,
        allowed_domains: None,
        excluded_domains: None,
    };
    let work_a = tempfile::tempdir().unwrap();
    let work_b = tempfile::tempdir().unwrap();
    let (session_a, session_b) = tokio::join!(
        t04_build_agent_from_spawn_inputs(
            work_a.path(),
            "t04-session-a",
            std::sync::Arc::new(crate::auth::manager::SharedAuthKeyProvider(
                manager_a.clone()
            )),
            image_config(),
            search_config("search-a"),
        ),
        t04_build_agent_from_spawn_inputs(
            work_b.path(),
            "t04-session-b",
            std::sync::Arc::new(crate::auth::manager::SharedAuthKeyProvider(
                manager_b.clone()
            )),
            image_config(),
            search_config("search-b"),
        ),
    );
    tokio::join!(
        t04_call_tool(&session_a, ToolKind::ImageGen),
        t04_call_tool(&session_b, ToolKind::ImageGen),
        t04_call_tool(&session_a, ToolKind::WebSearch),
        t04_call_tool(&session_b, ToolKind::WebSearch),
    );
    let mut first = Vec::new();
    for _ in 0..4 {
        let request = t04_next_request(&mut requests).await;
        first.push((request.path, request.authorization));
    }
    assert!(first.contains(&(
        "/v1/images/generations".into(),
        Some("Bearer aux-a-key-1".into())
    )));
    assert!(first.contains(&(
        "/v1/images/generations".into(),
        Some("Bearer aux-b-key".into())
    )));
    assert!(first.contains(&("/v1/responses".into(), Some("Bearer search-a-key-1".into()))));
    assert!(first.contains(&("/v1/responses".into(), Some("Bearer search-b-key".into()))));

    crate::auth::store_api_key(auth_a.path(), "aux-a-key-2").unwrap();
    write_config("search-a-key-2");
    manager_a.set_process_static_api_key(Some("inference-a-swapped-model-key".into()));
    let swapped_a = t04_build_agent_from_spawn_inputs(
        work_a.path(),
        "t04-session-a-model-swap",
        std::sync::Arc::new(crate::auth::manager::SharedAuthKeyProvider(
            manager_a.clone(),
        )),
        image_config(),
        search_config("search-a"),
    )
    .await;
    t04_call_tool(&swapped_a, ToolKind::ImageGen).await;
    t04_call_tool(&swapped_a, ToolKind::WebSearch).await;
    assert_eq!(
        t04_next_request(&mut requests)
            .await
            .authorization
            .as_deref(),
        Some("Bearer aux-a-key-2")
    );
    assert_eq!(
        t04_next_request(&mut requests)
            .await
            .authorization
            .as_deref(),
        Some("Bearer search-a-key-2")
    );

    crate::auth::clear_api_key(auth_a.path()).unwrap();
    let image_name = swapped_a
        .tool_bridge()
        .tool_for_kind(ToolKind::ImageGen)
        .await
        .unwrap();
    assert!(
        swapped_a
            .tool_bridge()
            .call(
                &image_name,
                serde_json::json!({"prompt": "revoked", "aspect_ratio": "1:1"}),
                "t04-revoked",
            )
            .await
            .is_err(),
        "revoked session A auxiliary credential must fail before dispatch"
    );
    t04_call_tool(&session_b, ToolKind::ImageGen).await;
    t04_call_tool(&session_b, ToolKind::WebSearch).await;
    let unaffected_b = t04_next_request(&mut requests).await;
    assert_eq!(unaffected_b.path, "/v1/images/generations");
    assert_eq!(
        unaffected_b.authorization.as_deref(),
        Some("Bearer aux-b-key")
    );
    let unaffected_search_b = t04_next_request(&mut requests).await;
    assert_eq!(unaffected_search_b.path, "/v1/responses");
    assert_eq!(
        unaffected_search_b.authorization.as_deref(),
        Some("Bearer search-b-key")
    );
    assert!(
        requests.try_recv().is_err(),
        "revoked A emitted an HTTP request"
    );
    }).await;
}
#[tokio::test(flavor = "current_thread")]
async fn recently_blocked_reads_only_the_requested_resident_session() {
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("blocked-session");
    let mut handle = make_test_handle("test-model", false, None);
    handle.info.id = sid.clone();
    agent.insert_resident(&sid, handle);
    let request = |session_id: &str| acp::ExtRequest::new(
        "fuigo/session/recently_blocked",
        serde_json::value::to_raw_value(&serde_json::json!({ "sessionId": session_id }))
            .unwrap().into(),
    );
    let response = acp::Agent::ext_method(&agent, request("blocked-session")).await.unwrap();
    assert!(serde_json::from_str::<Vec<String>>(response.0.get()).unwrap().is_empty());
    assert!(acp::Agent::ext_method(&agent, request("other-session")).await.is_err());
}

fn session_usage_request(session_id: &str) -> acp::ExtRequest {
    acp::ExtRequest::new(
        "fuigo/session/usage",
        serde_json::value::to_raw_value(&serde_json::json!({ "sessionId": session_id }))
            .unwrap()
            .into(),
    )
}
#[tokio::test(flavor = "current_thread")]
async fn session_usage_unknown_session_is_resource_not_found() {
    let agent = build_minimal_agent_for_tests();
    let err = crate::extensions::usage::handle(&agent, &session_usage_request("no-such-session"))
        .await
        .expect_err("unknown session");
    assert_eq!(
        err.code,
        acp::Error::resource_not_found(None::<String>).code
    );
}
#[tokio::test(flavor = "current_thread")]
async fn session_usage_dead_chat_state_actor_fails_closed() {
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("usage-dead-actor-sess");
    let mut handle = make_test_handle("test-model", false, None);
    handle.info.id = sid.clone();
    agent.insert_resident(&sid, handle);
    let err =
        crate::extensions::usage::handle(&agent, &session_usage_request("usage-dead-actor-sess"))
            .await
            .expect_err("dead chat-state actor");
    assert_eq!(err.code, acp::Error::internal_error().code);
}
/// The session responses publish the value THIS session's spawn pinned, so a client describing `/loop` fires can never contradict what the fires do.
#[tokio::test(flavor = "current_thread")]
async fn session_meta_publishes_the_sessions_pinned_scheduler_background_loops() {
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("loop-mode-sess");
    let mut handle = make_test_handle("test-model", false, None);
    handle.info.id = sid.clone();
    handle.scheduler_background_loops = false;
    agent.insert_resident(&sid, handle);
    let model_state = agent.model_state(Some(&sid));
    let mut meta = serde_json::Map::new();
    agent.insert_session_config_meta(&mut meta, &sid, "/tmp".to_string(), None, &model_state);
    assert_eq!(
        meta.get(crate::session::SCHEDULER_BACKGROUND_LOOPS_META_KEY),
        Some(&serde_json::json!(false)),
        "session meta must carry the handle's pinned value"
    );
}
/// U022's `SpawnSnapshot` half: "creating a new session returns faster; MCP tools and other startup
/// work happen in the background."
///
/// The default-model `session/new` echo must come out of the spawn snapshot and must never touch the
/// session actor, so a command channel that is OPEN but unserved — what a session whose actor is
/// still running its MCP handshakes looks like — cannot hold the reply. A custom-model switch is the
/// one path that may still round-trip, because the switch is what resolves an override after spawn.
///
/// Red on `b156799`, where the echo had only the actor round-trip. Red again on the mid-history shape
/// where the guarded arm sat BELOW the catch-all `Some(handle)` arm: the default-model case fell
/// through to the actor and the first half of this test hit its 500 ms bound instead of answering
/// immediately.
#[tokio::test(flavor = "current_thread")]
async fn default_model_session_new_echo_reads_the_spawn_snapshot_without_waiting_for_the_actor() {
    fn overrides(domain: &str) -> fuigo_sampling_types::ToolOverrides {
        fuigo_sampling_types::ToolOverrides {
            x_search: None,
            web_search: Some(fuigo_sampling_types::WebSearchOptions {
                allowed_domains: Some(vec![domain.to_owned()]),
                excluded_domains: None,
            }),
        }
    }
    let sid = acp::SessionId::new("spawn-snapshot-echo");
    let from_snapshot = overrides("from-the-spawn-snapshot.example");
    let from_actor = overrides("from-the-actor.example");
    let (cmd_tx, mut cmd_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::session::SessionCommand>();
    let mut handle = make_test_handle("test-model", false, None);
    handle.info.id = sid.clone();
    handle.cmd_tx = cmd_tx;
    handle.spawn_snapshot.applied_tool_overrides = Some(from_snapshot.clone());

    let echo = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        crate::agent::mvp_agent::session_setup::new_session_tool_overrides_echo(
            Some(&handle),
            &sid,
            true,
        ),
    )
    .await
    .expect("the default-model echo must not wait on a session actor that is still starting up");
    assert_eq!(
        echo,
        Some(from_snapshot),
        "the default-model echo is the value the spawn pinned"
    );
    assert!(
        cmd_rx.try_recv().is_err(),
        "the default-model echo must not send the actor a single command"
    );

    let call = crate::agent::mvp_agent::session_setup::new_session_tool_overrides_echo(
        Some(&handle),
        &sid,
        false,
    );
    let serve = async {
        match cmd_rx.recv().await {
            Some(crate::session::SessionCommand::GetToolOverrides { respond_to }) => {
                let _ = respond_to.send(Some(from_actor.clone()));
            }
            Some(_) => panic!("the custom-model echo must ask for the tool overrides"),
            None => panic!("the custom-model echo must ask the actor at all"),
        }
    };
    let (custom_echo, ()) = tokio::join!(call, serve);
    assert_eq!(
        custom_echo,
        Some(from_actor),
        "a custom-model switch still round-trips to the actor, exactly as upstream does"
    );
}
fn build_agent_with_auth(auth: crate::auth::FuigoAuth) -> MvpAgentHandle {
    use crate::agent::config::Config as AgentConfig;
    use crate::auth::{AuthManager, FuigoComConfig};
    let temp_dir = tempfile::tempdir().unwrap();
    let auth_manager =
        std::sync::Arc::new(AuthManager::new(temp_dir.path(), FuigoComConfig::default()));
    auth_manager.hot_swap(auth);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let gateway = GatewaySender::new(tx);
    let cfg = AgentConfig::default();
    MvpAgent::new(gateway, &cfg, auth_manager, None).expect("valid test config")
}
fn make_trace_card_eligible(agent: &MvpAgent) {
    let mut cfg = agent.cfg.borrow_mut();
    cfg.feature_values
        .insert(crate::agent::config::Feature::FeedbackTraceCard, true);
    cfg.features.telemetry = Some(crate::agent::config::TelemetryMode::Enabled);
    cfg.telemetry.trace_upload = Some(false);
}
fn personal_fuigo_oauth_auth() -> crate::auth::FuigoAuth {
    crate::auth::FuigoAuth {
        auth_mode: crate::auth::AuthMode::Oidc,
        oidc_issuer: Some(crate::auth::GROK_OAUTH2_ISSUER.to_string()),
        ..crate::auth::FuigoAuth::test_default()
    }
}
#[tokio::test]
#[serial_test::serial]
async fn feedback_trace_offer_asks_personal_oauth_accounts() {
    crate::auth::set_test_oauth2_issuer(crate::auth::GROK_OAUTH2_ISSUER);
    crate::agent::config::Config::install_test_trusted_origins();
    use fuigo_test_support::EnvGuard;
    let _e1 = EnvGuard::unset("FUIGO_TELEMETRY_ENABLED");
    let _e2 = EnvGuard::unset("FUIGO_TELEMETRY_TRACE_UPLOAD");
    let _e3 = EnvGuard::unset("FUIGO_FEEDBACK_TRACE_CARD");
    let agent = build_agent_with_auth(personal_fuigo_oauth_auth());
    make_trace_card_eligible(&agent);
    // P47: the one-shot upload carries the session token, so it needs a trace-upload URL (here the default, the
    // cli-chat-proxy base) the service-endpoint trust class admits; with none the token is dropped and there is
    // no upload path.
    agent.cfg.borrow_mut().endpoints.cli_chat_proxy_base_url = Some("https://api.fluxrouter.ai/v1".into());
    assert!(agent.feedback_trace_offer(), "every gate is open");
    assert!(
        agent
            .one_shot_feedback_gcs_config("sid".into())
            .await
            .is_some(),
        "the consented upload path must be open too"
    );
}
#[tokio::test]
#[serial_test::serial]
async fn feedback_trace_offer_suppressed_for_team_accounts_even_admins() {
    use fuigo_test_support::EnvGuard;
    let _e1 = EnvGuard::unset("FUIGO_TELEMETRY_ENABLED");
    let _e2 = EnvGuard::unset("FUIGO_TELEMETRY_TRACE_UPLOAD");
    let _e3 = EnvGuard::unset("FUIGO_FEEDBACK_TRACE_CARD");
    for role in ["Admin", "Member"] {
        let agent = build_agent_with_auth(crate::auth::FuigoAuth {
            team_name: Some("acme".into()),
            team_role: Some(role.into()),
            ..personal_fuigo_oauth_auth()
        });
        make_trace_card_eligible(&agent);
        assert!(
            !agent.feedback_trace_offer(),
            "team {role} must not be offered the individual trace card"
        );
        assert!(
            agent
                .one_shot_feedback_gcs_config("sid".into())
                .await
                .is_none(),
            "team {role} must not have a one-shot upload path"
        );
    }
}
#[tokio::test]
#[serial_test::serial]
async fn feedback_trace_offer_suppressed_for_managed_deployments() {
    use fuigo_test_support::EnvGuard;
    let _e1 = EnvGuard::unset("FUIGO_TELEMETRY_ENABLED");
    let _e2 = EnvGuard::unset("FUIGO_TELEMETRY_TRACE_UPLOAD");
    let _e3 = EnvGuard::unset("FUIGO_FEEDBACK_TRACE_CARD");
    let agent = build_agent_with_auth(personal_fuigo_oauth_auth());
    make_trace_card_eligible(&agent);
    agent.cfg.borrow_mut().endpoints.deployment_key = Some("dk-test".into());
    assert!(
        !agent.feedback_trace_offer(),
        "a deployment key must suppress the card even with personal OAuth"
    );
    assert!(
        agent
            .one_shot_feedback_gcs_config("sid".into())
            .await
            .is_none(),
        "a deployment key must close the one-shot upload path"
    );
}
/// Regression: boot-time plugin discovery is deferred past ACP `initialize`, so the shared plugin registry starts empty.
/// `resolve_mcp_servers` reads that snapshot to merge plugin-contributed MCP servers into a new session.
/// Without lazy population the servers silently vanished until an explicit `/plugins reload`.
/// `ensure_plugin_registry` must build the snapshot on first use.
#[tokio::test]
#[serial_test::serial]
async fn ensure_plugin_registry_lazily_populates_snapshot() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use crate::agent::config::Config as AgentConfig;
    use crate::auth::{AuthManager, FuigoComConfig};
    use fuigo_test_support::EnvGuard;
    let fuigo_home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set("FUIGO_HOME", fuigo_home.path());
    let plugin_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        plugin_dir.path().join("plugin.json"),
        r#"{"name": "regr-lazy-mcp-plugin"}"#,
    )
    .unwrap();
    std::fs::write(
        plugin_dir.path().join(".mcp.json"),
        r#"{"mcpServers":{"regr-srv":{"command":"echo","args":["hi"]}}}"#,
    )
    .unwrap();
    let auth_home = tempfile::tempdir().unwrap();
    let auth_manager = std::sync::Arc::new(AuthManager::new(
        auth_home.path(),
        FuigoComConfig::default(),
    ));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let gateway = GatewaySender::new(tx);
    let mut cfg = AgentConfig::default();
    cfg.plugins.cli_plugin_dirs = vec![plugin_dir.path().to_path_buf()];
    let agent = MvpAgent::new(gateway, &cfg, auth_manager, None).expect("valid test config");
    assert!(
        agent.plugin_registry_handle.snapshot().is_none(),
        "snapshot must start empty (boot discovery deferred past initialize)"
    );
    agent.ensure_plugin_registry();
    let snapshot = agent
        .plugin_registry_handle
        .snapshot()
        .expect("snapshot must be populated on first use");
    assert!(
        snapshot.get("regr-lazy-mcp-plugin").is_some(),
        "lazy discovery must surface the plugin so its MCP server merges into the session"
    );
    agent.ensure_plugin_registry();
    assert!(
        agent
            .plugin_registry_handle
            .snapshot()
            .is_some_and(|s| s.get("regr-lazy-mcp-plugin").is_some()),
        "repeat call must keep the populated snapshot"
    );
}
mod list_running_heal_tests;
mod cold_load_deferred_marker_tests;
mod foreign_cold_load_tests;
mod snap14_mode_restore_tests;
mod sweep_mark_load_tests;
mod deferred_reminder_order_tests;
mod deferred_marker_delivery_tests;
mod p81_relay_bridge_tests;
mod p125_relay_sync_tests;
mod p82_relay_credentials_bridge_tests;
mod p83_teardown_tests;
mod p84_relocation_tests;
mod p133_config_notice_tests;
mod p136_forwarded_mcp_tests;
mod p141_single_merge_tests;
mod p425_reload_tests;
#[cfg(unix)]
mod r440_trust_tests;
#[cfg(unix)]
mod process_scope_reclaim;
mod p189_park_round3_tests;
mod p189_a2_tests;
mod p13_peer_acp_tests;
mod session_rename_tests;
mod session_resume_close_tests;
mod p30_leader_tests;
mod u35_modes_tests;
mod key_replace_open_sessions_tests;
mod btw_notice_tests;
mod u36_browser_mode_acp_tests;
pub(crate) mod u36_launch_policy_tests;
mod p30_direct_lock_tests;
mod f5t_load_delete_tests;
mod subagent_spawn_context_tests;
mod u39_plugin_registry_tests;
mod u39_scheduler_spawn_tests;
/// With no load in flight and no session the wait returns immediately (the caller then surfaces "unknown session id" exactly as before).
#[tokio::test]
async fn wait_for_in_flight_load_returns_immediately_when_idle() {
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("sess-none");
    tokio::time::timeout(
        std::time::Duration::from_millis(200),
        agent.wait_for_in_flight_session_load(&sid),
    )
    .await
    .expect("wait must not block when no load is in flight");
}
/// A waiter racing an in-flight `session/load` blocks until the load finishes and then observes the registered session.
/// This is the agent-side guarantee that closes the post-leader-crash "unknown session id" race.
/// The reconnect replay's `session/load` and the client's next `session/prompt` can arrive back-to-back.
#[tokio::test]
async fn wait_for_in_flight_load_blocks_until_load_completes() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let agent = std::rc::Rc::new(build_minimal_agent_for_tests());
            let sid = acp::SessionId::new("sess-loading");
            let guard = agent.begin_session_load(&sid);
            let waiter_agent = agent.clone();
            let waiter_sid = sid.clone();
            let waiter = tokio::task::spawn_local(async move {
                waiter_agent
                    .wait_for_in_flight_session_load(&waiter_sid)
                    .await;
                waiter_agent.is_resident(&waiter_sid)
            });
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert!(!waiter.is_finished(), "waiter must block while loading");
            let handle = make_test_handle("test-model", false, None);
            agent.insert_resident(&sid, handle);
            drop(guard);
            let found_session = tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
                .await
                .expect("waiter must wake when the load guard drops")
                .expect("waiter task must not panic");
            assert!(
                found_session,
                "after the wait, the session must be visible to the racing request"
            );
        })
        .await;
}
/// A failed load (guard dropped WITHOUT registering the session) also wakes waiters.
/// They re-check, find nothing, and the caller surfaces the regular "unknown session id" error rather than hanging.
#[tokio::test]
async fn wait_for_in_flight_load_wakes_on_failed_load() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let agent = std::rc::Rc::new(build_minimal_agent_for_tests());
            let sid = acp::SessionId::new("sess-load-fails");
            let guard = agent.begin_session_load(&sid);
            let waiter_agent = agent.clone();
            let waiter_sid = sid.clone();
            let waiter = tokio::task::spawn_local(async move {
                waiter_agent
                    .wait_for_in_flight_session_load(&waiter_sid)
                    .await;
                waiter_agent.is_resident(&waiter_sid)
            });
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            drop(guard);
            let found_session = tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
                .await
                .expect("waiter must wake when the failed load's guard drops")
                .expect("waiter task must not panic");
            assert!(!found_session, "failed load leaves no session behind");
        })
        .await;
}
/// Two concurrent loads of the same session: the first guard's drop must not remove the second load's marker.
/// Waiters keep waiting on the newer in-flight load.
#[tokio::test]
async fn concurrent_load_guards_do_not_clobber_each_other() {
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("sess-concurrent");
    let guard_one = agent.begin_session_load(&sid);
    let guard_two = agent.begin_session_load(&sid);
    drop(guard_one);
    assert!(
        agent.session_registry.is_attaching(&sid),
        "second load's marker must survive the first guard's drop"
    );
    drop(guard_two);
    assert!(
        agent.session_registry.attaching_count() == 0,
        "all markers removed once every load finished"
    );
}
/// `resident_activity` returns `NeedsInput` whenever the session's pending-interaction map is non-empty.
/// That wins even over a running turn (a session blocked on a permission mid-turn "needs input").
/// Clearing the map falls back to Working / Idle.
#[tokio::test]
async fn resident_activity_reports_needs_input_when_pending() {
    use crate::agent::roster::RosterActivity;
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("sess-pending");
    let handle = make_test_handle("grok-3", false, None);
    let pending = handle.pending_interactions.clone();
    let prompt_id = handle.current_prompt_id.clone();
    agent.insert_resident(&sid, handle);
    assert_eq!(agent.resident_activity(&sid), RosterActivity::Idle);
    *prompt_id.lock().unwrap() = Some("turn-1".to_string());
    assert_eq!(agent.resident_activity(&sid), RosterActivity::Working);
    pending.lock().unwrap().insert(
        "call-1".to_string(),
        (
            crate::session::pending_interaction::PendingKind::Permission,
            None,
        ),
    );
    assert_eq!(agent.resident_activity(&sid), RosterActivity::NeedsInput);
    let entry = agent.resident_roster_entry(&sid).expect("resident entry");
    assert_eq!(entry.activity, RosterActivity::NeedsInput);
    pending.lock().unwrap().clear();
    assert_eq!(agent.resident_activity(&sid), RosterActivity::Working);
}
/// Drain the agent gateway, returning the first `fuigo/sessions/changed` payload that carries an upserted entry.
/// Unrelated notifications parse into an empty `RosterChanged` and are ignored.
fn drain_roster_changed(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
) -> Option<crate::agent::roster::RosterChanged> {
    let mut found = None;
    while let Ok(msg) = rx.try_recv() {
        if let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = msg {
            if found.is_none()
                && let Ok(changed) = serde_json::from_str::<crate::agent::roster::RosterChanged>(
                    args.request.params.get(),
                )
                && !changed.upserted.is_empty()
            {
                found = Some(changed);
            }
            let _ = args.response_tx.send(Ok(()));
        }
    }
    found
}
/// A turn-boundary activity delta (`push_roster_activity_delta`) broadcasts an `fuigo/sessions/changed` upsert carrying the *overridden* activity.
/// Every attached dashboard then reflects Working/Idle immediately instead of waiting out the roster poll's up-to-1s lag (turn-start/turn-end).
/// The override matters because at turn-start the actor has not yet published `current_prompt_id`.
/// A natural `resident_activity` read would emit `Idle` for a session that is in fact starting a turn.
#[tokio::test]
async fn headless_residents_are_excluded_from_snapshots_and_deltas() {
    use crate::agent::config::Config as AgentConfig;
    use crate::agent::roster::RosterActivity;
    use crate::auth::{AuthManager, FuigoComConfig};
    let temp_dir = tempfile::tempdir().unwrap();
    let auth_manager =
        std::sync::Arc::new(AuthManager::new(temp_dir.path(), FuigoComConfig::default()));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let gateway = GatewaySender::new(tx);
    let agent = MvpAgent::new(gateway, &AgentConfig::default(), auth_manager, None)
        .expect("valid test config");
    let sid = acp::SessionId::new("sess-headless");
    agent.insert_resident(&sid, make_test_handle("grok-3", false, None));
    agent.session_registry.mark_headless(&sid);
    assert!(agent.resident_roster_entry(&sid).is_none());
    assert!(agent.resident_roster_entries().is_empty());
    agent.push_roster_delta_upserted(&sid);
    agent.push_roster_activity_delta(&sid, RosterActivity::Working);
    assert!(drain_roster_changed(&mut rx).is_none());
}
#[tokio::test]
async fn push_roster_activity_delta_broadcasts_overridden_activity() {
    use crate::agent::config::Config as AgentConfig;
    use crate::agent::roster::RosterActivity;
    use crate::auth::{AuthManager, FuigoComConfig};
    let temp_dir = tempfile::tempdir().unwrap();
    let auth_manager =
        std::sync::Arc::new(AuthManager::new(temp_dir.path(), FuigoComConfig::default()));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let gateway = GatewaySender::new(tx);
    let cfg = AgentConfig::default();
    let agent = MvpAgent::new(gateway, &cfg, auth_manager, None).expect("valid test config");
    let sid = acp::SessionId::new("sess-activity");
    agent.insert_resident(&sid, make_test_handle("grok-3", false, None));
    agent.push_roster_activity_delta(&sid, RosterActivity::Working);
    let changed = drain_roster_changed(&mut rx).expect("turn-start delta emitted");
    assert_eq!(changed.upserted.len(), 1);
    assert_eq!(changed.upserted[0].session_id, sid.0.to_string());
    assert!(changed.upserted[0].resident);
    assert_eq!(
        changed.upserted[0].activity,
        RosterActivity::Working,
        "forced activity must override the Idle that resident_activity would read"
    );
    assert!(changed.removed.is_empty());
    agent.push_roster_activity_delta(&sid, RosterActivity::Idle);
    let changed = drain_roster_changed(&mut rx).expect("turn-end delta emitted");
    assert_eq!(changed.upserted[0].activity, RosterActivity::Idle);
}
#[expect(
    dead_code,
    reason = "unused in production; remove expect when wired or delete the item"
)]
fn parse_ext_body(resp: &acp::ExtResponse) -> serde_json::Value {
    let outer: serde_json::Value =
        serde_json::from_str(resp.0.get()).expect("ExtResponse must be valid JSON");
    outer
        .get("result")
        .cloned()
        .unwrap_or_else(|| panic!("ExtResponse has no 'result' key; full JSON: {outer}"))
}
/// Replicate the lookup logic of code_nav_eligibility_for_request so we can test it with a plain sessions HashMap.
fn check_nav_eligibility_from_sessions(
    sessions: &HashMap<acp::SessionId, crate::session::SessionHandle>,
    session_id: Option<&acp::SessionId>,
) -> Result<(), CodeNavEligibility> {
    let session_id = match session_id {
        Some(sid) => sid,
        None => return Err(CodeNavEligibility::SessionRequired),
    };
    let Some(handle) = sessions.get(session_id) else {
        return Err(CodeNavEligibility::SessionRequired);
    };
    let ct = crate::http::client_type_from_origin(handle.origin_client.as_ref());
    if !matches!(ct, ClientType::FuigoWeb) {
        return Err(CodeNavEligibility::ClientNotWeb);
    }
    if !handle.code_nav_enabled {
        return Err(CodeNavEligibility::CapabilityNotAdvertised);
    }
    Ok(())
}
/// This is the "happy path" that allows lazy index startup on the first code-nav request.
#[tokio::test]
async fn test_web_session_with_capability_is_eligible() {
    let sid = acp::SessionId::new("sess-web");
    let mut handle = make_test_handle("model", false, Some("fuigo-web"));
    handle.code_nav_enabled = true;
    let sessions = [(sid.clone(), handle)].into();
    assert!(
        check_nav_eligibility_from_sessions(&sessions, Some(&sid)).is_ok(),
        "web session with code-nav capability must be eligible"
    );
}
/// TUI session is rejected at gate 1 (client type) regardless of capability.
#[tokio::test]
async fn test_tui_session_is_rejected() {
    let sid = acp::SessionId::new("sess-tui");
    let mut handle = make_test_handle("model", false, Some("fuigo-tui"));
    handle.code_nav_enabled = true;
    let sessions = [(sid.clone(), handle)].into();
    assert_eq!(
        check_nav_eligibility_from_sessions(&sessions, Some(&sid)),
        Err(CodeNavEligibility::ClientNotWeb),
        "TUI client must be rejected at gate 1 (client type)"
    );
}
/// Web session without capability is rejected at gate 2.
#[tokio::test]
async fn test_web_session_without_capability_is_rejected() {
    let sid = acp::SessionId::new("sess-web-no-cap");
    let mut handle = make_test_handle("model", false, Some("fuigo-web"));
    handle.code_nav_enabled = false;
    let sessions = [(sid.clone(), handle)].into();
    assert_eq!(
        check_nav_eligibility_from_sessions(&sessions, Some(&sid)),
        Err(CodeNavEligibility::CapabilityNotAdvertised),
        "web client without capability must be rejected at gate 2"
    );
}
/// Leader-mode isolation: two sessions with different code-nav state return independent results.
#[tokio::test]
async fn test_leader_mode_two_sessions_stay_isolated() {
    let web_sid = acp::SessionId::new("web");
    let tui_sid = acp::SessionId::new("tui");
    let mut web_handle = make_test_handle("model", false, Some("fuigo-web"));
    web_handle.code_nav_enabled = true;
    let mut tui_handle = make_test_handle("model", false, Some("fuigo-tui"));
    tui_handle.code_nav_enabled = false;
    let sessions = [(web_sid.clone(), web_handle), (tui_sid.clone(), tui_handle)].into();
    assert!(
        check_nav_eligibility_from_sessions(&sessions, Some(&web_sid)).is_ok(),
        "web session must be eligible"
    );
    assert_eq!(
        check_nav_eligibility_from_sessions(&sessions, Some(&tui_sid)),
        Err(CodeNavEligibility::ClientNotWeb),
        "tui session must remain ineligible even when web session is eligible"
    );
}
/// This is the stale/evicted session path: a session ID that no longer exists in the sessions map gets SessionRequired.
/// It must not inherit the last-initialized client's eligibility.
#[tokio::test]
async fn test_unknown_session_id_returns_session_required() {
    let known_sid = acp::SessionId::new("known");
    let mut known_handle = make_test_handle("model", false, Some("fuigo-web"));
    known_handle.code_nav_enabled = true;
    let sessions = [(known_sid.clone(), known_handle)].into();
    let stale_sid = acp::SessionId::new("stale-or-evicted");
    assert_eq!(
        check_nav_eligibility_from_sessions(&sessions, Some(&stale_sid)),
        Err(CodeNavEligibility::SessionRequired),
        "stale/evicted sessionId must not fall back to global state"
    );
    assert!(check_nav_eligibility_from_sessions(&sessions, Some(&known_sid)).is_ok());
}
mod parse_json_object_env_tests {
    use super::parse_json_object_env;
    unsafe fn set(k: &str, v: &str) {
        unsafe { std::env::set_var(k, v) };
    }
    unsafe fn unset(k: &str) {
        unsafe { std::env::remove_var(k) };
    }
    #[test]
    #[serial_test::serial]
    fn valid_json_object_returns_some() {
        unsafe { set("TEST_JSON_OBJ", r#"{"team":"platform","org":"acme"}"#) };
        let result = parse_json_object_env("TEST_JSON_OBJ");
        unsafe { unset("TEST_JSON_OBJ") };
        let val = result.expect("should parse valid JSON object");
        assert_eq!(val["team"], "platform");
        assert_eq!(val["org"], "acme");
    }
    #[test]
    #[serial_test::serial]
    fn non_object_json_returns_none() {
        unsafe { set("TEST_JSON_ARR", r#"["not","an","object"]"#) };
        let result = parse_json_object_env("TEST_JSON_ARR");
        unsafe { unset("TEST_JSON_ARR") };
        assert!(result.is_none());
    }
    #[test]
    #[serial_test::serial]
    fn invalid_json_returns_none() {
        unsafe { set("TEST_JSON_BAD", "not json at all") };
        let result = parse_json_object_env("TEST_JSON_BAD");
        unsafe { unset("TEST_JSON_BAD") };
        assert!(result.is_none());
    }
    #[test]
    #[serial_test::serial]
    fn unset_var_returns_none() {
        unsafe { unset("TEST_JSON_UNSET") };
        assert!(parse_json_object_env("TEST_JSON_UNSET").is_none());
    }
}
#[test]
fn find_model_by_id_prefers_key_then_falls_back_to_slug() {
    let entry = |model: &str| ModelEntry {
        info: config::ModelInfo {
            upstream_model: None,
            upstream_provider: None,
            user_selectable: true,
            id: None,
            variants: Vec::new(),
            model_family: None,
            model: model.to_string(),
            base_url: String::new(),
            name: None,
            description: None,
            max_completion_tokens: None,
            temperature: None,
            top_p: None,
            api_backend: crate::sampling::ApiBackend::default(),
            auth_scheme: Default::default(),
            extra_headers: IndexMap::new(),
            query_params: IndexMap::new(),
            env_http_headers: IndexMap::new(),
            context_window: std::num::NonZeroU64::new(200_000).unwrap(),
            max_request_bytes: None,
            context_windows: Vec::new(),
            notice: None,
            auto_compact_threshold_percent: None,
            system_prompt_label: None,
            use_concise: false,
            agent_type: config::default_agent_type(),
            agent_type_inferred: false,
            inference_idle_timeout_secs: None,
            max_retries: None,
            subagent_rate_limit_max_attempts: None,
            hidden: false,
            supported_in_api: true,
            reasoning_effort: None,
            supports_reasoning_effort: false,
            reasoning_efforts: Vec::new(),
            supports_backend_search: false,
            programmatic_tool_calling: false,
            compactions_remaining: None,
            compaction_at_tokens: None,
            show_model_fingerprint: false,
            price: None,
            stream_tool_calls: None,
            laziness_detector: crate::agent::config::LazinessDetectorPerModelConfig::default(),
            window_unknown: false,
            window_user: false,
            rate_limit_retry_threshold: None,
            reasoning_summary: None,
        },
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    };
    let mut models = indexmap::IndexMap::new();
    models.insert("a".to_string(), entry("target"));
    models.insert("target".to_string(), entry("other"));
    assert_eq!(
        config::find_model_by_id(&models, "target").unwrap().model,
        "other",
        "key match should win over slug scan"
    );
    assert_eq!(
        config::find_model_by_id(&models, "a").unwrap().model,
        "target",
        "exact key match for 'a'"
    );
}
fn write_updates(dir: &std::path::Path, lines: &[&str]) -> PathBuf {
    let path = dir.join("updates.jsonl");
    std::fs::write(&path, lines.join("\n")).unwrap();
    path
}
fn bg_line(task_id: &str) -> String {
    format!(
        r#"{{"timestamp":1,"method":"_fuigo/session/update","params":{{"sessionId":"s","update":{{"sessionUpdate":"task_backgrounded","task_id":"{task_id}","command":"sleep 99","cwd":"/tmp"}}}}}}"#
    )
}
fn completed_line(task_id: &str) -> String {
    format!(
        r#"{{"timestamp":2,"method":"_fuigo/session/update","params":{{"sessionId":"s","update":{{"sessionUpdate":"task_completed","task_snapshot":{{"task_id":"{task_id}","completed":true}}}}}}}}"#
    )
}
fn orphaned_ids(tasks: &[OrphanedTask]) -> std::collections::HashSet<&str> {
    tasks.iter().map(|t| t.task_id.as_str()).collect()
}
#[test]
fn orphaned_tasks_returns_empty_for_no_file() {
    let result = MvpAgent::find_orphaned_background_tasks(&None);
    assert!(result.is_empty());
}
#[test]
fn orphaned_tasks_returns_empty_for_missing_file() {
    let path = PathBuf::from("/nonexistent/updates.jsonl");
    let result = MvpAgent::find_orphaned_background_tasks(&Some(path));
    assert!(result.is_empty());
}
#[test]
fn orphaned_tasks_returns_empty_when_all_completed() {
    let tmp = tempfile::tempdir().unwrap();
    let bg = bg_line("t1");
    let done = completed_line("t1");
    let path = write_updates(tmp.path(), &[&bg, &done]);
    let result = MvpAgent::find_orphaned_background_tasks(&Some(path));
    assert!(result.is_empty());
}
#[test]
fn orphaned_tasks_returns_uncompleted() {
    let tmp = tempfile::tempdir().unwrap();
    let bg1 = bg_line("t1");
    let bg2 = bg_line("t2");
    let done1 = completed_line("t1");
    let path = write_updates(tmp.path(), &[&bg1, &bg2, &done1]);
    let result = MvpAgent::find_orphaned_background_tasks(&Some(path));
    let ids = orphaned_ids(&result);
    assert_eq!(ids.len(), 1);
    assert!(ids.contains("t2"));
}
#[test]
fn orphaned_tasks_returns_multiple_uncompleted() {
    let tmp = tempfile::tempdir().unwrap();
    let bg1 = bg_line("t1");
    let bg2 = bg_line("t2");
    let bg3 = bg_line("t3");
    let done2 = completed_line("t2");
    let path = write_updates(tmp.path(), &[&bg1, &bg2, &bg3, &done2]);
    let result = MvpAgent::find_orphaned_background_tasks(&Some(path));
    let ids = orphaned_ids(&result);
    assert_eq!(ids.len(), 2);
    assert!(ids.contains("t1"));
    assert!(ids.contains("t3"));
}
#[test]
fn orphaned_tasks_captures_command_and_cwd() {
    let tmp = tempfile::tempdir().unwrap();
    let bg = bg_line("t1");
    let path = write_updates(tmp.path(), &[&bg]);
    let result = MvpAgent::find_orphaned_background_tasks(&Some(path));
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].command, "sleep 99");
    assert_eq!(result[0].cwd, "/tmp");
}
#[test]
fn orphaned_tasks_skips_malformed_lines() {
    let tmp = tempfile::tempdir().unwrap();
    let bg = bg_line("t1");
    let path = write_updates(tmp.path(), &["not json", &bg, "{}"]);
    let result = MvpAgent::find_orphaned_background_tasks(&Some(path));
    assert_eq!(result.len(), 1);
}
#[test]
fn orphaned_tasks_ignores_unrelated_updates() {
    let tmp = tempfile::tempdir().unwrap();
    let bg = bg_line("t1");
    let unrelated = r#"{"timestamp":1,"method":"_fuigo/session/update","params":{"sessionId":"s","update":{"sessionUpdate":"auto_compact_started","percentage":80}}}"#;
    let path = write_updates(tmp.path(), &[&bg, unrelated]);
    let result = MvpAgent::find_orphaned_background_tasks(&Some(path));
    assert_eq!(result.len(), 1);
}
#[test]
fn orphaned_tasks_filters_rewind_dead_branches() {
    let tmp = tempfile::tempdir().unwrap();
    let user_msg = r#"{"timestamp":0,"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"hello"}}}}"#;
    let bg_before_rewind = bg_line("t-dead");
    let rewind = r#"{"timestamp":3,"method":"_fuigo/session/update","params":{"sessionId":"s","update":{"sessionUpdate":"rewind_marker","target_prompt_index":0,"created_at":"2025-01-01T00:00:00Z"}}}"#;
    let user_msg2 = r#"{"timestamp":4,"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"retry"}}}}"#;
    let bg_after_rewind = bg_line("t-alive");
    let path = write_updates(
        tmp.path(),
        &[
            user_msg,
            &bg_before_rewind,
            rewind,
            user_msg2,
            &bg_after_rewind,
        ],
    );
    let result = MvpAgent::find_orphaned_background_tasks(&Some(path));
    let ids = orphaned_ids(&result);
    assert!(
        ids.contains("t-alive"),
        "task after rewind should be present"
    );
    assert!(
        !ids.contains("t-dead"),
        "task in dead branch should be filtered"
    );
}
#[test]
fn allow_access_from_remote_settings() {
    let json = serde_json::json!({ "allow_access": true });
    let rs: crate::util::config::RemoteSettings = serde_json::from_value(json).unwrap();
    assert_eq!(rs.allow_access, Some(true));
    let json = serde_json::json!({ "allow_access": false });
    let rs: crate::util::config::RemoteSettings = serde_json::from_value(json).unwrap();
    assert_eq!(rs.allow_access, Some(false));
    let json = serde_json::json!({});
    let rs: crate::util::config::RemoteSettings = serde_json::from_value(json).unwrap();
    assert_eq!(rs.allow_access, None);
}
#[test]
fn on_demand_enabled_from_remote_settings() {
    let json = serde_json::json!({ "on_demand_enabled": false });
    let rs: crate::util::config::RemoteSettings = serde_json::from_value(json).unwrap();
    assert_eq!(rs.on_demand_enabled, Some(false));
    let json = serde_json::json!({});
    let rs: crate::util::config::RemoteSettings = serde_json::from_value(json).unwrap();
    assert_eq!(rs.on_demand_enabled, None);
}
/// Regression for a 401 sequence seen in production.
/// After a long idle window, the auth manager may have no live token by the time `session/new` runs.
/// For session-based auth methods we MUST still report `SessionToken` so chat_state credentials retain the session-token shape.
/// `try_refresh_session_token` then runs on the next prompt instead of early-returning.
#[tokio::test(flavor = "current_thread")]
async fn auth_type_session_based_no_current_returns_session_token() {
    for method_id in [
        crate::agent::auth_method::CACHED_TOKEN_AUTH_METHOD_ID,
        crate::agent::auth_method::FUIGO_COM_METHOD_ID,
        crate::agent::auth_method::OIDC_METHOD_ID,
    ] {
        let agent = build_minimal_agent_for_tests();
        agent.set_auth_method(acp::AuthMethodId::new(method_id));
        assert!(
            agent.auth_manager.current().is_none(),
            "{method_id}: precondition: AuthManager has no current token",
        );
        assert_eq!(
            agent.auth_type(),
            fuigo_chat_state::AuthType::SessionToken,
            "{method_id}: session-based auth must report SessionToken even \
                 without a live token -- otherwise chat_state gets locked into \
                 auth_type = ApiKey and try_refresh_session_token will skip \
                 every subsequent refresh attempt.",
        );
    }
}
/// BYOK guard. Users with `fuigo.api_key` must continue to report `ApiKey` regardless of live-token state.
/// BYOK sessions have nothing to refresh.
/// Reporting `SessionToken` would route through cli-chat-proxy paths (image_gen / video_gen base_url) that don't apply to BYOK keys.
#[tokio::test(flavor = "current_thread")]
async fn auth_type_fuigo_api_key_no_current_returns_api_key() {
    let agent = build_minimal_agent_for_tests();
    agent.set_auth_method(acp::AuthMethodId::new(
        crate::agent::auth_method::FUIGO_API_KEY_METHOD_ID,
    ));
    assert!(agent.auth_manager.current().is_none());
    assert_eq!(
        agent.auth_type(),
        fuigo_chat_state::AuthType::ApiKey,
        "fuigo.api_key auth must report ApiKey -- BYOK has no session-token \
             behavior to fall back to."
    );
}
/// Positive baseline: when both signals agree (session-based method AND a live in-memory token), `SessionToken` is returned.
/// This is the common case during a healthy session.
#[tokio::test(flavor = "current_thread")]
async fn auth_type_session_based_with_current_returns_session_token() {
    use crate::auth::FuigoAuth;
    let agent = build_minimal_agent_for_tests();
    agent.set_auth_method(acp::AuthMethodId::new(
        crate::agent::auth_method::OIDC_METHOD_ID,
    ));
    agent.auth_manager.hot_swap(FuigoAuth::test_default());
    assert!(agent.auth_manager.current().is_some());
    assert_eq!(agent.auth_type(), fuigo_chat_state::AuthType::SessionToken,);
}
/// Defensive case: no `auth_method_id` selected yet (pre-`authenticate` state) and no live credential.
/// We default to `ApiKey`.
/// Callers key off this value (e.g. `resolve_chat_state_auth_type` for chat routing).
/// Any other default would route session-token-shaped traffic through cli-chat-proxy before a method has been chosen.
#[tokio::test(flavor = "current_thread")]
async fn auth_type_no_method_id_no_current_returns_api_key() {
    let agent = build_minimal_agent_for_tests();
    assert!(agent.auth_method_id.load().is_none());
    assert!(agent.auth_manager.current().is_none());
    assert_eq!(agent.auth_type(), fuigo_chat_state::AuthType::ApiKey,);
}
/// Live credential present but `auth_method_id` is still `None`.
/// The in-memory bearer takes precedence: this is the order observed during `initialize()` silent refresh.
/// A token is hot-swapped in before `authenticate()` writes the method id.
/// Reporting `SessionToken` here matches pre-fix behavior and keeps logging stable.
#[tokio::test(flavor = "current_thread")]
async fn auth_type_no_method_id_with_current_returns_session_token() {
    use crate::auth::FuigoAuth;
    let agent = build_minimal_agent_for_tests();
    agent.auth_manager.hot_swap(FuigoAuth::test_default());
    assert!(agent.auth_method_id.load().is_none());
    assert!(agent.auth_manager.current().is_some());
    assert_eq!(agent.auth_type(), fuigo_chat_state::AuthType::SessionToken,);
}
/// Minimal agent whose `fuigo_com_config` engages the api-key kill switch (`disable_api_key_auth = true`), mirroring a forced-IdP deployment.
fn build_agent_with_api_key_auth_disabled() -> MvpAgentHandle {
    use crate::agent::config::Config as AgentConfig;
    use crate::auth::{AuthManager, FuigoComConfig};
    let temp_dir = tempfile::tempdir().unwrap();
    let auth_manager =
        std::sync::Arc::new(AuthManager::new(temp_dir.path(), FuigoComConfig::default()));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let gateway = GatewaySender::new(tx);
    let mut cfg = AgentConfig::default();
    cfg.fuigo_com_config.disable_api_key_auth = Some(true);
    MvpAgent::new(gateway, &cfg, auth_manager, None).expect("valid test config")
}
/// Deployment-key / managed-config user: `FUIGO_API_KEY` resolves and the kill switch is off.
/// A dead `cached_token` MUST then fall through to `fuigo.api_key` (no browser).
/// This is the exact regression the fallthrough fixes.
#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn cached_token_fallthrough_prefers_api_key_for_deployment_key() {
    use crate::agent::auth_method::{FUIGO_API_KEY_ENV_VAR, FUIGO_API_KEY_METHOD_ID};
    use fuigo_test_support::EnvGuard;
    let _lockdown = EnvGuard::unset("FUIGO_DISABLE_API_KEY_AUTH");
    let _key = EnvGuard::set(FUIGO_API_KEY_ENV_VAR, "test-deployment-key");
    let agent = build_minimal_agent_for_tests();
    assert_eq!(
        agent
            .cached_token_fallthrough_method_id()
            .as_ref()
            .map(|id| id.0.as_ref()),
        Some(FUIGO_API_KEY_METHOD_ID),
        "deployment-key user (FUIGO_API_KEY set, no kill switch) must fall \
         through to fuigo.api_key on a dead cached_token -- not interactive login",
    );
}
/// Forced-IdP deployment: even with `FUIGO_API_KEY` present, the admin kill switch keeps the fallthrough on interactive `grok.com`.
/// Api-key auth is neither advertised nor an eligible fallthrough.
#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn cached_token_fallthrough_respects_kill_switch() {
    use crate::agent::auth_method::{FUIGO_API_KEY_ENV_VAR, FUIGO_COM_METHOD_ID};
    use fuigo_test_support::EnvGuard;
    let _lockdown = EnvGuard::unset("FUIGO_DISABLE_API_KEY_AUTH");
    let _key = EnvGuard::set(FUIGO_API_KEY_ENV_VAR, "test-deployment-key");
    let agent = build_agent_with_api_key_auth_disabled();
    assert_eq!(
        agent
            .cached_token_fallthrough_method_id()
            .as_ref()
            .map(|id| id.0.as_ref()),
        Some(FUIGO_COM_METHOD_ID),
        "disable_api_key_auth must keep the cached_token fallthrough on \
         interactive grok.com so FUIGO_API_KEY can't bypass forced IdP login",
    );
}
/// No advertiseable credentials at all (no env key, no kill switch): the user genuinely needs to log in.
/// The fallthrough is interactive `grok.com`.
#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn cached_token_fallthrough_falls_to_fuigo_com_without_credentials() {
    use crate::agent::auth_method::{
        FUIGO_API_KEY_ENV_VAR, FUIGO_COM_METHOD_ID, LEGACY_FUIGO_API_KEY_ENV_VAR,
    };
    use fuigo_test_support::EnvGuard;
    let _lockdown = EnvGuard::unset("FUIGO_DISABLE_API_KEY_AUTH");
    let _new = EnvGuard::unset(FUIGO_API_KEY_ENV_VAR);
    let _legacy = EnvGuard::unset(LEGACY_FUIGO_API_KEY_ENV_VAR);
    let agent = build_minimal_agent_for_tests();
    assert_eq!(
        agent
            .cached_token_fallthrough_method_id()
            .as_ref()
            .map(|id| id.0.as_ref()),
        Some(FUIGO_COM_METHOD_ID),
        "no API-key creds and no kill switch -> interactive grok.com login",
    );
}
/// Verifies the 4-state matrix of `(disable_zdr_incompatible_tools, zdr_video_output_s3)`:
///
/// | ZDR flag | S3 config | Result                                      |
/// |----------|-----------|---------------------------------------------|
/// | false    | None      | Enabled, no S3 (normal non-ZDR mode)        |
/// | true     | None      | Disabled (ZDR with no escape hatch)         |
/// | false    | Some      | Enabled, S3 **not** threaded (non-ZDR)      |
/// | true     | Some      | Enabled, S3 threaded (ZDR with upload path) |
#[tokio::test(flavor = "current_thread")]
async fn prepare_video_gen_config_disabled_when_zdr_flag_set() {
    use fuigo_tools::implementations::fuigo_build::video_gen::{
        S3AccessCredentials, VideoGenConfig, ZdrVideoOutputS3Config,
    };
    fn zdr_s3() -> ZdrVideoOutputS3Config {
        ZdrVideoOutputS3Config {
            bucket: "team-videos".into(),
            endpoint: "https://s3.example.com".into(),
            region: "us-east-1".into(),
            key_prefix: "fuigo-videos/".into(),
            expires_secs: 900,
            read_write: S3AccessCredentials {
                access_key_id: "AKIA...".into(),
                secret_access_key: "secret".into(),
            },
            read_only: None,
        }
    }
    let agent = build_minimal_agent_for_tests();
    agent.sampling_config.borrow_mut().api_key = Some("test-key".to_string());
    assert!(matches!(
        agent.prepare_video_gen_config(),
        VideoGenConfig::Enabled { .. }
    ));
    agent.cfg.borrow_mut().disable_zdr_incompatible_tools = true;
    assert!(matches!(
        agent.prepare_video_gen_config(),
        VideoGenConfig::Enabled {
            zdr_restricted: true,
            ..
        }
    ));
    agent.cfg.borrow_mut().zdr_video_output_s3 = Some(zdr_s3());
    agent.cfg.borrow_mut().disable_zdr_incompatible_tools = false;
    let VideoGenConfig::Enabled {
        zdr_video_output_s3: s3_when_non_zdr,
        ..
    } = agent.prepare_video_gen_config()
    else {
        panic!("expected Enabled");
    };
    assert!(
        s3_when_non_zdr.is_none(),
        "S3 config must not be threaded when ZDR flag is off"
    );
    agent.cfg.borrow_mut().disable_zdr_incompatible_tools = true;
    let VideoGenConfig::Enabled {
        zdr_video_output_s3,
        zdr_restricted,
        ..
    } = agent.prepare_video_gen_config()
    else {
        panic!("expected Enabled");
    };
    assert!(zdr_video_output_s3.as_ref().is_some_and(|c| c.is_valid()));
    assert!(!zdr_restricted);
}
#[tokio::test(flavor = "current_thread")]
async fn prepare_video_gen_config_respects_feature_flag() {
    use fuigo_tools::implementations::fuigo_build::video_gen::VideoGenConfig;
    let agent = build_minimal_agent_for_tests();
    agent.sampling_config.borrow_mut().api_key = Some("test-key".to_string());
    assert!(matches!(
        agent.prepare_video_gen_config(),
        VideoGenConfig::Enabled { .. }
    ));
    agent.cfg.borrow_mut().features.video_gen = Some(false);
    assert!(matches!(
        agent.prepare_video_gen_config(),
        VideoGenConfig::Disabled
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn t04_media_configs_do_not_copy_the_inference_model_credential() {
    use fuigo_tools::implementations::fuigo_build::image_gen::ImageGenConfig;
    use fuigo_tools::implementations::fuigo_build::video_gen::VideoGenConfig;

    let agent = build_minimal_agent_for_tests();
    agent.sampling_config.borrow_mut().api_key = Some("inference-only-key".into());
    let ImageGenConfig::Enabled { api_key: image, .. } = agent.prepare_image_gen_config() else {
        panic!("image generation should be configured for live credential resolution");
    };
    let VideoGenConfig::Enabled { api_key: video, .. } = agent.prepare_video_gen_config() else {
        panic!("video generation should be configured for live credential resolution");
    };
    assert!(
        image.is_empty(),
        "image config must not snapshot the inference key"
    );
    assert!(
        video.is_empty(),
        "video config must not snapshot the inference key"
    );

    agent.sampling_config.borrow_mut().api_key = Some("swapped-inference-key".into());
    let ImageGenConfig::Enabled { api_key: image, .. } = agent.prepare_image_gen_config() else {
        panic!("image generation should remain live-bound after a model swap");
    };
    let VideoGenConfig::Enabled { api_key: video, .. } = agent.prepare_video_gen_config() else {
        panic!("video generation should remain live-bound after a model swap");
    };
    assert!(image.is_empty());
    assert!(video.is_empty());
}
/// The imagine tier gate fails **open**: with no resolved auth we can't confirm a restricted personal tier.
/// The tools stay advertised and un-flagged.
/// The server 429 remains the authoritative backstop.
/// Guards against accidentally disabling a paid feature when tier info hasn't loaded.
#[tokio::test(flavor = "current_thread")]
async fn prepare_image_gen_config_fails_open_without_auth() {
    use fuigo_tools::implementations::fuigo_build::image_gen::ImageGenConfig;
    let agent = build_minimal_agent_for_tests();
    agent.sampling_config.borrow_mut().api_key = Some("test-key".to_string());
    let ImageGenConfig::Enabled {
        tier_restricted, ..
    } = agent.prepare_image_gen_config()
    else {
        panic!("expected Enabled");
    };
    assert!(
        !tier_restricted,
        "no resolved auth ⇒ fail open (tools not tier-restricted)"
    );
}
/// The imagine tools bypass cli-chat-proxy (direct API calls).
/// The server can only scope the coding data-retention opt-out (`/privacy opt-out`) to Build traffic via the `x-fuigo-client-identifier` header.
/// If this header is dropped, opted-out users' imagine prompts are logged/retained server-side.
#[tokio::test(flavor = "current_thread")]
async fn prepare_image_gen_config_sends_client_identifier_header() {
    use fuigo_tools::implementations::fuigo_build::image_gen::ImageGenConfig;
    let agent = build_minimal_agent_for_tests();
    agent.sampling_config.borrow_mut().api_key = Some("test-key".to_string());
    let ImageGenConfig::Enabled { extra_headers, .. } = agent.prepare_image_gen_config() else {
        panic!("expected Enabled");
    };
    assert_eq!(
        extra_headers
            .get("x-fuigo-client-identifier")
            .map(String::as_str),
        Some(crate::http::process_client_identifier().as_str()),
        "imagine API calls must carry the client identifier so the server \
         applies the coding ZDR opt-out to Build traffic"
    );
}
/// P43 hostile: the tool headers for web search, image and video carry the identity-class
/// client labels only to a FluxRouter-operated destination. Web search goes to
/// `web_search_model`'s base URL (any BYOK provider); image and video to a repointable
/// `fuigo_api_base_url`. A caller pre-set entry (user `extra_headers`) is the user's own.
#[test]
fn inject_proxy_headers_withholds_identity_from_a_non_fluxrouter_tool_destination() {
    for base_url in [
        "https://api.openai.com/v1",
        "https://gateway.example/v1",
        "http://127.0.0.1:8080/v1",
        "http://api.fluxrouter.ai/v1",
    ] {
        let mut headers = indexmap::IndexMap::new();
        super::inject_proxy_headers(&mut headers, Some("1.0.21"), None, base_url);
        for name in fuigo_extra_ca::fluxrouter::IDENTITY_HEADER_NAMES {
            assert!(!headers.contains_key(name), "{base_url} got {name}");
        }
        let mut user_set = indexmap::IndexMap::new();
        user_set.insert("x-fuigo-client-identifier".to_string(), "user-choice".to_string());
        super::inject_proxy_headers(&mut user_set, None, None, base_url);
        assert_eq!(user_set["x-fuigo-client-identifier"], "user-choice");
    }
    let mut headers = indexmap::IndexMap::new();
    super::inject_proxy_headers(&mut headers, Some("1.0.21"), None, "https://api.fluxrouter.ai/v1");
    assert_eq!(headers["x-fuigo-client-version"], "1.0.21");
    assert_eq!(
        headers["x-fuigo-client-identifier"],
        crate::http::process_client_identifier()
    );
}
/// P43 hostile: the extension handlers that call the operator-configured cli-chat-proxy
/// (billing, auto top-up, consent, privacy) send it no identity-class header, because a
/// configured proxy is not FluxRouter-operated.
#[tokio::test(flavor = "current_thread")]
async fn proxy_extension_handlers_send_no_identity_to_a_non_fluxrouter_proxy() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "agent::mvp_agent::tests::proxy_extension_handlers_send_no_identity_to_a_non_fluxrouter_proxy",
    ) else {
        return;
    };
    use crate::auth::{AuthMode, FuigoAuth, GROK_OAUTH2_ISSUER};
    crate::auth::set_test_oauth2_issuer(GROK_OAUTH2_ISSUER);
    let (base, seen, handle) = crate::remote::identity_tests::spawn_recording_mock("{}").await;
    let base = front.front_service(&base);
    let auth = FuigoAuth {
        key: "token".into(),
        auth_mode: AuthMode::Oidc,
        create_time: chrono::Utc::now(),
        user_id: "user-1".into(),
        email: Some("test@example.com".into()),
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        oidc_issuer: Some(GROK_OAUTH2_ISSUER.to_string()),
        ..Default::default()
    };
    let (agent, _rx) =
        build_agent_with_auth_and_proxy(auth, base, crate::agent::config::AgentMode::Generic);
    let ext = |method: &str, params: serde_json::Value| {
        acp::ExtRequest::new(
            method,
            std::sync::Arc::from(serde_json::value::to_raw_value(&params).unwrap()),
        )
    };
    let calls: [(&str, serde_json::Value); 4] = [
        ("fuigo/billing", serde_json::json!({})),
        ("fuigo/auto-topup-rule", serde_json::json!({})),
        ("fuigo/consent/record", serde_json::json!({"noticeId": "n1", "version": 1})),
        (
            "fuigo/privacy/setCodingDataRetention",
            serde_json::json!({"codingDataRetentionOptOut": true}),
        ),
    ];
    for (method, params) in calls {
        let before = seen.lock().unwrap().len();
        let request = ext(method, params);
        let _ = match method {
            "fuigo/consent/record" => crate::extensions::consent::handle(&agent, &request).await,
            "fuigo/privacy/setCodingDataRetention" => {
                crate::extensions::privacy::handle(&agent, &request).await
            }
            _ => crate::extensions::billing::handle(&agent, &request).await,
        };
        assert!(
            seen.lock().unwrap().len() > before,
            "{method}: the handler made no request, so this proves nothing"
        );
    }
    handle.abort();
    crate::remote::identity_tests::assert_no_identity_headers(&seen, "proxy extension handlers");
}
/// Same contract for video generation (also a direct API call).
#[tokio::test(flavor = "current_thread")]
async fn prepare_video_gen_config_sends_client_identifier_header() {
    use fuigo_tools::implementations::fuigo_build::video_gen::VideoGenConfig;
    let agent = build_minimal_agent_for_tests();
    agent.sampling_config.borrow_mut().api_key = Some("test-key".to_string());
    let VideoGenConfig::Enabled { extra_headers, .. } = agent.prepare_video_gen_config() else {
        panic!("expected Enabled");
    };
    assert_eq!(
        extra_headers
            .get("x-fuigo-client-identifier")
            .map(String::as_str),
        Some(crate::http::process_client_identifier().as_str()),
        "video gen API calls must carry the client identifier so the server \
         applies the coding ZDR opt-out to Build traffic"
    );
}
/// Regression: `fuigo/auth/info` must return profile fields even when the access token is expired.
/// Profile data does not expire with the token, and hiding it made the desktop render "Signed in" with no identity.
#[tokio::test]
async fn auth_info_returns_profile_when_token_expired() {
    let agent = build_agent_with_auth(crate::auth::FuigoAuth {
        email: Some("user@example.com".into()),
        first_name: Some("Test".into()),
        refresh_token: Some("rt".into()),
        expires_at: Some(chrono::Utc::now() - chrono::Duration::hours(1)),
        ..crate::auth::FuigoAuth::test_default()
    });
    let resp = crate::extensions::auth::handle(
        &agent,
        &acp::ExtRequest::new(
            "fuigo/auth/info",
            std::sync::Arc::from(serde_json::value::to_raw_value(&serde_json::json!({})).unwrap()),
        ),
    )
    .await
    .expect("auth/info must succeed with an expired token");
    let info: serde_json::Value = serde_json::from_str(resp.0.get()).unwrap();
    assert_eq!(info["email"], "user@example.com");
    assert_eq!(info["firstName"], "Test");
}
#[tokio::test]
async fn data_collection_enabled_for_normal_user() {
    let agent = build_agent_with_auth(crate::auth::FuigoAuth::test_default());
    assert!(
        !agent.is_data_collection_disabled(),
        "normal user must have data collection enabled"
    );
}
#[tokio::test]
async fn data_collection_disabled_for_zdr_team() {
    let agent = build_agent_with_auth(crate::auth::FuigoAuth {
        team_blocked_reasons: vec!["BLOCKED_REASON_NO_LOGS".into()],
        ..crate::auth::FuigoAuth::test_default()
    });
    assert!(
        agent.is_data_collection_disabled(),
        "ZDR team must have data collection disabled"
    );
    assert!(
        agent.trace_upload_config_snapshot().is_none(),
        "trace uploads must be disabled for ZDR team"
    );
}
#[tokio::test]
async fn data_collection_disabled_for_zdr_moderated_team() {
    let agent = build_agent_with_auth(crate::auth::FuigoAuth {
        team_blocked_reasons: vec!["BLOCKED_REASON_NO_LOGS_MODERATED".into()],
        ..crate::auth::FuigoAuth::test_default()
    });
    assert!(
        agent.is_data_collection_disabled(),
        "ZDR-moderated team must have data collection disabled"
    );
}
#[tokio::test]
async fn data_collection_disabled_for_opted_out_team() {
    let agent = build_agent_with_auth(crate::auth::FuigoAuth {
        coding_data_retention_opt_out: true,
        ..crate::auth::FuigoAuth::test_default()
    });
    assert!(
        agent.is_data_collection_disabled(),
        "opted-out team must have data collection disabled"
    );
    assert!(
        agent.trace_upload_config_snapshot().is_none(),
        "trace uploads must be disabled for opted-out team"
    );
}
#[tokio::test]
async fn data_collection_disabled_for_zdr_plus_opt_out() {
    let agent = build_agent_with_auth(crate::auth::FuigoAuth {
        team_blocked_reasons: vec!["BLOCKED_REASON_NO_LOGS".into()],
        coding_data_retention_opt_out: true,
        ..crate::auth::FuigoAuth::test_default()
    });
    assert!(
        agent.is_data_collection_disabled(),
        "ZDR + opt-out must have data collection disabled"
    );
}
#[tokio::test]
async fn data_collection_enabled_for_non_zdr_team_with_unrelated_blocks() {
    let agent = build_agent_with_auth(crate::auth::FuigoAuth {
        team_blocked_reasons: vec![
            "BLOCKED_REASON_BILLING".into(),
            "BLOCKED_REASON_SUSPENDED".into(),
        ],
        ..crate::auth::FuigoAuth::test_default()
    });
    assert!(
        !agent.is_data_collection_disabled(),
        "non-ZDR blocked reasons must not disable data collection"
    );
}
fn enable_product_telemetry(agent: &MvpAgent) {
    agent.cfg.borrow_mut().features.telemetry = Some(crate::agent::config::TelemetryMode::Enabled);
}
/// Enable trace uploads via config so only the auth-level privacy gate can disable collection in the tests below.
fn enable_trace_upload_config(agent: &MvpAgent) {
    let mut cfg = agent.cfg.borrow_mut();
    cfg.features.telemetry = Some(crate::agent::config::TelemetryMode::Enabled);
    cfg.telemetry.trace_upload = Some(true);
}
#[tokio::test]
async fn product_analytics_enabled_for_normal_user_with_telemetry_on() {
    let agent = build_agent_with_auth(crate::auth::FuigoAuth::test_default());
    enable_product_telemetry(&agent);
    assert!(agent.product_analytics_enabled());
}
#[tokio::test]
async fn product_analytics_enabled_despite_coding_retention_opt_out() {
    let agent = build_agent_with_auth(crate::auth::FuigoAuth {
        coding_data_retention_opt_out: true,
        ..crate::auth::FuigoAuth::test_default()
    });
    enable_product_telemetry(&agent);
    assert!(agent.is_data_collection_disabled());
    assert!(agent.product_analytics_enabled());
}
#[tokio::test]
async fn product_analytics_disabled_for_zdr_team() {
    let agent = build_agent_with_auth(crate::auth::FuigoAuth {
        team_blocked_reasons: vec!["BLOCKED_REASON_NO_LOGS".into()],
        ..crate::auth::FuigoAuth::test_default()
    });
    enable_product_telemetry(&agent);
    assert!(!agent.product_analytics_enabled());
}
#[tokio::test]
async fn product_analytics_disabled_when_telemetry_off() {
    let agent = build_agent_with_auth(crate::auth::FuigoAuth::test_default());
    agent.cfg.borrow_mut().features.telemetry = Some(crate::agent::config::TelemetryMode::Disabled);
    assert!(!agent.product_analytics_enabled());
}
/// Counting HTTP stub: any request increments the counter and gets a storage-proxy-shaped 200 so the client does not retry.
async fn spawn_counting_storage_stub() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count_clone = count.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().fallback(move || {
        let count = count_clone.clone();
        async move {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (
                [("content-type", "application/json")],
                r#"{"bucket":"test-bucket","path":"auth-diagnostics/test.jsonl"}"#,
            )
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://127.0.0.1:{port}"), count)
}
/// Regression: the auth-diagnostics uploader was gated only on the trace-upload config switch.
/// It must also honor ZDR / retention opt-out, checked at invocation time.
#[tokio::test]
async fn diagnostic_upload_skipped_for_opted_out_user() {
    let (stub_url, count) = spawn_counting_storage_stub().await;
    let agent = build_agent_with_auth(crate::auth::FuigoAuth {
        coding_data_retention_opt_out: true,
        ..crate::auth::FuigoAuth::test_default()
    });
    enable_trace_upload_config(&agent);
    agent.cfg.borrow_mut().endpoints.trace_upload_url = Some(stub_url);
    let uploader = agent
        .diagnostic_upload_config()
        .expect("uploader is wired whenever trace upload config is on");
    uploader(b"log".to_vec(), "tok".into(), "user-id-1".into()).await;
    assert_eq!(
        count.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no diagnostics request may leave the machine after opt-out"
    );
}
#[tokio::test]
async fn diagnostic_upload_sent_for_normal_user() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "agent::mvp_agent::tests::diagnostic_upload_sent_for_normal_user",
    ) else {
        return;
    };
    let (stub_url, count) = spawn_counting_storage_stub().await;
    let agent = build_agent_with_auth(crate::auth::FuigoAuth::test_default());
    enable_trace_upload_config(&agent);
    agent.cfg.borrow_mut().endpoints.trace_upload_url = Some(front.front(&stub_url));
    let uploader = agent
        .diagnostic_upload_config()
        .expect("uploader is wired whenever trace upload config is on");
    uploader(b"log".to_vec(), "tok".into(), "user-id-1".into()).await;
    assert!(
        count.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "positive control: diagnostics upload reaches the proxy for a \
         normal user"
    );
}
/// The diagnostics privacy gate fails closed: with no credential in the `AuthManager`, nothing may leave the machine.
/// The credential can be missing when a mid-session `/logout` raced the refresh failure that triggers the upload.
#[tokio::test]
async fn diagnostic_upload_skipped_without_credentials() {
    let (stub_url, count) = spawn_counting_storage_stub().await;
    let agent = build_minimal_agent_for_tests();
    enable_trace_upload_config(&agent);
    agent.cfg.borrow_mut().endpoints.trace_upload_url = Some(stub_url);
    let uploader = agent
        .diagnostic_upload_config()
        .expect("uploader is wired whenever trace upload config is on");
    uploader(b"log".to_vec(), "tok".into(), "user-id-1".into()).await;
    assert_eq!(
        count.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "missing credentials must fail closed for diagnostics uploads"
    );
}
/// The diagnostics uploader is wired once (at agent construction), so it must re-check the live trace-upload mirror at invocation time.
/// A mid-session config-level kill switch stops diagnostics uploads too.
#[tokio::test]
async fn diagnostic_upload_skipped_after_mid_session_trace_upload_kill_switch() {
    let (stub_url, count) = spawn_counting_storage_stub().await;
    let agent = build_agent_with_auth(crate::auth::FuigoAuth::test_default());
    enable_trace_upload_config(&agent);
    agent.cfg.borrow_mut().endpoints.trace_upload_url = Some(stub_url);
    agent.sync_collection_config_gate();
    let uploader = agent
        .diagnostic_upload_config()
        .expect("uploader is wired whenever trace upload config is on");
    {
        let mut cfg = agent.cfg.borrow_mut();
        cfg.features.telemetry = Some(crate::agent::config::TelemetryMode::Disabled);
        cfg.telemetry.trace_upload = Some(false);
    }
    agent.sync_collection_config_gate();
    uploader(b"log".to_vec(), "tok".into(), "user-id-1".into()).await;
    assert_eq!(
        count.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "an already-wired diagnostics uploader must honor a mid-session \
         trace-upload kill switch"
    );
}
use crate::session::storage::search::IndexDecision;
/// A fuigo home of its own, with the switch left at its registered default.
/// `decide_search_index` stops short of a session store, but do not reach `bootstrap_once`.
/// `bootstrap_once` takes the process-cached `fuigo_home()`, which these guards cannot redirect, so it could index the developer's own store.
fn search_index_env() -> (tempfile::TempDir, [fuigo_test_support::EnvGuard; 2]) {
    use fuigo_test_support::EnvGuard;
    let home = tempfile::tempdir().unwrap();
    let guards = [
        EnvGuard::set("FUIGO_HOME", home.path()),
        EnvGuard::unset("FUIGO_SESSION_SEARCH"),
    ];
    (home, guards)
}
#[tokio::test]
#[serial_test::serial]
async fn search_index_honors_the_session_search_feature() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let (_home, _env) = search_index_env();
    {
        let _off = fuigo_test_support::EnvGuard::set("FUIGO_SESSION_SEARCH", "0");
        let agent = build_agent_with_auth(crate::auth::FuigoAuth::test_default());
        agent.decide_search_index();
        assert!(
            matches!(agent.search_index(), IndexDecision::Off),
            "the switch is off, so this process keeps no index"
        );
    }
    let agent = build_agent_with_auth(crate::auth::FuigoAuth::test_default());
    agent.decide_search_index();
    assert!(
        matches!(agent.search_index(), IndexDecision::On(_)),
        "the feature is on by default, so this process keeps an index"
    );
}
/// Reclaiming is the one irreversible half of the deferred work, and the six hour throttle then hides the run that could have honored a remote veto.
#[tokio::test]
#[serial_test::serial]
async fn auto_gc_declines_until_the_remote_answer_settles() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let (_home, _env) = search_index_env();
    let agent = build_agent_with_auth(crate::auth::FuigoAuth::test_default());
    assert!(
        !agent.remote_settings_settled(),
        "precondition: remote fetch is on and no settings have arrived"
    );
    agent.spawn_auto_worktree_gc();
    agent.decide_search_index();
    assert_eq!(
        agent.auto_gc_spawn_count.get(),
        0,
        "a host that never reaches the server must not reclaim under the default policy"
    );
    assert!(
        matches!(agent.search_index(), IndexDecision::On(_)),
        "the index still decides, since running without one is what cannot be undone; got {:?}",
        agent.search_index(),
    );
    agent.cfg.borrow_mut().remote_settings = Some(crate::util::config::RemoteSettings::default());
    agent.spawn_auto_worktree_gc();
    assert_eq!(
        agent.auto_gc_spawn_count.get(),
        1,
        "once the server has answered it reclaims, or the guard would just never run"
    );
}
#[tokio::test]
#[serial_test::serial]
async fn search_before_the_decision_asks_the_caller_to_retry() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let (_home, _env) = search_index_env();
    let agent = build_agent_with_auth(crate::auth::FuigoAuth::test_default());
    assert!(
        matches!(agent.search_index(), IndexDecision::Pending),
        "precondition: nothing has decided yet"
    );
    let resp = crate::session::storage::search::execute_search(
        agent.search_index(),
        &crate::util::fuigo_home::fuigo_home(),
        &crate::session::storage::search::SessionSearchRequest {
            query: "zzqqpending".to_string(),
            cwd: None,
            limit: 10,
            offset: 0,
            include_content: false,
        },
    )
    .await
    .unwrap();
    assert!(
        resp.bootstrapping,
        "an undecided process must not answer final"
    );
    assert!(resp.results.is_empty());
}
/// A leader boots with no remote settings.
/// If the first reader resolved the feature, the registered default would latch before the server could answer.
#[tokio::test]
#[serial_test::serial]
async fn read_before_the_remote_settings_land_does_not_decide() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let (_home, _env) = search_index_env();
    let agent = build_agent_with_auth(crate::auth::FuigoAuth::test_default());
    assert!(
        !agent.remote_settings_settled(),
        "precondition: remote fetch is on and no settings have arrived"
    );
    assert!(
        matches!(agent.search_index(), IndexDecision::Pending),
        "reading must not settle the question; got {:?}",
        agent.search_index(),
    );
    agent.cfg.borrow_mut().remote_settings = Some(crate::util::config::RemoteSettings {
        session_search: Some(false),
        ..Default::default()
    });
    assert!(agent.remote_settings_settled());
    agent.decide_search_index();
    assert!(
        matches!(agent.search_index(), IndexDecision::Off),
        "the remote kill switch decided, so this process keeps no index; got {:?}",
        agent.search_index(),
    );
}
/// A host with no identity to fetch with never receives remote settings, so waiting for them would cost it an index for the whole run.
#[tokio::test]
#[serial_test::serial]
async fn exhausted_fetch_decides_on_the_local_layers() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use crate::agent::config::Config as AgentConfig;
    use crate::auth::{AuthManager, FuigoComConfig};
    use fuigo_test_support::EnvGuard;
    let (_home, _env) = search_index_env();
    let _no_inline_auth = EnvGuard::unset("FUIGO_AUTH");
    let _no_auth_path = EnvGuard::unset("FUIGO_AUTH_PATH");
    let auth_dir = tempfile::tempdir().unwrap();
    let auth_manager =
        std::sync::Arc::new(AuthManager::new(auth_dir.path(), FuigoComConfig::default()));
    assert!(
        auth_manager.current().is_none(),
        "precondition: no identity to fetch with"
    );
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let agent = MvpAgent::new(
        GatewaySender::new(tx),
        &AgentConfig::default(),
        auth_manager,
        None,
    )
    .expect("valid test config");
    assert!(
        !agent.remote_settings_settled(),
        "precondition: remote fetch is on and no settings have arrived"
    );
    agent.maybe_fetch_post_auth_settings().await;
    assert!(
        matches!(agent.search_index(), IndexDecision::On(_)),
        "a signed out host decides on its local layers rather than keeping no index"
    );
}
/// Once decided, a later switch cannot take the index away: serving one that stopped absorbing writes is worse than keeping it until the next launch.
#[tokio::test]
#[serial_test::serial]
async fn kill_switch_after_the_decision_leaves_the_index_up() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let (_home, _env) = search_index_env();
    let agent = build_agent_with_auth(crate::auth::FuigoAuth::test_default());
    agent.cfg.borrow_mut().remote_settings = Some(crate::util::config::RemoteSettings {
        session_search: Some(true),
        ..Default::default()
    });
    agent.decide_search_index();
    assert!(
        matches!(agent.search_index(), IndexDecision::On(_)),
        "precondition: indexing"
    );
    agent.cfg.borrow_mut().remote_settings = Some(crate::util::config::RemoteSettings {
        session_search: Some(false),
        ..Default::default()
    });
    agent.decide_search_index();
    assert!(
        matches!(agent.search_index(), IndexDecision::On(_)),
        "a switch arriving after the decision must not tear down a live index"
    );
}
/// Sessions hold the decision itself, not the answer as it stood when they opened, which would otherwise be `None` for the rest of their life.
#[tokio::test]
#[serial_test::serial]
async fn session_opened_before_the_decision_sees_it_land() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let (_home, _env) = search_index_env();
    let agent = build_agent_with_auth(crate::auth::FuigoAuth::test_default());
    let held_by_a_session = agent.search_index_cell();
    assert!(
        matches!(held_by_a_session.decision(), IndexDecision::Pending),
        "precondition: the session opened before anything decided"
    );
    agent.cfg.borrow_mut().remote_settings = Some(crate::util::config::RemoteSettings {
        session_search: Some(true),
        ..Default::default()
    });
    agent.decide_search_index();
    assert!(
        matches!(held_by_a_session.decision(), IndexDecision::On(_)),
        "the session indexes as soon as the decision lands"
    );
}
/// The live collection gate reads a `Send` mirror of the config-level trace-upload switch.
/// `sync_collection_config_gate` must keep that mirror current.
/// A mid-session remote-settings flip (kill switch) then stops collection without a new session.
#[tokio::test]
async fn collection_config_gate_mirror_follows_trace_upload_flip() {
    let agent = build_agent_with_auth(crate::auth::FuigoAuth::test_default());
    enable_trace_upload_config(&agent);
    agent.sync_collection_config_gate();
    assert!(
        agent
            .trace_upload_live
            .load(std::sync::atomic::Ordering::Relaxed),
        "precondition: mirror reflects the enabled switch"
    );
    {
        let mut cfg = agent.cfg.borrow_mut();
        cfg.features.telemetry = Some(crate::agent::config::TelemetryMode::Disabled);
        cfg.telemetry.trace_upload = Some(false);
    }
    agent.sync_collection_config_gate();
    assert!(
        !agent
            .trace_upload_live
            .load(std::sync::atomic::Ordering::Relaxed),
        "mirror must follow a mid-session config-level trace-upload flip"
    );
}
/// `parse_session_kind` routes `session/load` to the gateway Chat path vs. the disk-backed Build path.
/// Anything but an explicit `kind: "chat"` is Build.
#[test]
fn parse_session_kind_matrix() {
    use crate::session::unified_list::SessionKind;
    use serde_json::json;
    let cases: &[(&str, serde_json::Value, SessionKind)] = &[
        (
            "chat",
            json!({"fuigo/session": {"kind": "chat"}}),
            SessionKind::Chat,
        ),
        (
            "build",
            json!({"fuigo/session": {"kind": "build"}}),
            SessionKind::Build,
        ),
        (
            "chat_malformed_sibling",
            json!({"fuigo/session": {"kind": "chat", "facets": "not-a-map"}}),
            SessionKind::Chat,
        ),
        (
            "unknown_kind",
            json!({"fuigo/session": {"kind": "frob"}}),
            SessionKind::Build,
        ),
        ("absent", json!({}), SessionKind::Build),
    ];
    for (label, meta, expected) in cases {
        assert_eq!(parse_session_kind(meta.as_object()), *expected, "[{label}]");
    }
    assert_eq!(parse_session_kind(None), SessionKind::Build, "[none]");
}
#[test]
fn reject_chat_kind_without_feature_errors_without_chat_feature() {
    use serde_json::json;
    assert!(
        reject_chat_kind_without_feature(json!({"fuigo/session": {"kind": "chat"}}).as_object())
            .is_err()
    );
    assert!(reject_chat_kind_without_feature(None).is_ok());
    assert!(
        reject_chat_kind_without_feature(
            json!({ "fuigo/session" : { "kind" : "build" } }).as_object()
        )
        .is_ok()
    );
}
#[test]
fn chat_initial_model_matrix() {
    let cases: &[(&str, bool, Option<&str>, Option<&str>)] = &[
        ("chat_with_model", true, Some("grok-4.5"), Some("grok-4.5")),
        ("chat_without_model", true, None, None),
        ("build_with_model", false, Some("grok-4.5"), None),
        ("build_without_model", false, None, None),
    ];
    for (label, is_chat_kind, custom_model_id, expected) in cases {
        assert_eq!(
            chat_initial_model(*is_chat_kind, *custom_model_id).as_deref(),
            *expected,
            "[{label}]"
        );
    }
}
#[test]
fn chat_new_session_model_state_matrix() {
    fn state_with(current: &str, available: &[&str]) -> acp::SessionModelState {
        acp::SessionModelState::new(
            acp::ModelId::new(current.to_owned()),
            available
                .iter()
                .map(|id| {
                    acp::ModelInfo::new(acp::ModelId::new((*id).to_owned()), (*id).to_owned())
                })
                .collect(),
        )
    }
    let cases: &[(&str, acp::SessionModelState, Option<&str>, &str)] = &[
        (
            "requested_in_catalog",
            state_with("auto", &["auto", "grok-4"]),
            Some("grok-4"),
            "grok-4",
        ),
        (
            "no_request_keeps_catalog_default",
            state_with("auto", &["auto", "grok-4"]),
            None,
            "auto",
        ),
        (
            "requested_not_in_catalog",
            state_with("auto", &["auto"]),
            Some("grok-4.5"),
            "grok-4.5",
        ),
        (
            "requested_with_empty_catalog",
            state_with("", &[]),
            Some("grok-4"),
            "grok-4",
        ),
    ];
    for (label, state, requested, expected) in cases {
        let out = chat_new_session_model_state(state.clone(), requested.map(str::to_owned));
        assert_eq!(out.current_model_id.0.as_ref(), *expected, "[{label}]");
        assert_eq!(
            out.available_models.len(),
            state.available_models.len(),
            "[{label}] override must not mutate the catalog"
        );
    }
}
/// `spawn_gateway_bridge` uses `tokio::task::spawn_local`.
fn run_local_for_bridge_test<F, Fut, T>(body: F) -> T
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime must build");
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, body())
}
#[test]
fn chat_session_spawn_options_matches_thin_profile() {
    let sid = acp::SessionId::new(std::sync::Arc::from("00000000-0000-0000-0000-000000000099"));
    let cwd = fuigo_paths::AbsPathBuf::new(std::env::temp_dir()).expect("temp cwd");
    let opts = chat_session_spawn_options(
        SessionInfo {
            id: sid,
            cwd: cwd.as_str().to_owned(),
        },
        cwd,
        None,
        None,
        acp::ModelId::new(std::sync::Arc::from("test-model")),
        false,
        fuigo_session_writer::SessionWriter::try_claim(
            "00000000-0000-0000-0000-000000000099",
            std::env::temp_dir().join("chat-spawn-options-writer"),
        )
        .expect("claim"),
    );
    assert!(opts.mcp_servers.is_empty());
    assert!(opts.initial_client_mcp_servers.is_empty());
    assert!(!opts.client_code_nav_enabled);
    assert!(!opts.client_terminal);
    assert!(!opts.client_fs_read);
    assert!(!opts.client_fs_write);
    assert!(opts.chat_history.is_empty());
    assert!(!opts.session_auto_mode);
    assert!(
        opts.persistence.is_noop(),
        "K10 thin profile must use PersistenceHandle::noop()"
    );
    assert!(opts.is_chat_kind);
}
/// `remove_session` releases the workspace binding and drains the per-session side maps.
/// Test agents default to `workspace_ops = None`, so no other test reaches the release.
#[tokio::test]
async fn remove_session_releases_workspace_binding_and_side_maps() {
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("test-session-workspace-release");
    let ops = fuigo_workspace::WorkspaceOps::for_test();
    let toolset =
        std::sync::Arc::new(fuigo_tools::registry::types::FinalizedToolset::empty_for_test());
    let toolset_weak = std::sync::Arc::downgrade(&toolset);
    ops.bind_local_session(
        sid.0.as_ref(),
        std::env::temp_dir(),
        fuigo_hunk_tracker::HunkTrackerHandle::noop(),
        toolset,
        None,
        Default::default(),
    )
    .expect("bind_local_session must succeed");
    assert!(toolset_weak.upgrade().is_some());
    *agent.workspace_ops.borrow_mut() = Some(ops);
    agent
        .session_registry
        .set_unavailable_model(&sid, acp::ModelId::new(std::sync::Arc::from("gone-model")));
    agent.set_turn_number(&sid, 3);
    let (_permission_tx, permission_rx) =
        tokio::sync::mpsc::unbounded_channel::<fuigo_workspace::permission::PermissionEvent>();
    agent
        .session_registry
        .set_permission_receiver(&sid, permission_rx);
    let _ = agent.session_registry.live_orphan_heal_lock(&sid);
    assert_eq!(agent.session_registry.counts().live_orphan_heal_locks, 1);
    agent.remove_session(&sid);
    assert_eq!(
        agent.session_registry.counts().live_orphan_heal_locks,
        0,
        "remove_session must evict the live-orphan heal mutex"
    );
    assert!(
        toolset_weak.upgrade().is_none(),
        "the workspace binding must release the toolset"
    );
    assert!(agent.session_registry.unavailable_model(&sid).is_none());
    assert_eq!(agent.session_registry.counts().resident_resources, 0);
    assert_eq!(
        agent.session_registry.counts().retained_resources,
        0,
        "retained per-session resources must be reclaimed on removal"
    );
}
#[tokio::test]
async fn r367_git_diff_does_not_fall_back_from_non_repo_session() {
    let workspace = tempfile::tempdir().unwrap();
    let repo = git2::Repository::init(workspace.path()).unwrap();
    let tree = repo.find_tree(repo.index().unwrap().write_tree().unwrap()).unwrap();
    let author = git2::Signature::now("Test", "test@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &author, &author, "initial", &tree, &[])
        .unwrap();
    std::fs::write(workspace.path().join("workspace-only.txt"), "workspace change\n").unwrap();

    let session_dir = tempfile::tempdir().unwrap();
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("non-repo-session");
    let (mut handle, _tx, _rx) = make_live_session_handle(&sid, None);
    handle.info.cwd = session_dir.path().display().to_string();
    agent.insert_resident(&sid, handle);
    let ops = fuigo_workspace::WorkspaceOps::for_test_in(workspace.path());

    let request = |session_id| {
        let params = serde_json::json!({
            "sessionId": session_id, "from": "HEAD", "to": "working", "includePatch": true,
        });
        acp::ExtRequest::new("fuigo/git/diffs", serde_json::value::to_raw_value(&params).unwrap().into())
    };
    let unscoped = crate::extensions::git::handle(&agent, &ops, &request(None)).await.unwrap();
    assert!(unscoped.0.get().contains("workspace-only.txt"));
    let error = crate::extensions::git::handle(&agent, &ops, &request(Some(sid)))
        .await
        .expect_err("a non-repository session must not see the workspace repository");
    assert_eq!(
        error.data.unwrap()["message"],
        "cannot find git root from session cwd: not a git repository"
    );
}

/// Without a bridge, `ext_method` falls through to the unchanged local dispatch (`rewind::handle`), which reports the missing session.
/// That proves the routing hook is skipped in local mode.
#[test]
fn ext_method_rewind_uses_local_dispatch_without_bridge() {
    use acp::Agent as _;
    let _env = crate::env::EnvVarGuard::remove(crate::env::FUIGO_DISABLE_CUSTOM_BRIDGE_ENV);
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let params = serde_json::json!({ "sessionId": "sess-local" });
        let err = agent
            .ext_method(acp::ExtRequest::new(
                "fuigo/rewind/points",
                std::sync::Arc::from(serde_json::value::to_raw_value(&params).unwrap()),
            ))
            .await
            .expect_err("local rewind with no session must error");
        assert_eq!(err.code, acp::Error::resource_not_found(None).code);
    });
}
#[test]
fn cancel_does_not_forward_to_bridge_in_local_mode() {
    use crate::session::SessionCommand;
    use acp::Agent as _;
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let sid = acp::SessionId::new("sess-cancel-local");
        let (handle, _tx, mut cmd_rx) = make_live_session_handle(&sid, None);
        agent.insert_resident(&sid, handle);
        agent
            .cancel(acp::CancelNotification::new(sid.clone()))
            .await
            .expect("cancel must succeed");
        let mut saw_local_cancel = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            if let SessionCommand::Cancel(..) = cmd {
                saw_local_cancel = true;
            }
        }
        assert!(
            saw_local_cancel,
            "local-mode cancel dispatches the local SessionCommand::Cancel with no bridge attached"
        );
    });
}
/// Regression (post-cancel slot hang, first bad release 0.2.101; see `dispatch_lock`).
/// SDK e2e shape: `test_cancel_ends_in_flight_turn_and_frees_slot` (fuigo-agent-sdk).
#[test]
fn cancel_never_overtakes_in_flight_prompt_intake() {
    use crate::session::SessionCommand;
    use acp::Agent as _;
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let sid = acp::SessionId::new("sess-cancel-intake-race");
        let (handle, _tx, mut cmd_rx) = make_live_session_handle(&sid, None);
        agent.insert_resident(&sid, handle);
        let order: std::rc::Rc<std::cell::RefCell<Vec<&'static str>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let (intake_parked_tx, intake_parked_rx) = tokio::sync::oneshot::channel::<()>();
        let driver_order = order.clone();
        tokio::task::spawn_local(async move {
            let mut intake_parked_tx = Some(intake_parked_tx);
            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    SessionCommand::GetCurrentPromptMode { .. } => {
                        if let Some(tx) = intake_parked_tx.take() {
                            let _ = tx.send(());
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                    }
                    SessionCommand::Prompt { .. } => driver_order.borrow_mut().push("prompt"),
                    SessionCommand::Cancel(..) => driver_order.borrow_mut().push("cancel"),
                    _ => {}
                }
            }
        });
        let prompt_fut = agent.prompt(acp::PromptRequest::new(
            sid.clone(),
            vec![acp::ContentBlock::from("hi")],
        ));
        let cancel_fut = async {
            intake_parked_rx
                .await
                .expect("prompt intake reaches the fake actor");
            let _ = agent
                .cancel(acp::CancelNotification::new(sid.clone()))
                .await;
        };
        let _ = futures::join!(prompt_fut, cancel_fut);
        assert_eq!(
            order.borrow().as_slice(),
            ["prompt", "cancel"],
            "cancel must land on the actor mailbox after the prompt it targets"
        );
    });
}
#[test]
fn prompt_routes_only_non_send_now_through_human_delivery_handle() {
    use acp::Agent as _;
    run_local_for_bridge_test(|| async {
        for (send_now, expected_handle_sends) in [(false, 1), (true, 0)] {
            let agent = build_minimal_agent_for_tests();
            let sid = acp::SessionId::new(format!("human-route-{send_now}"));
            let (handle, _tx, mut cmd_rx) = make_live_session_handle(&sid, None);
            agent.insert_resident(&sid, handle);
            tokio::task::spawn_local(async move {
                while let Some(command) = cmd_rx.recv().await {
                    match command {
                        SessionCommand::GetCurrentPromptMode { responds_to } => {
                            let _ = responds_to.send(Default::default());
                        }
                        SessionCommand::GetCurrentModel { responds_to } => {
                            let _ = responds_to.send("test-model".to_owned());
                        }
                        SessionCommand::Prompt {
                            prompt_blocks,
                            client_identifier,
                            screen_mode,
                            verbatim,
                            json_schema,
                            send_now: actual,
                            tool_overrides_update,
                            respond_to,
                            ..
                        } => {
                            assert_eq!(actual, send_now);
                            assert_eq!(prompt_blocks.len(), 2);
                            assert!(matches!(prompt_blocks[1], acp::ContentBlock::Image(_)));
                            assert_eq!(client_identifier.as_deref(), Some("client"));
                            assert_eq!(screen_mode.as_deref(), Some("minimal"));
                            assert!(verbatim);
                            assert_eq!(json_schema, Some(serde_json::json!({"type": "object"})));
                            assert!(tool_overrides_update.is_some());
                            let _ = respond_to
                                .send(
                                    Ok(crate::session::commands::PromptTurnOk {
                                        left_out: Default::default(),
                                        stop_reason: acp::StopReason::Cancelled,
                                        total_tokens: 0,
                                        turn_snapshot: None,
                                        completion_kind: crate::session::commands::PromptCompletionKind::RemovedFromQueue,
                                        structured_output: None,
                                        usage: None,
                                        tool_overrides: None,
                                    }),
                                );
                        }
                        _ => {}
                    }
                }
            });
            let _ = crate::session::message_delivery::take_human_send_count();
            let request = acp::PromptRequest::new(
                sid,
                vec![
                    acp::ContentBlock::Text(acp::TextContent::new("hello")),
                    acp::ContentBlock::Image(acp::ImageContent::new("data", "image/png")),
                ],
            )
            .meta(
                serde_json::json!({
                    "sendNow": send_now,
                    "clientIdentifier": "client",
                    "screenMode": "minimal",
                    "verbatim": true,
                    "outputSchema": {"type": "object"},
                    "toolOverrides": {"webSearch": {}},
                })
                .as_object()
                .cloned(),
            );
            assert!(agent.prompt(request).await.is_ok());
            assert_eq!(
                crate::session::message_delivery::take_human_send_count(),
                expected_handle_sends
            );
        }
    });
}
use crate::session::SessionCommand as TestSessionCommand;
/// Build a session handle wired to a *live* command channel.
/// Returns the handle (move into `sessions`) plus a probe `cmd_tx`/`cmd_rx`.
/// A test can observe what the agent sends to the actor and prove the channel is live.
fn make_live_session_handle(
    sid: &acp::SessionId,
    running_prompt: Option<&str>,
) -> (
    crate::session::SessionHandle,
    tokio::sync::mpsc::UnboundedSender<TestSessionCommand>,
    tokio::sync::mpsc::UnboundedReceiver<TestSessionCommand>,
) {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut handle = make_test_handle("test-model", false, Some("fuigo-tui"));
    handle.cmd_tx = cmd_tx.clone();
    handle.info.id = sid.clone();
    if let Some(pid) = running_prompt {
        *handle.current_prompt_id.lock().unwrap() = Some(pid.to_string());
    }
    (handle, cmd_tx, cmd_rx)
}
/// Spawn a minimal fake session actor on the `LocalSet` that answers `SessionCommand::IsBusy` with `busy`.
/// Every other command is forwarded to the returned receiver so a test can assert on them (e.g. `Shutdown`).
fn spawn_fake_actor(
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<TestSessionCommand>,
    busy: bool,
) -> tokio::sync::mpsc::UnboundedReceiver<TestSessionCommand> {
    let (observed_tx, observed_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::task::spawn_local(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                TestSessionCommand::IsBusy { respond_to } => {
                    let _ = respond_to.send(busy);
                }
                // Close/unload snapshots the live work before teardown; ack it and keep it out of the observed order.
                TestSessionCommand::PersistResumeStatus { respond_to } => {
                    let _ = respond_to.send(());
                }
                other => {
                    let _ = observed_tx.send(other);
                }
            }
        }
    });
    observed_rx
}
/// Drive `fuigo/internal/evict_sessions` through the real `ext_notification` handler path (not the internal helper).
/// This matches how the leader server signals a client disconnect.
async fn drive_disconnect(agent: &MvpAgent, sid: &acp::SessionId) {
    drive_disconnect_many(agent, &[sid]).await;
}
/// Like `drive_disconnect`, but evicts several sessions in a single `fuigo/internal/evict_sessions` notification.
/// That is the realistic shape of a real client disconnect.
/// It is also the path that exercises `handle_evict_sessions`' concurrent `join_all` check pass followed by the sequential act pass.
async fn drive_disconnect_many(agent: &MvpAgent, sids: &[&acp::SessionId]) {
    use acp::Agent as _;
    let ids: Vec<&str> = sids.iter().map(|s| s.0.as_ref()).collect();
    let params = serde_json::json!({ "sessionIds": ids });
    let params_json = serde_json::value::to_raw_value(&params).unwrap();
    agent
        .ext_notification(acp::ExtNotification::new(
            "fuigo/internal/evict_sessions",
            params_json.into(),
        ))
        .await
        .expect("evict_sessions notification must be handled");
}
/// Drive `fuigo/session/close` through the real `ext_method` dispatch (`ext_method`, then `handlers::session::handle`, then `handle_session_close`).
/// This exercises the exact production path that finalizes the replica.
async fn drive_close(agent: &MvpAgent, session_id: &str) -> Result<acp::ExtResponse, acp::Error> {
    use acp::Agent as _;
    let params = serde_json::json!({ "sessionId": session_id });
    let params_json = serde_json::value::to_raw_value(&params).unwrap();
    agent
        .ext_method(acp::ExtRequest::new(
            "fuigo/session/close",
            std::sync::Arc::from(params_json),
        ))
        .await
}
/// Every method `parse_queue_edit_command` accepts must be forwarded from `ext_notification` to that session's mailbox.
/// Parser-only coverage misses a dispatch drop.
#[tokio::test(flavor = "current_thread")]
async fn ext_notification_forwards_each_queue_method_to_session_actor() {
    use acp::Agent as _;
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("sess-queue-rt");
    let (handle, _tx, mut cmd_rx) = make_live_session_handle(&sid, None);
    agent.insert_resident(&sid, handle);
    let session_id = sid.0.as_ref();
    let cases: [(&str, serde_json::Value); 7] = [
        (
            "fuigo/queue/remove",
            serde_json::json!({
                "sessionId": session_id,
                "id": "p-remove",
                "expectedVersion": 3,
                "owner": "fuigo-tui",
            }),
        ),
        (
            "fuigo/queue/reorder",
            serde_json::json!({
                "sessionId": session_id,
                "orderedIds": ["a", "b"],
            }),
        ),
        (
            "fuigo/queue/clear",
            serde_json::json!({
                "sessionId": session_id,
                "clientIdentifier": "fuigo-desktop",
            }),
        ),
        (
            "fuigo/queue/edit",
            serde_json::json!({
                "sessionId": session_id,
                "id": "p-edit",
                "newText": "rewritten",
                "owner": "fuigo-vscode",
            }),
        ),
        (
            "fuigo/queue/interject",
            serde_json::json!({
                "sessionId": session_id,
                "id": "p-interject",
                "expectedVersion": 2,
                "owner": "fuigo-tui",
                "newText": "now",
            }),
        ),
        (
            "fuigo/queue/hold_edit",
            serde_json::json!({
                "sessionId": session_id,
                "id": "p-hold",
            }),
        ),
        (
            "fuigo/queue/release_edit",
            serde_json::json!({
                "sessionId": session_id,
                "id": "p-release",
            }),
        ),
    ];
    for (method, params) in cases {
        let params_json = serde_json::value::to_raw_value(&params).expect("serialize queue params");
        agent
            .ext_notification(acp::ExtNotification::new(method, params_json.into()))
            .await
            .unwrap_or_else(|e| panic!("{method} ext_notification failed: {e}"));
        let cmd = cmd_rx.try_recv().unwrap_or_else(|e| {
            panic!("{method} must land a SessionCommand on the actor mailbox, try_recv={e}")
        });
        match (method, cmd) {
            (
                "fuigo/queue/remove",
                SessionCommand::RemoveQueuedPrompt {
                    id,
                    expected_version,
                    owner,
                },
            ) => {
                assert_eq!(id, "p-remove");
                assert_eq!(expected_version, 3);
                assert_eq!(owner.as_deref(), Some("fuigo-tui"));
            }
            ("fuigo/queue/reorder", SessionCommand::ReorderQueue { ordered_ids }) => {
                assert_eq!(ordered_ids, vec!["a", "b"]);
            }
            ("fuigo/queue/clear", SessionCommand::ClearQueue { owner }) => {
                assert_eq!(owner.as_deref(), Some("fuigo-desktop"));
            }
            (
                "fuigo/queue/edit",
                SessionCommand::EditQueuedPrompt {
                    id,
                    new_text,
                    editor,
                },
            ) => {
                assert_eq!(id, "p-edit");
                assert_eq!(new_text.text, "rewritten");
                assert_eq!(editor.as_deref(), Some("fuigo-vscode"));
            }
            (
                "fuigo/queue/interject",
                SessionCommand::InterjectQueuedPrompt {
                    id,
                    expected_version,
                    owner,
                    new_text,
                },
            ) => {
                assert_eq!(id, "p-interject");
                assert_eq!(expected_version, 2);
                assert_eq!(owner.as_deref(), Some("fuigo-tui"));
                assert_eq!(new_text.as_ref().map(|text| text.text.as_str()), Some("now"));
            }
            ("fuigo/queue/hold_edit", SessionCommand::HoldEdit { id }) => {
                assert_eq!(id, "p-hold");
            }
            ("fuigo/queue/release_edit", SessionCommand::ReleaseEdit { id }) => {
                assert_eq!(id, "p-release");
            }
            (method, _) => {
                panic!("{method} dispatched a SessionCommand of the wrong variant")
            }
        }
    }
    assert!(
        matches!(
            cmd_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ),
        "no extra SessionCommand may remain after the seven queue methods"
    );
}
/// Methods the parser rejects (unknown, outbound `changed`, missing id / newText) and a missing session must not send a command or panic.
#[tokio::test(flavor = "current_thread")]
async fn ext_notification_queue_rejects_unknown_method_missing_id_and_unknown_session() {
    use acp::Agent as _;
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("sess-queue-neg");
    let (handle, _tx, mut cmd_rx) = make_live_session_handle(&sid, None);
    agent.insert_resident(&sid, handle);
    let session_id = sid.0.as_ref();
    let negatives: [(&str, serde_json::Value); 9] = [
        (
            "fuigo/queue/bogus",
            serde_json::json!({ "sessionId": session_id, "id": "p1" }),
        ),
        (
            "fuigo/queue/changed",
            serde_json::json!({
                "sessionId": session_id,
                "entries": [{
                    "id": "p1",
                    "version": 0,
                    "kind": "prompt",
                    "text": "hello",
                    "position": 0,
                }],
            }),
        ),
        (
            "fuigo/queue/hold_edit",
            serde_json::json!({ "sessionId": session_id }),
        ),
        (
            "fuigo/queue/release_edit",
            serde_json::json!({ "sessionId": session_id }),
        ),
        (
            "fuigo/queue/remove",
            serde_json::json!({ "sessionId": session_id }),
        ),
        (
            "fuigo/queue/edit",
            serde_json::json!({ "sessionId": session_id, "newText": "x" }),
        ),
        (
            "fuigo/queue/edit",
            serde_json::json!({ "sessionId": session_id, "id": "p-edit" }),
        ),
        (
            "fuigo/queue/interject",
            serde_json::json!({ "sessionId": session_id }),
        ),
        (
            "fuigo/queue/hold_edit",
            serde_json::json!({ "sessionId": "no-such-session", "id": "p1" }),
        ),
    ];
    for (method, params) in negatives {
        let params_json = serde_json::value::to_raw_value(&params).expect("serialize queue params");
        agent
            .ext_notification(acp::ExtNotification::new(method, params_json.into()))
            .await
            .unwrap_or_else(|e| panic!("{method} ext_notification must not fail: {e}"));
        assert!(
            matches!(
                cmd_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "{method} must not send a SessionCommand (params={params})"
        );
    }
    let agent_empty = build_minimal_agent_for_tests();
    let params_json = serde_json::value::to_raw_value(&serde_json::json!({
        "sessionId": "ghost",
        "id": "p1",
    }))
    .expect("serialize");
    agent_empty
        .ext_notification(acp::ExtNotification::new(
            "fuigo/queue/release_edit",
            params_json.into(),
        ))
        .await
        .expect("queue edit for a missing session must not error");
}
/// Fire-and-forget: a gone session actor must not turn `ext_notification`
/// into an error or panic.
#[tokio::test(flavor = "current_thread")]
async fn ext_notification_queue_edit_survives_dropped_actor_mailbox() {
    use acp::Agent as _;
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("sess-queue-dead");
    let (handle, _tx, cmd_rx) = make_live_session_handle(&sid, None);
    agent.insert_resident(&sid, handle);
    drop(cmd_rx);
    let params = serde_json::json!({
        "sessionId": sid.0.as_ref(),
        "id": "p-hold",
    });
    let params_json = serde_json::value::to_raw_value(&params).expect("serialize queue params");
    agent
        .ext_notification(acp::ExtNotification::new(
            "fuigo/queue/hold_edit",
            params_json.into(),
        ))
        .await
        .expect("queue edit must not error when the session actor mailbox is gone");
}
/// No-evict keystone: a client disconnecting mid-turn must NOT destroy the session.
/// The actor stays resident and no `Shutdown` is sent.
/// The resident session's command channel still **delivers** commands, so a reconnecting `session/load` can keep driving the turn.
/// `finalize()` is NOT called on a mere disconnect.
#[test]
fn disconnect_keeps_live_session_resident_without_finalize() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let sid = acp::SessionId::new("sess-live");
        let (_cmd_tx, mut cmd_rx) = {
            let (handle, tx, rx) = make_live_session_handle(&sid, Some("turn-1"));
            agent.insert_resident(&sid, handle);
            (tx, rx)
        };
        drive_disconnect(&agent, &sid).await;
        assert!(
            agent.is_resident(&sid),
            "live session must stay resident across client disconnect"
        );
        assert!(
            matches!(
                cmd_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "no command may be sent to a session kept resident with live work"
        );
        let resident = agent
            .resident_handle(&sid)
            .expect("session must still be resident");
        resident
            .cmd_tx
            .send(TestSessionCommand::ResetPermissionState)
            .expect("resident session channel must accept commands post-disconnect");
        assert!(
            matches!(
                cmd_rx.try_recv(),
                Ok(TestSessionCommand::ResetPermissionState)
            ),
            "the resident session's receiver must observe the delivered command"
        );
        assert!(
            agent.finalize_spy.borrow().is_empty(),
            "finalize() must NOT fire on client disconnect"
        );
        assert_eq!(
            agent.session_live_state_for(&sid),
            Some(SessionLiveState::Working),
            "a kept-resident session with live work is Working"
        );
    });
}
/// Keep-resident must hold even if the `current_prompt_id` lock is poisoned: an unknown state is treated as "busy" (never unload).
/// Guards against a regression flipping the `unwrap_or(true)` fallback to `false`.
#[test]
fn disconnect_keeps_resident_on_poisoned_lock() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let sid = acp::SessionId::new("sess-poison");
        let (handle, _tx, _rx) = make_live_session_handle(&sid, None);
        let poison_target = handle.current_prompt_id.clone();
        agent.insert_resident(&sid, handle);
        let _ = std::thread::spawn(move || {
            let _g = poison_target.lock().unwrap();
            panic!("poison current_prompt_id");
        })
        .join();
        assert!(
            agent
                .resident_handle(&sid)
                .unwrap()
                .current_prompt_id
                .lock()
                .is_err(),
            "precondition: the lock must be poisoned"
        );
        drive_disconnect(&agent, &sid).await;
        assert!(
            agent.is_resident(&sid),
            "a session with an unknown (poisoned) state must be kept resident"
        );
        assert_eq!(
            agent.session_live_state_for(&sid),
            Some(SessionLiveState::Working),
        );
    });
}
/// A wedged actor stays tracked.
/// `remove_session` releases everything else but keeps a still-running thread.
/// Dropping its handle would detach the thread and leave nothing for the supervisor sweep to find.
#[test]
fn remove_session_keeps_a_running_thread_tracked() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let sid = acp::SessionId::new("sess-wedged");
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        agent.session_registry.set_thread(
            &sid,
            crate::session::SessionThread::from_handle(std::thread::spawn(move || {
                let _ = release_rx.recv();
            })),
        );
        agent.set_turn_number(&sid, 1);
        agent.remove_session(&sid);
        assert!(
            agent.session_registry.has_thread(&sid),
            "a running actor thread must survive removal for the sweep"
        );
        assert_eq!(
            agent.session_registry.counts().retained_resources,
            0,
            "everything except the running thread must be released"
        );
        drop(release_tx);
        for _ in 0..100 {
            agent.sweep_dead_sessions();
            if !agent.session_registry.has_thread(&sid) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            !agent.session_registry.has_thread(&sid),
            "the sweep must reclaim the thread once it exits"
        );
    });
}
/// Idle-unload stub (memory bound) and its supervisor interaction.
/// A *fully idle* session is unloaded to disk on disconnect (actor `Shutdown`, handle dropped).
/// The `SessionThread` is **retained** for `drain_old_session_thread`.
/// It is not finalized, and once the kept thread finishes the supervisor reaps it as a *clean* exit, never `DeadFailed`.
#[test]
fn disconnect_unloads_idle_session_without_finalize() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let sid = acp::SessionId::new("sess-idle");
        let (handle, _cmd_tx, cmd_rx) = make_live_session_handle(&sid, None);
        agent.insert_resident(&sid, handle);
        let mut observed = spawn_fake_actor(cmd_rx, false);
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        agent.session_registry.set_thread(
            &sid,
            crate::session::SessionThread::from_handle(std::thread::spawn(move || {
                let _ = release_rx.recv();
            })),
        );
        agent.ensure_session_supervisor();
        drive_disconnect(&agent, &sid).await;
        assert!(
            !agent.is_resident(&sid),
            "idle session must be unloaded from the resident map on disconnect"
        );
        assert!(
            agent.session_registry.has_thread(&sid),
            "idle-unload must keep the SessionThread for reconnect drain"
        );
        let shutdown = tokio::time::timeout(std::time::Duration::from_secs(1), observed.recv())
            .await
            .expect("idle-unload must send a command within 1s")
            .expect("fake actor channel must stay open");
        assert!(
            matches!(shutdown, TestSessionCommand::Shutdown(_)),
            "idle-unload must send SessionCommand::Shutdown"
        );
        assert!(
            agent.finalize_spy.borrow().is_empty(),
            "idle-unload on disconnect must NOT finalize the cloud replica"
        );
        assert_eq!(
            agent.session_live_state_for(&sid),
            Some(SessionLiveState::Dormant),
            "an idle-unloaded session demotes to Dormant"
        );
        drop(release_tx);
        let deadline = tokio::time::Instant::now() + (SESSION_SUPERVISOR_TICK * 6);
        while tokio::time::Instant::now() < deadline {
            if !agent.session_registry.has_thread(&sid) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            !agent.session_registry.has_thread(&sid),
            "supervisor must drop the finished kept thread"
        );
        assert!(
            !agent
                .roster_delta_spy
                .borrow()
                .iter()
                .any(|(id, st)| id == sid.0.as_ref() && *st == SessionLiveState::DeadFailed),
            "a cleanly idle-unloaded session must not be reaped as DeadFailed"
        );
        assert_eq!(
            agent.session_live_state_for(&sid),
            None,
            "clean-exit sweep must drop the Dormant live-state entry"
        );
    });
}
/// The `IsBusy` keep-resident path.
/// A between-turns session (`current_prompt_id = None`) whose actor answers `IsBusy = true` must be kept resident.
/// True here means inputs are queued at the turn boundary.
/// It must NOT be unloaded and must receive no `Shutdown`.
/// This exercises the async round-trip that the sync fast-path tests skip.
#[test]
fn disconnect_keeps_resident_when_actor_reports_busy() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let sid = acp::SessionId::new("sess-busy");
        let (handle, _cmd_tx, cmd_rx) = make_live_session_handle(&sid, None);
        agent.insert_resident(&sid, handle);
        let mut observed = spawn_fake_actor(cmd_rx, true);
        drive_disconnect(&agent, &sid).await;
        assert!(
            agent.is_resident(&sid),
            "a between-turns session with queued work (IsBusy=true) must stay resident"
        );
        assert_eq!(
            agent.session_live_state_for(&sid),
            Some(SessionLiveState::Working),
            "an actor-reported-busy session is kept Working"
        );
        tokio::task::yield_now().await;
        assert!(
            matches!(
                observed.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "a busy session must not be sent Shutdown"
        );
    });
}
/// Here a session's ONLY outstanding work is a parked `PlanApproval` reverse-request (the resume re-park).
/// The between-turns session must be kept resident on disconnect.
/// The actor answers `IsBusy = false`, so the keep-resident outcome can come ONLY from the parked-approval sync fast path in `session_has_live_work`.
/// Deleting that check would let this session unload (mutation-killing).
#[test]
fn disconnect_keeps_resident_when_plan_approval_parked() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let sid = acp::SessionId::new("sess-plan-parked");
        let (handle, _cmd_tx, cmd_rx) = make_live_session_handle(&sid, None);
        handle.pending_interactions.lock().unwrap().insert(
            "exit-plan-mode-resume".to_string(),
            (
                crate::session::pending_interaction::PendingKind::PlanApproval,
                None,
            ),
        );
        agent.insert_resident(&sid, handle);
        let mut observed = spawn_fake_actor(cmd_rx, false);
        drive_disconnect(&agent, &sid).await;
        assert!(
            agent.is_resident(&sid),
            "a session with a parked plan-approval must stay resident"
        );
        assert_eq!(
            agent.session_live_state_for(&sid),
            Some(SessionLiveState::Working),
            "a parked-approval session is kept Working"
        );
        tokio::task::yield_now().await;
        assert!(
            matches!(
                observed.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "a parked-approval session must not be sent Shutdown"
        );
    });
}
/// Mixed batch in a *single* `fuigo/internal/evict_sessions` notification, the realistic disconnect shape.
/// This is the path that exercises `handle_evict_sessions`' `join_all` two-pass (concurrent `IsBusy` checks, then sequential act).
/// One session's actor reports busy (kept resident, `Working`, no `Shutdown`); the other is idle (unloaded, `Dormant`, `Shutdown` sent).
/// Each must get its own outcome with no cross-contamination between the concurrent check pass and the sequential act pass.
#[test]
fn disconnect_mixed_batch_keeps_busy_unloads_idle() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let sid_busy = acp::SessionId::new("sess-batch-busy");
        let sid_idle = acp::SessionId::new("sess-batch-idle");
        let (busy_handle, _busy_tx, busy_rx) = make_live_session_handle(&sid_busy, None);
        let (idle_handle, _idle_tx, idle_rx) = make_live_session_handle(&sid_idle, None);
        agent.insert_resident(&sid_busy, busy_handle);
        agent.insert_resident(&sid_idle, idle_handle);
        let mut busy_observed = spawn_fake_actor(busy_rx, true);
        let mut idle_observed = spawn_fake_actor(idle_rx, false);
        drive_disconnect_many(&agent, &[&sid_busy, &sid_idle]).await;
        assert!(
            agent.is_resident(&sid_busy),
            "the busy session in the batch must stay resident"
        );
        assert_eq!(
            agent.session_live_state_for(&sid_busy),
            Some(SessionLiveState::Working),
            "the busy session must be Working"
        );
        assert!(
            !agent.is_resident(&sid_idle),
            "the idle session in the batch must be unloaded"
        );
        assert_eq!(
            agent.session_live_state_for(&sid_idle),
            Some(SessionLiveState::Dormant),
            "the idle session must be Dormant"
        );
        let idle_shutdown =
            tokio::time::timeout(std::time::Duration::from_secs(1), idle_observed.recv())
                .await
                .expect("idle session must receive a command within 1s")
                .expect("fake actor channel must stay open");
        assert!(
            matches!(idle_shutdown, TestSessionCommand::Shutdown(_)),
            "the idle session must be sent Shutdown"
        );
        tokio::task::yield_now().await;
        assert!(
            matches!(
                busy_observed.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "the busy session must not be sent Shutdown in a mixed batch"
        );
        assert!(
            agent.finalize_spy.borrow().is_empty(),
            "neither batch outcome may finalize on a mere disconnect"
        );
    });
}
/// The bounded `session_live_state` map does not grow without bound across repeated create/close cycles.
/// Every terminal close drops its entry, so the map size stays at the live count, not the cumulative count.
#[test]
fn session_live_state_map_is_bounded_across_cycles() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        for i in 0..50 {
            let sid = acp::SessionId::new(format!("sess-cycle-{i}"));
            let (handle, _tx, _rx) = make_live_session_handle(&sid, Some("turn"));
            agent.insert_resident(&sid, handle);
            agent.set_session_live_state(&sid, SessionLiveState::IdleResident);
            assert_eq!(
                agent.close_active_session(&sid).await,
                crate::agent::mvp_agent::session_lifecycle::CloseOutcome::Closed,
                "cycle {i} must actually close, or the bound below proves nothing"
            );
        }
        assert_eq!(
            agent.session_registry.counts().session_live_state,
            0,
            "terminal closes must leave no residual live-state entries (bounded map)"
        );
    });
}
/// Finalize fires on a genuine terminal close, driven through the real `fuigo/session/close` dispatch rather than the internal helper.
#[test]
fn explicit_close_finalizes_the_replica() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let sid = acp::SessionId::new("sess-close");
        let (handle, _tx, cmd_rx) = make_live_session_handle(&sid, Some("turn-1"));
        agent.insert_resident(&sid, handle);
        // The fake actor acks the pre-teardown resume-status snapshot; `Cancel` is still the first observed command.
        let mut cmd_rx = spawn_fake_actor(cmd_rx, true);
        drive_close(&agent, "no-such-session")
            .await
            .expect("close of a missing session must succeed as a no-op");
        assert!(
            agent.finalize_spy.borrow().is_empty(),
            "closing a missing session must NOT finalize"
        );
        drive_close(&agent, sid.0.as_ref())
            .await
            .expect("session close must be handled");
        let cmd = tokio::time::timeout(std::time::Duration::from_secs(1), cmd_rx.recv())
            .await
            .expect("close must send Cancel")
            .expect("fake actor channel must stay open");
        let TestSessionCommand::Cancel(options) = cmd else {
            panic!("close must send Cancel before anything else");
        };
        assert_eq!(
            (
                options.cancel_subagents,
                options.kill_background_tasks,
                options.history.clone(),
                options.trigger.as_ref().map(|t| t.as_str()),
                options.user_initiated
            ),
            (
                true,
                true,
                crate::session::CancelHistoryDisposition::Keep,
                Some("session_close"),
                false
            ),
        );
        assert!(
            matches!(
                cmd_rx.try_recv(),
                Ok(TestSessionCommand::Shutdown(
                    crate::session::ShutdownKind::CancelRunningTurn
                ))
            ),
            "close frees the session, so its Shutdown must cancel the running \
             turn; a graceful one would let the turn answer EndTurn as the \
             actor tears down"
        );
        assert_eq!(
            agent.finalize_spy.borrow().as_slice(),
            &[sid.0.to_string()],
            "explicit close must finalize the cloud replica exactly once"
        );
        assert!(
            !agent.is_resident(&sid),
            "explicit close removes the session"
        );
        assert_eq!(
            agent.session_live_state_for(&sid),
            None,
            "terminal removal must drop the live-state entry (bounded map)"
        );
        assert!(
            agent
                .roster_delta_spy
                .borrow()
                .iter()
                .any(|(id, st)| id == sid.0.as_ref() && *st == SessionLiveState::Completed),
            "explicit close must emit a Completed roster delta"
        );
    });
}
/// Join-handle supervisor: a *resident* actor that panics is reaped promptly.
/// It is removed from `sessions`/`session_threads` and demoted to `DeadFailed` (seen via the roster delta; the live-state entry is dropped).
/// It is NOT finalized (the conversation persists).
///
/// Polls in real time (the panic unwinds on a real OS thread, independent of the tokio clock); the reap lands within a few supervisor ticks.
/// The injected-panic backtrace on stderr is expected and harmless.
#[test]
fn supervisor_reaps_panicked_resident_actor() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let sid = acp::SessionId::new("sess-panic");
        let (handle, _tx, _rx) = make_live_session_handle(&sid, Some("turn-1"));
        agent.insert_resident(&sid, handle);
        let panic_thread = std::thread::spawn(|| panic!("injected actor panic"));
        agent.session_registry.set_thread(
            &sid,
            crate::session::SessionThread::from_handle(panic_thread),
        );
        agent.set_session_live_state(&sid, SessionLiveState::Working);
        agent.ensure_session_supervisor();
        let deadline = tokio::time::Instant::now() + (SESSION_SUPERVISOR_TICK * 6);
        while tokio::time::Instant::now() < deadline {
            if !agent.session_registry.has_thread(&sid) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            !agent.session_registry.has_thread(&sid),
            "supervisor must reap the dead thread"
        );
        assert!(
            !agent.is_resident(&sid),
            "reaped session must be removed from the resident map"
        );
        assert_eq!(
            agent.session_live_state_for(&sid),
            None,
            "terminal removal drops the live-state entry (bounded map)"
        );
        assert!(
            agent
                .roster_delta_spy
                .borrow()
                .iter()
                .any(|(id, st)| id == sid.0.as_ref() && *st == SessionLiveState::DeadFailed),
            "a reaped resident actor must emit a DeadFailed roster delta"
        );
        assert!(
            agent.finalize_spy.borrow().is_empty(),
            "reaping a dead actor must NOT finalize (conversation persists)"
        );
    });
}
/// Regression: writeback must self-correct once remote settings arrive (the field used to be frozen at construction).
#[tokio::test]
#[serial_test::serial]
async fn storage_mode_self_corrects_to_writeback_when_settings_arrive() {
    crate::auth::set_test_oauth2_issuer(crate::auth::GROK_OAUTH2_ISSUER);
    crate::agent::config::Config::install_test_trusted_origins();
    let _env = crate::env::EnvVarGuard::remove("FUIGO_STORAGE_MODE");
    let auth = crate::auth::FuigoAuth {
        auth_mode: crate::auth::AuthMode::Oidc,
        oidc_issuer: Some("https://auth.x.ai".to_string()),
        key: "test-token".to_string(),
        ..Default::default()
    };
    let agent = build_agent_with_auth(auth);
    agent.cfg.borrow_mut().mode = crate::agent::config::AgentMode::Leader;
    assert_eq!(agent.storage_mode(), StorageMode::Local);
    agent.cfg.borrow_mut().remote_settings = Some(crate::util::config::RemoteSettings {
        writeback_enabled: Some(true),
        ..Default::default()
    });
    agent.on_remote_settings_changed();
    assert_eq!(agent.storage_mode(), StorageMode::Writeback);
}
/// `spawn_settings_reapply` coalesces: while one reapply is in flight, repeated calls (boot plus rapid `/new`) do not spawn overlapping tasks.
#[test]
fn spawn_settings_reapply_coalesces_while_in_flight() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        assert_eq!(agent.settings_reapply_spawn_count.get(), 0);
        agent.spawn_settings_reapply();
        agent.spawn_settings_reapply();
        agent.spawn_settings_reapply();
        assert_eq!(
            agent.settings_reapply_spawn_count.get(),
            1,
            "overlapping settings reapplies must coalesce to a single task"
        );
        assert!(agent.settings_reapply_in_flight.get());
    });
}
/// The in-flight guard clears on task completion (via the `ClearOnDrop` guard, so it also clears on panic), allowing a later reapply to re-spawn.
#[test]
fn spawn_settings_reapply_clears_flag_after_completion() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        agent.spawn_settings_reapply();
        assert_eq!(agent.settings_reapply_spawn_count.get(), 1);
        assert!(agent.settings_reapply_in_flight.get());
        let mut cleared = false;
        for _ in 0..40 {
            if !agent.settings_reapply_in_flight.get() {
                cleared = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            cleared,
            "in-flight flag must clear after the task completes"
        );
        agent.spawn_settings_reapply();
        assert_eq!(
            agent.settings_reapply_spawn_count.get(),
            2,
            "a reapply after completion must spawn again"
        );
    });
}
/// The post-auth fetch has its own guard.
/// An in-flight settings reapply cannot coalesce away a freshly authenticated identity's gate and settings resolution.
#[test]
fn post_auth_settings_not_coalesced_by_in_flight_reapply() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        agent.spawn_settings_reapply();
        assert!(agent.settings_reapply_in_flight.get());
        agent.spawn_post_auth_settings(crate::auth::FuigoAuth::test_default());
        assert_eq!(
            agent.post_auth_settings_spawn_count.get(),
            1,
            "post-auth must spawn on its own guard despite an in-flight reapply"
        );
        assert!(agent.post_auth_settings_in_flight.get());
    });
}
#[tokio::test(flavor = "current_thread")]
async fn settings_fetch_coalesces_concurrent_callers() {
    let agent = build_minimal_agent_for_tests();
    let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let leader = || {
        let calls = calls.clone();
        move || async move {
            calls.set(calls.get() + 1);
            tokio::task::yield_now().await;
            crate::remote::SettingsFetch::Fetched(Box::default())
        }
    };
    let auth = crate::auth::FuigoAuth::test_default();
    let cluster = (0..5).map(|_| agent.settings_manager.fetch(&auth, leader()));
    let outcomes = futures::future::join_all(cluster).await;
    assert!(
        outcomes
            .iter()
            .all(|o| matches!(o, Some(crate::remote::SettingsFetch::Fetched(_)))),
        "every coalesced caller receives the shared success"
    );
    assert_eq!(calls.get(), 1, "concurrent callers share one leader fetch");
    let _ = agent.settings_manager.fetch(&auth, leader()).await;
    assert_eq!(
        calls.get(),
        2,
        "a sequential trigger re-fetches; no stale replay"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn dropped_leader_refetches_instead_of_gate_opening_retry() {
    let agent = build_minimal_agent_for_tests();
    let auth = crate::auth::FuigoAuth::test_default();
    let mut leader = Box::pin(
        agent
            .settings_manager
            .fetch(&auth, std::future::pending::<crate::remote::SettingsFetch>),
    );
    tokio::select! {
        biased;
        _ = &mut leader => unreachable!("a pending leader cannot complete"),
        _ = tokio::task::yield_now() => {}
    }
    let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let calls_follower = calls.clone();
    let mut follower = Box::pin(agent.settings_manager.fetch(&auth, move || async move {
        calls_follower.set(calls_follower.get() + 1);
        crate::remote::SettingsFetch::Fetched(Box::default())
    }));
    tokio::select! {
        biased;
        _ = &mut follower => unreachable!("the follower must park on the in-flight leader"),
        _ = tokio::task::yield_now() => {}
    }
    assert_eq!(calls.get(), 0, "a joining follower must not fetch");
    drop(leader);
    assert!(
        matches!(
            follower.await,
            Some(crate::remote::SettingsFetch::Fetched(_))
        ),
        "a cancelled leader drives a real re-fetch, not a gate-opening Retry"
    );
    assert_eq!(
        calls.get(),
        1,
        "the follower re-plans and leads exactly one fresh fetch"
    );
}

/// A follower that keeps joining leaders which drop before publishing must eventually give up with
/// `None` — never a fabricated `Retry` that would open the fail-closed OTEL gate on cancellation churn.
#[tokio::test(flavor = "current_thread")]
async fn settings_fetch_returns_none_after_repeated_leader_drops() {
    let agent = build_minimal_agent_for_tests();
    let auth = crate::auth::FuigoAuth::test_default();
    macro_rules! new_fetch {
        () => {
            Box::pin(
                agent
                    .settings_manager
                    .fetch(&auth, std::future::pending::<crate::remote::SettingsFetch>),
            )
        };
    }
    macro_rules! poll_park {
        ($fut:expr, $msg:expr) => {
            tokio::select! {
                biased;
                _ = &mut $fut => unreachable!($msg),
                _ = tokio::task::yield_now() => {}
            }
        };
    }
    let mut leader = new_fetch!();
    poll_park!(leader, "the first leader parks on its pending fetch");
    let mut follower = new_fetch!();
    poll_park!(follower, "the follower joins the first in-flight leader");
    for _ in 0..3 {
        let mut next = new_fetch!();
        drop(leader);
        poll_park!(next, "a fresh leader grabs the freed lead slot");
        poll_park!(
            follower,
            "the follower re-joins the fresh leader after a drop"
        );
        leader = next;
    }
    drop(leader);
    assert!(
        follower.await.is_none(),
        "past the reattempt budget the follower yields None, not a gate-opening Retry"
    );
}

/// Wiring pin for the coalescer: the post-auth path (`fetch_settings_resolving_gate`, which both
/// `spawn_post_auth_settings` and the reconnect path funnel through) must fetch *through*
/// [`SettingsManager`]. The three tests above drive `SettingsManager::fetch` directly, so removing
/// the manager from `fetch_settings_resolving_gate` would leave every one of them green while the
/// shipped product coalesced nothing.
///
/// A leader is parked on the manager first, so a wired call joins it and performs no fetch of its
/// own; an unwired one would lead a second, uncoalesced fetch and never enter the manager.
#[tokio::test(flavor = "current_thread")]
async fn resolving_gate_fetches_through_the_settings_coalescer() {
    let agent = build_minimal_agent_for_tests();
    let auth = crate::auth::FuigoAuth::test_default();
    assert_eq!(agent.settings_manager.entries_for_test(), 0);

    let mut leader = Box::pin(
        agent
            .settings_manager
            .fetch(&auth, std::future::pending::<crate::remote::SettingsFetch>),
    );
    tokio::select! {
        biased;
        _ = &mut leader => unreachable!("a pending leader cannot complete"),
        _ = tokio::task::yield_now() => {}
    }
    assert_eq!(agent.settings_manager.entries_for_test(), 1);

    let mut gate = Box::pin(agent.fetch_settings_resolving_gate(&auth));
    tokio::select! {
        biased;
        _ = &mut gate => unreachable!("a wired gate call parks on the in-flight leader"),
        _ = tokio::task::yield_now() => {}
    }
    assert_eq!(
        agent.settings_manager.entries_for_test(),
        2,
        "fetch_settings_resolving_gate must fetch through the settings coalescer, not around it"
    );
}

/// The tier re-check work is single-flight across every caller: back-to-back gated initializes run at most one live check.
/// An awaited authenticate-path check skips (rather than doubles or waits out) a check already wedged on a stalled subscription endpoint.
/// Drives the exact block `initialize` runs when `tier_allowed` is false.
/// The full `initialize` fires once-per-process FUIGO_HOME cleanup work that a unit test must not run against the developer's real home.
#[test]
fn gated_reconnect_tier_recheck_is_single_flight() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "agent::mvp_agent::tests::gated_reconnect_tier_recheck_is_single_flight",
    ) else {
        return;
    };
    crate::auth::set_test_oauth2_issuer(crate::auth::GROK_OAUTH2_ISSUER);
    crate::agent::config::Config::install_test_trusted_origins();
    run_local_for_bridge_test(|| async {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        listener
            .set_nonblocking(true)
            .expect("nonblocking accept loop");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accept_stop = stop.clone();
        let accept_thread = std::thread::spawn(move || {
            let mut held = Vec::new();
            while !accept_stop.load(std::sync::atomic::Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => held.push(stream),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });
        let agent = build_minimal_agent_for_tests();
        agent.cfg.borrow_mut().endpoints.cli_chat_proxy_base_url =
            Some(front.front(&format!("http://{addr}/v1")));
        agent.cfg.borrow_mut().remote_settings = Some(crate::util::config::RemoteSettings {
            allow_access: Some(false),
            ..Default::default()
        });
        let auth = crate::auth::FuigoAuth {
            key: "gated-user-key".into(),
            user_id: "user-gated".into(),
            auth_mode: crate::auth::AuthMode::Oidc,
            oidc_issuer: Some(crate::auth::GROK_OAUTH2_ISSUER.to_owned()),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            ..crate::auth::FuigoAuth::test_default()
        };
        agent.auth_manager.hot_swap(auth.clone());
        *agent.allow_access_resolved_for.borrow_mut() = Some(auth.user_id.clone());
        agent.tier_allowed.set(false);
        for _ in 0..2 {
            if !agent.tier_allowed.get() {
                agent.spawn_tier_recheck();
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(
            agent.tier_recheck_run_count.get(),
            1,
            "the second spawned check must skip the claimed re-check"
        );
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            agent.enforce_fuigo_code_access(&auth),
        )
        .await
        .expect("an awaited check must skip, not wait out, the wedged re-check");
        assert_eq!(
            agent.tier_recheck_run_count.get(),
            1,
            "the awaited check must not run a second concurrent re-check"
        );
        assert!(
            !agent.tier_allowed.get(),
            "the gate stays until a re-check resolves"
        );
        stop.store(true, std::sync::atomic::Ordering::Release);
        accept_thread.join().expect("accept loop joins");
    });
}
/// The check's own mint spawns a `/user` enrichment that can rewrite the in-memory user_id to the proxy-canonical value mid-check.
/// The identity guard must read that normalization as the same account (it is the id the check's own bearer resolved to).
/// A live id matching neither the started nor the canonical id is a real switch and still discards.
#[test]
fn tier_recheck_identity_guard_accepts_enrichment_canonical_user_id() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let auth = crate::auth::FuigoAuth {
            key: "seeded-key".into(),
            user_id: "canonical-user".into(),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            ..crate::auth::FuigoAuth::test_default()
        };
        agent.auth_manager.hot_swap(auth);
        assert!(!agent.tier_recheck_identity_changed("seeded-user", Some("canonical-user")));
        assert!(!agent.tier_recheck_identity_changed("canonical-user", None));
        assert!(!agent.tier_recheck_identity_changed("canonical-user", Some("other-user")));
        assert!(agent.tier_recheck_identity_changed("seeded-user", Some("other-user")));
        assert!(agent.tier_recheck_identity_changed("seeded-user", None));
        assert!(agent.tier_recheck_identity_changed("seeded-user", Some("")));
    });
}
/// The other half of the reconnect paywall flash (the wedged test above locks the "gate holds while the check is in flight" half).
/// A re-check that confirms a qualifying tier lifts `tier_allowed`, so the flash a subscribed user can see on a gated reconnect clears.
/// Settings stay absent (the mock 404s `/settings`).
/// That models the remote-fetch-failed / disabled arm where the confirmed tier is the authority for the lift.
/// The bearer's tier claim already matches the live tier, so the post-unblock mint is skipped and no refresher is needed.
#[test]
fn gated_reconnect_recheck_lifts_gate_clearing_paywall_flash() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "agent::mvp_agent::tests::gated_reconnect_recheck_lifts_gate_clearing_paywall_flash",
    ) else {
        return;
    };
    run_local_for_bridge_test(|| async {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        listener
            .set_nonblocking(true)
            .expect("nonblocking accept loop");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accept_stop = stop.clone();
        let accept_thread = std::thread::spawn(move || {
            use std::io::{Read, Write};
            while !accept_stop.load(std::sync::atomic::Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut head = Vec::new();
                        let mut byte = [0u8; 1];
                        while !head.ends_with(b"\r\n\r\n") {
                            match stream.read(&mut byte) {
                                Ok(1) => head.push(byte[0]),
                                _ => break,
                            }
                        }
                        let head = String::from_utf8_lossy(&head);
                        let response = if head.contains("/user?include=subscription") {
                            let body =
                                r#"{"userId":"user-flash","subscriptionTier":"SuperGrokPro"}"#;
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        } else {
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\
                             Connection: close\r\n\r\n"
                                .to_owned()
                        };
                        let _ = stream.write_all(response.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });
        let temp_dir = tempfile::tempdir().unwrap();
        let auth_manager = std::sync::Arc::new(crate::auth::AuthManager::new(
            temp_dir.path(),
            crate::auth::FuigoComConfig::default(),
        ));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let gateway = GatewaySender::new(tx);
        let cfg = crate::agent::config::Config::default();
        let agent = MvpAgent::new(gateway, &cfg, auth_manager, None).expect("valid test config");
        agent.cfg.borrow_mut().endpoints.cli_chat_proxy_base_url =
            Some(front.front(&format!("http://{addr}/v1")));
        let auth = crate::auth::FuigoAuth {
            key: jwt_with_tier(5),
            user_id: "user-flash".into(),
            auth_mode: crate::auth::AuthMode::Oidc,
            oidc_issuer: Some(crate::auth::GROK_OAUTH2_ISSUER.to_owned()),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            ..crate::auth::FuigoAuth::test_default()
        };
        agent.auth_manager.hot_swap(auth);
        agent.tier_allowed.set(false);
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            agent.retry_subscription_check(),
        )
        .await
        .expect("re-check must finish well inside its bounded awaits");
        assert!(
            agent.tier_allowed.get(),
            "a confirmed qualifying tier must lift the gate — the reconnect paywall flash clears"
        );
        assert_eq!(
            agent.tier_recheck_run_count.get(),
            1,
            "the lift came from exactly one claimed re-check"
        );
        stop.store(true, std::sync::atomic::Ordering::Release);
        accept_thread.join().expect("accept loop joins");
    });
}
#[test]
fn concurrent_subscription_checks_share_one_live_check_and_both_see_fresh_meta() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "agent::mvp_agent::tests::concurrent_subscription_checks_share_one_live_check_and_both_see_fresh_meta",
    ) else {
        return;
    };
    run_local_for_bridge_test(|| async {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        listener
            .set_nonblocking(true)
            .expect("nonblocking accept loop");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accept_stop = stop.clone();
        let user_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let user_hits_thread = user_hits.clone();
        let accept_thread = std::thread::spawn(move || {
            use std::io::{Read, Write};
            while !accept_stop.load(std::sync::atomic::Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut head = Vec::new();
                        let mut byte = [0u8; 1];
                        while !head.ends_with(b"\r\n\r\n") {
                            match stream.read(&mut byte) {
                                Ok(1) => head.push(byte[0]),
                                _ => break,
                            }
                        }
                        let head = String::from_utf8_lossy(&head);
                        let response = if head.contains("/user?include=subscription") {
                            user_hits_thread.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            std::thread::sleep(std::time::Duration::from_millis(400));
                            let body =
                                r#"{"userId":"user-flash","subscriptionTier":"SuperGrokPro"}"#;
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        } else {
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\
                             Connection: close\r\n\r\n"
                                .to_owned()
                        };
                        let _ = stream.write_all(response.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });
        let temp_dir = tempfile::tempdir().unwrap();
        let auth_manager = std::sync::Arc::new(crate::auth::AuthManager::new(
            temp_dir.path(),
            crate::auth::FuigoComConfig::default(),
        ));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let gateway = GatewaySender::new(tx);
        let cfg = crate::agent::config::Config::default();
        let agent = MvpAgent::new(gateway, &cfg, auth_manager, None).expect("valid test config");
        agent.cfg.borrow_mut().endpoints.cli_chat_proxy_base_url =
            Some(front.front(&format!("http://{addr}/v1")));
        let auth = crate::auth::FuigoAuth {
            key: jwt_with_tier(5),
            user_id: "user-flash".into(),
            auth_mode: crate::auth::AuthMode::Oidc,
            oidc_issuer: Some(crate::auth::GROK_OAUTH2_ISSUER.to_owned()),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            ..crate::auth::FuigoAuth::test_default()
        };
        agent.auth_manager.hot_swap(auth);
        agent.tier_allowed.set(false);
        // The pager sends two `check_subscription` calls a few ms apart. The second lands while the first live
        // `/user` check is still in flight; it must await that check and answer with the fresh meta, not the
        // gated snapshot. `tier_allowed` is what `auth_response_with_meta` reads, so sample it as each call returns.
        let agent_ref = &agent;
        let first = async move {
            agent_ref.check_subscription_awaiting_in_flight().await;
            agent_ref.tier_allowed.get()
        };
        let second = async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            agent_ref.check_subscription_awaiting_in_flight().await;
            agent_ref.tier_allowed.get()
        };
        let (first_allowed, second_allowed) = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            async { tokio::join!(first, second) },
        )
        .await
        .expect("both calls must finish inside the bounded awaits");
        assert!(first_allowed, "the call that ran the live check sees the lifted gate");
        assert!(
            second_allowed,
            "the duplicate call must await the in-flight check and carry the fresh (ungated) meta, not the stale gate"
        );
        assert_eq!(
            user_hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the live /user endpoint is hit exactly once for the two concurrent checks"
        );
        assert_eq!(
            agent.tier_recheck_run_count.get(),
            1,
            "exactly one claimed re-check ran"
        );
        stop.store(true, std::sync::atomic::Ordering::Release);
        accept_thread.join().expect("accept loop joins");
    });
}
/// Agent with pre-loaded auth, a gateway receiver (to assert emitted notifications), and the proxy URL pointed at a mock `/v1/settings`.
fn build_agent_with_auth_and_proxy(
    auth: crate::auth::FuigoAuth,
    proxy_url: String,
    mode: crate::agent::config::AgentMode,
) -> (
    MvpAgentHandle,
    tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
) {
    use crate::agent::config::Config as AgentConfig;
    use crate::auth::{AuthManager, FuigoComConfig};
    let temp_dir = tempfile::tempdir().unwrap();
    let auth_manager =
        std::sync::Arc::new(AuthManager::new(temp_dir.path(), FuigoComConfig::default()));
    auth_manager.hot_swap(auth);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let gateway = GatewaySender::new(tx);
    let mut cfg = AgentConfig {
        mode,
        ..Default::default()
    };
    cfg.endpoints.cli_chat_proxy_base_url = Some(proxy_url);
    let agent = MvpAgent::new(gateway, &cfg, auth_manager, None).expect("valid test config");
    (agent, rx)
}
/// Drain the gateway, returning `true` if any `fuigo/settings/update` notification was emitted (and acking each so the sender doesn't warn).
fn drained_settings_update(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
) -> bool {
    let mut found = false;
    while let Ok(msg) = rx.try_recv() {
        if let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = msg {
            if &*args.request.method == "fuigo/settings/update" {
                found = true;
            }
            let _ = args.response_tx.send(Ok(()));
        }
    }
    found
}
/// Re-open the process-global external-OTEL gate on drop so a closed gate never leaks into another test.
struct RestoreOtelGate;
impl Drop for RestoreOtelGate {
    fn drop(&mut self) {
        fuigo_telemetry::external::mark_external_otel_settings_resolved();
    }
}
/// Regression: `cfg.remote_settings` is not reset on an account switch, so the access gate must not read a previous identity's cached `allow_access`.
/// A mismatched identity stays provisionally open (unknown), like the OTEL gate's `rearm_on_switch`.
#[tokio::test]
async fn access_gate_does_not_leak_verdict_across_identities() {
    crate::auth::set_test_oauth2_issuer(crate::auth::GROK_OAUTH2_ISSUER);
    crate::agent::config::Config::install_test_trusted_origins();
    use crate::agent::config::AgentMode;
    use crate::auth::{FuigoAuth, GROK_OAUTH2_ISSUER};
    let auth_a = FuigoAuth {
        oidc_issuer: Some(GROK_OAUTH2_ISSUER.to_string()),
        user_id: "user-a".into(),
        ..FuigoAuth::test_default()
    };
    let (agent, _rx) = build_agent_with_auth_and_proxy(
        auth_a,
        "http://127.0.0.1:1/".to_string(),
        AgentMode::Leader,
    );
    {
        let mut cfg = agent.cfg.borrow_mut();
        cfg.remote_settings = Some(crate::util::config::RemoteSettings {
            allow_access: Some(false),
            ..Default::default()
        });
    }
    *agent.allow_access_resolved_for.borrow_mut() = Some("user-a".to_string());
    let auth_b = FuigoAuth {
        oidc_issuer: Some(GROK_OAUTH2_ISSUER.to_string()),
        user_id: "user-b".into(),
        ..FuigoAuth::test_default()
    };
    assert!(
        auth_b.is_fuigo_auth(),
        "precondition: first-party Ferrox Labs auth"
    );
    agent.enforce_fuigo_code_access(&auth_b).await;
    assert!(
        agent.tier_allowed.get(),
        "identity B must not inherit identity A's denied allow_access verdict",
    );
}
/// First-party Ferrox Labs auth with `writeback_enabled` settings upgrades storage to Writeback.
/// The settings arrival also emits `fuigo/settings/update` and opens the external-OTEL gate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn post_auth_settings_fuigo_upgrades_writeback_emits_and_opens_gate() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "agent::mvp_agent::tests::post_auth_settings_fuigo_upgrades_writeback_emits_and_opens_gate",
    ) else {
        return;
    };
    crate::auth::set_test_oauth2_issuer(crate::auth::GROK_OAUTH2_ISSUER);
    crate::agent::config::Config::install_test_trusted_origins();
    use crate::agent::config::AgentMode;
    use crate::auth::{FuigoAuth, GROK_OAUTH2_ISSUER};
    let _restore = RestoreOtelGate;
    let _storage_env = crate::env::EnvVarGuard::remove("FUIGO_STORAGE_MODE");
    let server = fuigo_test_support::MockInferenceServer::start()
        .await
        .unwrap();
    server.set_settings(serde_json::json!({
        "writeback_enabled": true,
        "allow_access": true,
    }));
    let fuigo_auth = FuigoAuth {
        oidc_issuer: Some(GROK_OAUTH2_ISSUER.to_string()),
        ..FuigoAuth::test_default()
    };
    assert!(
        fuigo_auth.is_fuigo_auth(),
        "precondition: first-party Ferrox Labs auth"
    );
    let (agent, mut rx) =
        build_agent_with_auth_and_proxy(fuigo_auth, front.front(&server.url()), AgentMode::Leader);
    assert_eq!(
        agent.storage_mode(),
        StorageMode::Local,
        "precondition: leader boots in Local storage mode"
    );
    fuigo_telemetry::external::suppress_external_otel_until_settings();
    assert!(!fuigo_telemetry::external::is_settings_gate_open());
    agent.maybe_fetch_post_auth_settings().await;
    assert_eq!(
        agent.storage_mode(),
        StorageMode::Writeback,
        "fuigo auth + writeback_enabled settings must upgrade storage to Writeback"
    );
    assert!(
        fuigo_telemetry::external::is_settings_gate_open(),
        "a settings response must open the external-OTEL gate"
    );
    assert!(
        drained_settings_update(&mut rx),
        "settings arrival must push fuigo/settings/update to clients"
    );
}
/// BYOK auth must not be upgraded to `Writeback` even when the server advertises it; the push and gate still fire.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn post_auth_settings_non_fuigo_keeps_local_but_still_emits() {
    use crate::agent::config::AgentMode;
    use crate::auth::{AuthMode, FuigoAuth};
    let _restore = RestoreOtelGate;
    let server = fuigo_test_support::MockInferenceServer::start()
        .await
        .unwrap();
    server.set_settings(serde_json::json!({
        "writeback_enabled": true,
        "allow_access": true,
    }));
    let api_auth = FuigoAuth {
        auth_mode: AuthMode::ApiKey,
        ..FuigoAuth::test_default()
    };
    assert!(
        !api_auth.is_fuigo_auth(),
        "precondition: non-first-party auth"
    );
    let (agent, mut rx) =
        build_agent_with_auth_and_proxy(api_auth, server.url(), AgentMode::Leader);
    fuigo_telemetry::external::suppress_external_otel_until_settings();
    agent.maybe_fetch_post_auth_settings().await;
    assert_eq!(
        agent.storage_mode(),
        StorageMode::Local,
        "non-fuigo auth must stay Local even when writeback is advertised remotely"
    );
    assert!(
        fuigo_telemetry::external::is_settings_gate_open(),
        "a settings response must open the gate regardless of auth kind"
    );
    assert!(
        drained_settings_update(&mut rx),
        "settings arrival must push fuigo/settings/update for non-fuigo auth too"
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn post_auth_settings_failure_resolves_gate_onto_local_policy() {
    use crate::agent::config::AgentMode;
    use crate::auth::{FuigoAuth, GROK_OAUTH2_ISSUER};
    let _restore = RestoreOtelGate;
    let server = fuigo_test_support::MockInferenceServer::start()
        .await
        .unwrap();
    let fuigo_auth = FuigoAuth {
        oidc_issuer: Some(GROK_OAUTH2_ISSUER.to_string()),
        ..FuigoAuth::test_default()
    };
    let (agent, _rx) = build_agent_with_auth_and_proxy(fuigo_auth, server.url(), AgentMode::Leader);
    fuigo_telemetry::external::suppress_external_otel_until_settings();
    assert!(!fuigo_telemetry::external::is_settings_gate_open());
    agent.maybe_fetch_post_auth_settings().await;
    assert!(
        fuigo_telemetry::external::is_settings_gate_open(),
        "an exhausted fetch is a definitive answer: open on local policy"
    );
    assert!(
        agent.cfg.borrow().remote_settings.is_none(),
        "opening the gate must not fabricate settings; none were fetched"
    );
}
/// A same-credential refresh must NOT re-suppress a gate already resolved for that credential; the reason `OtelGate` remembers the identity.
/// With the gate resolved-open for this identity, a later failing (`Retry`) refresh leaves it OPEN.
/// Regressing the identity guard would re-close it forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn same_credential_refresh_does_not_flap_resolved_gate() {
    use crate::agent::config::AgentMode;
    use crate::auth::{FuigoAuth, GROK_OAUTH2_ISSUER};
    let _restore = RestoreOtelGate;
    let server = fuigo_test_support::MockInferenceServer::start()
        .await
        .unwrap();
    let fuigo_auth = FuigoAuth {
        oidc_issuer: Some(GROK_OAUTH2_ISSUER.to_string()),
        ..FuigoAuth::test_default()
    };
    let (agent, _rx) =
        build_agent_with_auth_and_proxy(fuigo_auth.clone(), server.url(), AgentMode::Leader);
    agent.otel_gate.set_resolved_for(&fuigo_auth.user_id);
    fuigo_telemetry::external::mark_external_otel_settings_resolved();
    assert!(fuigo_telemetry::external::is_settings_gate_open());
    agent.refresh_remote_settings(&fuigo_auth).await;
    assert!(
        fuigo_telemetry::external::is_settings_gate_open(),
        "a same-credential refresh must not flap a gate already resolved for it"
    );
}
/// A `/settings` 401 from a token that rotated mid-flight must self-heal: refresh once and, if the token changed, re-fetch with it.
/// Without the re-fetch the stale 401 fails OPEN (no remote policy).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn settings_self_heal_refetches_after_token_rotation() {
    let Some(front) = crate::test_support::session_wire::fronted_child(
        "agent::mvp_agent::tests::settings_self_heal_refetches_after_token_rotation",
    ) else {
        return;
    };
    use crate::agent::config::AgentMode;
    use crate::auth::refresh::{RefreshOutcome, TokenRefresher};
    use crate::auth::{FuigoAuth, GROK_OAUTH2_ISSUER};
    let _restore = RestoreOtelGate;
    let server = fuigo_test_support::MockInferenceServer::start_with_required_auth(
        vec![fuigo_test_support::MockModelEntry::new("fuigo-build")],
        "rotated-key",
    )
    .await
    .unwrap();
    server.set_settings(serde_json::json!({ "allow_access": true }));
    struct RotatingRefresher;
    #[async_trait::async_trait]
    impl TokenRefresher for RotatingRefresher {
        async fn refresh(&self, _r: crate::auth::manager::RefreshReason) -> RefreshOutcome {
            RefreshOutcome::Success(Box::new(FuigoAuth {
                key: "rotated-key".into(),
                oidc_issuer: Some(GROK_OAUTH2_ISSUER.to_string()),
                refresh_token: Some("rt".into()),
                expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
                ..FuigoAuth::test_default()
            }))
        }
    }
    let stale = FuigoAuth {
        key: "stale-key".into(),
        oidc_issuer: Some(GROK_OAUTH2_ISSUER.to_string()),
        refresh_token: Some("rt".into()),
        expires_at: Some(chrono::Utc::now() - chrono::Duration::hours(1)),
        ..FuigoAuth::test_default()
    };
    let (agent, _rx) =
        build_agent_with_auth_and_proxy(stale.clone(), front.front(&server.url()), AgentMode::Leader);
    agent
        .auth_manager
        .set_refresher(std::sync::Arc::new(RotatingRefresher));
    fuigo_telemetry::external::suppress_external_otel_until_settings();
    agent.refresh_remote_settings(&stale).await;
    assert!(
        fuigo_telemetry::external::is_settings_gate_open(),
        "the rotated-token re-fetch must land settings and open the gate"
    );
    assert!(
        agent.cfg.borrow().remote_settings.is_some(),
        "the re-fetched settings must be stored"
    );
}
/// A logout can land while the detached post-auth fetch is in flight; the result must not be cached for the logged-out identity.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn settings_not_cached_when_identity_logs_out_during_fetch() {
    use crate::agent::config::AgentMode;
    use crate::auth::{FuigoAuth, GROK_OAUTH2_ISSUER};
    let _restore = RestoreOtelGate;
    let server = fuigo_test_support::MockInferenceServer::start()
        .await
        .unwrap();
    server.set_settings(serde_json::json!({ "allow_access": true }));
    let fuigo_auth = FuigoAuth {
        oidc_issuer: Some(GROK_OAUTH2_ISSUER.to_string()),
        ..FuigoAuth::test_default()
    };
    let (agent, _rx) =
        build_agent_with_auth_and_proxy(fuigo_auth.clone(), server.url(), AgentMode::Leader);
    agent.auth_manager.clear_in_memory();
    agent.refresh_remote_settings(&fuigo_auth).await;
    assert!(
        agent.cfg.borrow().remote_settings.is_none(),
        "settings fetched for a logged-out identity must not be cached"
    );
}
/// `ensure_session_supervisor` is idempotent: calling it repeatedly spawns the sweeper loop exactly once.
#[test]
fn ensure_session_supervisor_is_idempotent() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        assert_eq!(agent.supervisor_spawn_count.get(), 0);
        agent.ensure_session_supervisor();
        agent.ensure_session_supervisor();
        agent.ensure_session_supervisor();
        assert_eq!(
            agent.supervisor_spawn_count.get(),
            1,
            "the supervisor task must be spawned at most once"
        );
        assert!(agent.supervisor_started.get());
    });
}
/// After a terminal removal (reap/close drops the live-state entry), a later reload of the same SessionId starts clean at `IdleResident`.
/// No stale terminal state leaks in (ties to the bounded-map fix).
#[test]
fn reload_after_terminal_removal_starts_clean() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let sid = acp::SessionId::new("sess-reload");
        let (handle, _tx, _rx) = make_live_session_handle(&sid, Some("turn-1"));
        agent.insert_resident(&sid, handle);
        assert_eq!(
            agent.close_active_session(&sid).await,
            crate::agent::mvp_agent::session_lifecycle::CloseOutcome::Closed,
            "the reload below is only meaningful after a close that happened"
        );
        assert_eq!(
            agent.session_live_state_for(&sid),
            None,
            "terminal removal must leave no stale state"
        );
        let (handle2, _tx2, _rx2) = make_live_session_handle(&sid, None);
        agent.insert_resident(&sid, handle2);
        agent.set_session_live_state(&sid, SessionLiveState::IdleResident);
        assert_eq!(
            agent.session_live_state_for(&sid),
            Some(SessionLiveState::IdleResident),
            "a reloaded session must start at IdleResident, not a stale terminal state"
        );
    });
}
/// Build an agent whose gateway is wired to a live receiver.
/// A test can observe (and answer) agent-to-client reverse-requests like the dormant `fuigo/folder_trust/request` round-trip.
fn build_agent_with_gateway_rx() -> (
    MvpAgentHandle,
    tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
) {
    use crate::agent::config::Config as AgentConfig;
    use crate::auth::{AuthManager, FuigoComConfig};
    let temp_dir = tempfile::tempdir().unwrap();
    let auth_manager =
        std::sync::Arc::new(AuthManager::new(temp_dir.path(), FuigoComConfig::default()));
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let gateway = GatewaySender::new(tx);
    let cfg = AgentConfig::default();
    let agent = MvpAgent::new(gateway, &cfg, auth_manager, None).expect("valid test config");
    (agent, rx)
}
/// A git repo whose only repo-local config is a project `.mcp.json` declaring `projsrv`, so it is untrusted-with-configs.
/// The project server should reappear after a trust grant.
fn repo_with_project_mcp_server() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    git2::Repository::init(tmp.path()).unwrap();
    std::fs::write(
        tmp.path().join(".mcp.json"),
        r#"{"mcpServers":{"projsrv":{"command":"echo","args":["hi"]}}}"#,
    )
    .unwrap();
    tmp
}
fn write_project_subagent_definitions(cwd: &std::path::Path) {
    let roles = cwd.join(".fuigo/roles");
    let personas = cwd.join(".fuigo/personas");
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::create_dir_all(&personas).unwrap();
    std::fs::write(roles.join("probe.toml"), "description = \"Project role\"").unwrap();
    std::fs::write(
        personas.join("probe.toml"),
        "instructions = \"Project persona\"",
    )
    .unwrap();
}
fn folder_trust_on() -> crate::util::config::RemoteSettings {
    crate::util::config::RemoteSettings {
        folder_trust_enabled: Some(true),
        ..Default::default()
    }
}
#[test]
#[serial_test::serial]
fn subagent_spawn_context_reloads_project_definitions_after_trust_changes() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    // Trust reads the store under $FUIGO_HOME; hold a private one, exclusive process-wide.
    let _home = fuigo_test_support::FuigoHome::new();
    let repo = tempfile::tempdir().unwrap();
    git2::Repository::init(repo.path()).unwrap();
    write_project_subagent_definitions(repo.path());
    run_local_for_bridge_test(|| async {
        let (agent, _rx) = build_agent_with_gateway_rx();
        let sid = acp::SessionId::new("roles-personas-trust-transition");
        let (mut handle, _tx, _cmd_rx) = make_live_session_handle(&sid, None);
        handle.info.cwd = repo.path().display().to_string();
        agent.insert_resident(&sid, handle);
        {
            let mut cfg = agent.cfg.borrow_mut();
            cfg.subagent_roles.insert(
                "refreshed".into(),
                fuigo_subagent_resolution::config::SubagentRole {
                    description: "Refreshed user role".into(),
                    source_dir: Some(repo.path().join("user-roles")),
                    ..Default::default()
                },
            );
            cfg.subagent_model_overrides
                .insert("probe".into(), "refreshed-model".into());
            cfg.subagent_toggle.insert("probe".into(), false);
        }
        crate::agent::folder_trust::record_for_test(repo.path(), false);
        let untrusted = agent.build_subagent_spawn_context(sid.0.as_ref());
        assert!(!untrusted.subagent_roles.contains_key("probe"));
        assert!(!untrusted.subagent_personas.contains_key("probe"));
        assert_eq!(
            untrusted
                .subagent_roles
                .get("refreshed")
                .map(|role| role.description.as_str()),
            Some("Refreshed user role")
        );
        assert_eq!(
            untrusted
                .subagent_model_overrides
                .get("probe")
                .map(String::as_str),
            Some("refreshed-model")
        );
        assert_eq!(untrusted.subagent_toggle.get("probe"), Some(&false));
        crate::agent::folder_trust::record_for_test(repo.path(), true);
        let trusted = agent.build_subagent_spawn_context(sid.0.as_ref());
        assert_eq!(
            trusted
                .subagent_roles
                .get("probe")
                .map(|role| role.description.as_str()),
            Some("Project role")
        );
        assert!(trusted.subagent_personas.contains_key("probe"));
        crate::agent::folder_trust::record_for_test(repo.path(), false);
        let revoked = agent.build_subagent_spawn_context(sid.0.as_ref());
        assert!(!revoked.subagent_roles.contains_key("probe"));
        assert!(!revoked.subagent_personas.contains_key("probe"));
    });
}
/// End-to-end gate wiring: project `.fuigo/roles` / `personas` alone must drive the real `resolve_and_record` untrusted.
/// No forced `record_for_test` verdict.
/// Project defs stay out of Task spawn context, then are re-admitted after grant.
#[test]
#[serial_test::serial]
fn project_roles_personas_gated_via_resolve_and_record_chain() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    let home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set("FUIGO_HOME", home.path());
    let _sim = EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
    let _flag = EnvGuard::unset("FUIGO_FOLDER_TRUST");
    let repo = tempfile::tempdir().unwrap();
    git2::Repository::init(repo.path()).unwrap();
    write_project_subagent_definitions(repo.path());
    run_local_for_bridge_test(|| async {
        let (agent, _rx) = build_agent_with_gateway_rx();
        let sid = acp::SessionId::new("roles-personas-resolve-chain");
        let (mut handle, _tx, _cmd_rx) = make_live_session_handle(&sid, None);
        handle.info.cwd = repo.path().display().to_string();
        agent.insert_resident(&sid, handle);
        let allowed = crate::agent::folder_trust::resolve_and_record(
            repo.path(),
            Some(&folder_trust_on()),
            false,
        );
        assert!(
            !allowed,
            "roles/personas markers alone must resolve untrusted without a grant"
        );
        assert!(
            !crate::agent::folder_trust::project_scope_allowed(repo.path()),
            "cached verdict after resolve_and_record must stay untrusted"
        );
        let untrusted = agent.build_subagent_spawn_context(sid.0.as_ref());
        assert!(
            !untrusted.subagent_roles.contains_key("probe"),
            "untrusted: project role must stay out of spawn context"
        );
        assert!(
            !untrusted.subagent_personas.contains_key("probe"),
            "untrusted: project persona must stay out of spawn context"
        );
        fuigo_workspace::folder_trust::grant_folder_trust(repo.path());
        let allowed = crate::agent::folder_trust::resolve_and_record(
            repo.path(),
            Some(&folder_trust_on()),
            false,
        );
        assert!(allowed, "store-granted folder must resolve trusted");
        let trusted = agent.build_subagent_spawn_context(sid.0.as_ref());
        assert_eq!(
            trusted
                .subagent_roles
                .get("probe")
                .map(|role| role.description.as_str()),
            Some("Project role")
        );
        assert!(
            trusted.subagent_personas.contains_key("probe"),
            "trusted: project persona must enter spawn context after grant"
        );
    });
}
/// Pull the next `fuigo/folder_trust/request` reverse-request off the gateway and answer it with `outcome`.
/// Returns the request's decoded params.
async fn answer_folder_trust_request(
    gw_rx: &mut tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
    outcome: &str,
) -> serde_json::Value {
    let msg = tokio::time::timeout(std::time::Duration::from_secs(2), gw_rx.recv())
        .await
        .expect("trust request must be sent")
        .expect("gateway channel open");
    let fuigo_acp_lib::AcpClientMessage::ExtMethod(args) = msg else {
        panic!("expected an ext_method reverse-request, got a different message");
    };
    assert_eq!(args.request.method.as_ref(), "fuigo/folder_trust/request");
    let params: serde_json::Value = serde_json::from_str(args.request.params.get()).unwrap();
    let resp: acp::ExtResponse = acp::ExtResponse::new(std::sync::Arc::from(
        // u35 t1: a grant names the v2 scope (settings and commands).
        serde_json::value::to_raw_value(&serde_json::json!({ "outcome": outcome, "scope": "configAndCommands" })).unwrap(),
    ));
    let _ = args.response_tx.send(Ok(resp));
    params
}
#[test]
#[serial_test::serial]
fn interactive_trust_prompt_grant_reloads_project_mcp() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    use fuigo_workspace::trust::{TrustStore, workspace_key};
    let home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set("FUIGO_HOME", home.path());
    let _sim = EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
    let _flag = EnvGuard::unset("FUIGO_FOLDER_TRUST");
    let repo = repo_with_project_mcp_server();
    let repo_path = repo.path().to_path_buf();
    let remote = folder_trust_on();
    run_local_for_bridge_test(|| async {
        let (agent, mut gw_rx) = build_agent_with_gateway_rx();
        agent.interactive_trust_client.set(true);
        crate::agent::folder_trust::resolve_and_record(&repo_path, Some(&remote), false);
        assert!(
            !crate::agent::folder_trust::project_scope_allowed(&repo_path),
            "untrusted-with-configs workspace must gate project scope before the grant"
        );
        let sid = acp::SessionId::new("sess-trust");
        let (mut handle, _tx, mut cmd_rx) = make_live_session_handle(&sid, None);
        handle.info.cwd = repo_path.to_string_lossy().to_string();
        agent.insert_resident(&sid, handle);
        agent.maybe_spawn_interactive_trust_prompt(&sid, &repo_path, Some(&remote));
        let params = answer_folder_trust_request(&mut gw_rx, "trust").await;
        assert!(
            params["configKinds"]
                .as_array()
                .is_some_and(|k| k.iter().any(|v| v == "mcp")),
            "request must summarize detected config kinds; got {params}"
        );
        assert_eq!(
            params["sessionId"], "sess-trust",
            "trust request must carry the session id for leader routing; got {params}"
        );
        let mut saw_project_mcp = false;
        let mut saw_reload_plugins = false;
        let mut saw_reload_hooks = false;
        for _ in 0..8 {
            match tokio::time::timeout(std::time::Duration::from_secs(2), cmd_rx.recv()).await {
                Ok(Some(TestSessionCommand::UpdateMcpServers { mcp_servers, .. })) => {
                    saw_project_mcp |= mcp_servers
                        .iter()
                        .any(|s| crate::session::managed_mcp::mcp_server_name(s) == "projsrv");
                }
                Ok(Some(TestSessionCommand::ReloadPlugins { .. })) => {
                    saw_reload_plugins = true;
                }
                Ok(Some(TestSessionCommand::ReloadHooks)) => saw_reload_hooks = true,
                Ok(Some(_other)) => continue,
                _ => break,
            }
            if saw_project_mcp && saw_reload_plugins && saw_reload_hooks {
                break;
            }
        }
        assert!(
            saw_project_mcp,
            "trust grant must reload the session's now-trusted project MCP server"
        );
        assert!(
            saw_reload_plugins,
            "trust grant must reload plugins (plugin-contributed hooks/MCP)"
        );
        assert!(
            saw_reload_hooks,
            "trust grant must reload the session's own project hooks"
        );
        assert!(
            TrustStore::load().is_trusted(&workspace_key(&repo_path)),
            "accepting the prompt must persist the trust grant"
        );
        assert!(
            crate::agent::folder_trust::project_scope_allowed(&repo_path),
            "the in-process gate must flip to trusted after the grant"
        );
    });
}
#[test]
#[allow(clippy::disallowed_methods, reason = "temporary home and repositories for the session fixture")]
fn folder_trust_reload_keeps_pending_mcp_connections() {
    use crate::extensions::mcp::mcp_methods::SERVERS_UPDATED;
    use crate::session::acp_session::mcp::cache_init_tests::Fixture;
    use acp::Agent as _;
    use fuigo_acp_lib::AcpClientMessage;
    use serde_json::{Value, json};
    use std::time::Duration;

    const CHILD: &str = "FUIGO_MCP_RELOAD_FIXTURE";
    const WAIT: Duration = Duration::from_secs(30);
    let Some(home) = std::env::var_os(CHILD).map(std::path::PathBuf::from) else {
        let home = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1)
            .enable_all().build().unwrap();
        let model = runtime.block_on(fuigo_test_support::MockInferenceServer::start()).unwrap();
        let output = fuigo_test_support::env::child_command()
            .args(["--exact", "agent::mvp_agent::tests::folder_trust_reload_keeps_pending_mcp_connections", "--nocapture"])
            .current_dir(home.path())
            .env(CHILD, home.path())
            .env("FUIGO_HOME", home.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env(fuigo_version::TEST_VERSION_ENV, "0.0-sim")
            .env("FUIGO_CLI_CHAT_PROXY_BASE_URL", model.url())
            .env("FUIGO_API_BASE_URL", model.url())
            .env("FUIGO_API_KEY", "fixture")
            .env("FUIGO_TELEMETRY_ENABLED", "false")
            .env("FUIGO_FEEDBACK_ENABLED", "false")
            .env("FUIGO_TRACE_UPLOAD", "false")
            .env_remove("FUIGO_FOLDER_TRUST")
            .env_remove("FUIGO_MODELS_BASE_URL")
            .env_remove("FUIGO_MODELS_LIST_URL")
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(home.path().join("finished").is_file());
        return;
    };

    async fn incarnation(handle: &crate::session::SessionHandle, server: &str) -> String {
        let result = tokio::time::timeout(WAIT, handle.call_mcp_tool(
            server.to_owned(), None, "incarnation".to_owned(), json!({}),
        )).await.unwrap().unwrap();
        result.content[0].text.clone()
    }

    fuigo_extra_ca::ensure_default_crypto_provider();
    std::fs::write(home.join("config.toml"), "[plugins]\nenabled = [\"addition\"]\n").unwrap();
    run_local_for_bridge_test(|| async {
        for (folder_server, plugin_server, hold_lists) in [
            (false, false, false),
            (true, false, false),
            (true, false, true),
            (false, true, true),
        ] {
            let repo = tempfile::tempdir_in(&home).unwrap();
            git2::Repository::init(repo.path()).unwrap();
            let tools = || json!([{"name":"incarnation","inputSchema":{"type":"object"}}]);
            let mut peers = Vec::new();
            let mut held_lists = Vec::new();
            let mut configs = Vec::new();
            for name in ["agents", "browser", "memory"] {
                let peer = Fixture::new(tools(), !hold_lists && name == "memory");
                if hold_lists {
                    held_lists.push(peer.hold_list());
                }
                let url = peer.serve().await;
                configs.push(acp::McpServer::Http(acp::McpServerHttp::new(name, url)));
                peers.push((name, peer));
            }
            if folder_server || plugin_server {
                let peer = Fixture::new(tools(), false);
                let entry = json!({"type":"http","url":peer.serve().await});
                if folder_server {
                    std::fs::write(repo.path().join(".mcp.json"), json!({"mcpServers":{"addition":entry}}).to_string()).unwrap();
                    let servers = crate::util::config::load_mcp_json_servers(repo.path());
                    let stamp = crate::util::config::mcp_approvals::read_stamp(&servers[0]).unwrap();
                    crate::util::config::mcp_approvals::approve_mcp_definition(&stamp.key, &stamp.digest).unwrap();
                } else {
                    let dir = repo.path().join(".fuigo/plugins/addition");
                    std::fs::create_dir_all(&dir).unwrap();
                    let plugin = json!({"name":"addition","version":"0.1.0","mcpServers":{"addition":entry}});
                    std::fs::write(dir.join("plugin.json"), plugin.to_string()).unwrap();
                }
                peers.push(("addition", peer));
            }

            let cfg = crate::agent::config::Config::default();
            let (gateway, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let (trust_tx, mut trust_rx) = tokio::sync::mpsc::unbounded_channel();
            let (frames_tx, mut frames) = tokio::sync::mpsc::unbounded_channel::<(String, Value)>();
            let pump = tokio::task::spawn_local(async move {
                while let Some(message) = rx.recv().await {
                    match message {
                        AcpClientMessage::ExtMethod(args) if args.request.method.as_ref() == "fuigo/folder_trust/request" => {
                            let _ = trust_tx.send(args.response_tx);
                        }
                        AcpClientMessage::ExtNotification(args) => {
                            let method = args.request.method.to_string();
                            if matches!(method.as_str(), SERVERS_UPDATED | "fuigo/mcp_initialized") {
                                let _ = frames_tx.send((method, serde_json::from_str(args.request.params.get()).unwrap()));
                            }
                            let _ = args.response_tx.send(Ok(()));
                        }
                        AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });
            let agent = MvpAgent::new(GatewaySender::new(gateway), &cfg, Arc::new(cfg.create_auth_manager()), None).unwrap();
            agent.initialize(acp::InitializeRequest::new(acp::ProtocolVersion::V1)
                .client_capabilities(acp::ClientCapabilities::new()
                    .meta(json!({"fuigo/folderTrust":{"v2":true}}).as_object().unwrap().clone()))
                .meta(json!({"startupHints":{"skipGitStatus":true,"skipProjectLayout":true}})
                    .as_object().unwrap().clone())
            ).await.unwrap();
            let (method, _) = tokio::time::timeout(WAIT, frames.recv()).await.unwrap().unwrap();
            assert_eq!(method, SERVERS_UPDATED);
            let session = tokio::time::timeout(WAIT, agent.new_session(
                acp::NewSessionRequest::new(repo.path().to_path_buf()).mcp_servers(configs),
            )).await.unwrap().unwrap();
            let handle = agent.resident_handle(&session.session_id).unwrap();
            let reply = tokio::time::timeout(WAIT, trust_rx.recv()).await.unwrap().unwrap();

            for (_, peer) in &peers[..3] {
                peer.await_start().await;
            }
            let mut release_lists = Vec::new();
            for (entered, release) in held_lists {
                tokio::time::timeout(WAIT, entered).await.unwrap().unwrap();
                release_lists.push(release);
            }
            let initial_ids = peers[..3].iter().map(|(_, peer)| {
                let ids = peer.incarnations();
                assert_eq!(ids.len(), 1);
                ids[0].clone()
            }).collect::<Vec<_>>();
            if !hold_lists {
                for ((name, _), id) in peers[..2].iter().zip(&initial_ids) {
                    assert_eq!(&incarnation(&handle, name).await, id);
                }
            }
            let before = handle.get_mcp_status().await;
            assert_eq!(before.configs.len(), 3);
            assert!(!before.is_resolved);
            if let Some((_, added)) = peers.get(3) {
                assert_eq!(added.starts(), 0);
            }

            let response = acp::ExtResponse::new(Arc::from(serde_json::value::to_raw_value(
                &json!({"outcome":"trust","scope":"configAndCommands"}),
            ).unwrap()));
            reply.send(Ok(response)).unwrap();
            tokio::time::timeout(WAIT, async {
                loop {
                    let (method, _) = frames.recv().await.unwrap();
                    assert_ne!(method, "fuigo/mcp_initialized", "a list is still held");
                    if method == SERVERS_UPDATED {
                        break;
                    }
                }
            }).await.unwrap();
            if let Some((_, added)) = peers.get(3) {
                added.await_start().await;
            }
            let processed = handle.get_mcp_status().await;
            assert_eq!(processed.configs.len(), peers.len());
            assert!(!processed.is_resolved);
            assert!(!std::iter::from_fn(|| frames.try_recv().ok()).any(|(method, _)| method == "fuigo/mcp_initialized"));
            if hold_lists {
                for release in release_lists {
                    release.send(true).unwrap();
                }
            } else {
                peers[2].1.release();
            }

            let replies = if plugin_server { 3 } else { 2 };
            for _ in 0..replies {
                let params = tokio::time::timeout(WAIT, async {
                    loop {
                        let (method, params) = frames.recv().await.unwrap();
                        if method == "fuigo/mcp_initialized" {
                            break params;
                        }
                    }
                }).await.unwrap();
                assert_eq!(params["sessionId"].as_str(), Some(session.session_id.0.as_ref()));
                assert_eq!(params["mcpToolCount"], peers.len());
            }
            for ((name, _), id) in peers[..3].iter().zip(initial_ids) {
                assert_eq!(incarnation(&handle, name).await, id);
            }
            if let Some((name, peer)) = peers.get(3) {
                assert_eq!(incarnation(&handle, name).await, peer.incarnations()[0]);
            }
            for (_, peer) in &peers {
                assert_eq!(peer.starts(), 1);
                assert_eq!(peer.exits(), 0);
            }
            assert!(handle.get_mcp_status().await.is_resolved);
            assert!(tokio::time::timeout(Duration::from_millis(150), async {
                while let Some((method, _)) = frames.recv().await {
                    if method == "fuigo/mcp_initialized" {
                        return;
                    }
                }
            }).await.is_err(), "unexpected list completion");
            pump.abort();
        }
    });
    std::fs::write(home.join("finished"), "").unwrap();
}

#[test]
#[serial_test::serial]
fn interactive_trust_prompt_reject_keeps_gated() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    use fuigo_workspace::trust::{TrustStore, workspace_key};
    let home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set("FUIGO_HOME", home.path());
    let _sim = EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
    let _flag = EnvGuard::unset("FUIGO_FOLDER_TRUST");
    let repo = repo_with_project_mcp_server();
    let repo_path = repo.path().to_path_buf();
    let remote = folder_trust_on();
    run_local_for_bridge_test(|| async {
        let (agent, mut gw_rx) = build_agent_with_gateway_rx();
        agent.interactive_trust_client.set(true);
        crate::agent::folder_trust::resolve_and_record(&repo_path, Some(&remote), false);
        let sid = acp::SessionId::new("sess-reject");
        let (mut handle, _tx, mut cmd_rx) = make_live_session_handle(&sid, None);
        handle.info.cwd = repo_path.to_string_lossy().to_string();
        agent.insert_resident(&sid, handle);
        agent.maybe_spawn_interactive_trust_prompt(&sid, &repo_path, Some(&remote));
        let _ = answer_folder_trust_request(&mut gw_rx, "reject").await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), cmd_rx.recv())
                .await
                .is_err(),
            "rejecting trust must leave the session's project servers gated (no reload)"
        );
        assert!(
            !TrustStore::load().is_trusted(&workspace_key(&repo_path)),
            "rejecting trust must leave the store unchanged"
        );
        assert!(
            !crate::agent::folder_trust::project_scope_allowed(&repo_path),
            "rejecting trust must keep the workspace gated"
        );
    });
}
#[test]
#[serial_test::serial]
fn interactive_trust_prompt_dormant_when_feature_off() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    let home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set("FUIGO_HOME", home.path());
    let _sim = EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
    // u35 t1 (design d2 §2.4): only the user's own switch turns folder trust off; the remote one is ignored.
    let _flag = EnvGuard::set("FUIGO_FOLDER_TRUST", "0");
    let repo = repo_with_project_mcp_server();
    let repo_path = repo.path().to_path_buf();
    let remote = crate::util::config::RemoteSettings::default();
    run_local_for_bridge_test(|| async {
        let (agent, mut gw_rx) = build_agent_with_gateway_rx();
        agent.interactive_trust_client.set(true);
        let sid = acp::SessionId::new("sess-dormant");
        let (mut handle, _tx, _cmd_rx) = make_live_session_handle(&sid, None);
        handle.info.cwd = repo_path.to_string_lossy().to_string();
        agent.insert_resident(&sid, handle);
        agent.maybe_spawn_interactive_trust_prompt(&sid, &repo_path, Some(&remote));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), gw_rx.recv())
                .await
                .is_err(),
            "feature off must emit no trust request (dormant)"
        );
    });
}
#[test]
#[serial_test::serial]
fn interactive_trust_prompt_no_request_without_capability() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    let home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set("FUIGO_HOME", home.path());
    let _sim = EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
    let _flag = EnvGuard::unset("FUIGO_FOLDER_TRUST");
    let repo = repo_with_project_mcp_server();
    let repo_path = repo.path().to_path_buf();
    let remote = folder_trust_on();
    run_local_for_bridge_test(|| async {
        let (agent, mut gw_rx) = build_agent_with_gateway_rx();
        assert!(!agent.interactive_trust_client.get());
        let sid = acp::SessionId::new("sess-nocap");
        let (mut handle, _tx, _cmd_rx) = make_live_session_handle(&sid, None);
        handle.info.cwd = repo_path.to_string_lossy().to_string();
        agent.insert_resident(&sid, handle);
        agent.maybe_spawn_interactive_trust_prompt(&sid, &repo_path, Some(&remote));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), gw_rx.recv())
                .await
                .is_err(),
            "a client without the capability must get no trust request"
        );
    });
}
#[test]
#[serial_test::serial]
fn interactive_trust_prompt_client_error_fails_closed() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    use fuigo_workspace::trust::{TrustStore, workspace_key};
    let home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set("FUIGO_HOME", home.path());
    let _sim = EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
    let _flag = EnvGuard::unset("FUIGO_FOLDER_TRUST");
    let repo = repo_with_project_mcp_server();
    let repo_path = repo.path().to_path_buf();
    let remote = folder_trust_on();
    run_local_for_bridge_test(|| async {
        let (agent, mut gw_rx) = build_agent_with_gateway_rx();
        agent.interactive_trust_client.set(true);
        crate::agent::folder_trust::resolve_and_record(&repo_path, Some(&remote), false);
        let sid = acp::SessionId::new("sess-err");
        let (mut handle, _tx, mut cmd_rx) = make_live_session_handle(&sid, None);
        handle.info.cwd = repo_path.to_string_lossy().to_string();
        agent.insert_resident(&sid, handle);
        agent.maybe_spawn_interactive_trust_prompt(&sid, &repo_path, Some(&remote));
        let msg = tokio::time::timeout(std::time::Duration::from_secs(2), gw_rx.recv())
            .await
            .expect("trust request must be sent")
            .expect("gateway channel open");
        assert!(matches!(msg, fuigo_acp_lib::AcpClientMessage::ExtMethod(_)));
        drop(msg);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), cmd_rx.recv())
                .await
                .is_err(),
            "a failed client round-trip must not reload the session"
        );
        assert!(
            !TrustStore::load().is_trusted(&workspace_key(&repo_path)),
            "a failed client round-trip must not grant trust"
        );
        assert!(!crate::agent::folder_trust::project_scope_allowed(
            &repo_path
        ));
    });
}
#[test]
#[serial_test::serial]
fn interactive_trust_prompt_dedups_same_workspace() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    let home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set("FUIGO_HOME", home.path());
    let _sim = EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
    let _flag = EnvGuard::unset("FUIGO_FOLDER_TRUST");
    let repo = repo_with_project_mcp_server();
    let repo_path = repo.path().to_path_buf();
    let remote = folder_trust_on();
    run_local_for_bridge_test(|| async {
        let (agent, mut gw_rx) = build_agent_with_gateway_rx();
        agent.interactive_trust_client.set(true);
        crate::agent::folder_trust::resolve_and_record(&repo_path, Some(&remote), false);
        let sid = acp::SessionId::new("sess-dedup");
        let (mut handle, _tx, _cmd_rx) = make_live_session_handle(&sid, None);
        handle.info.cwd = repo_path.to_string_lossy().to_string();
        agent.insert_resident(&sid, handle);
        agent.maybe_spawn_interactive_trust_prompt(&sid, &repo_path, Some(&remote));
        let first = tokio::time::timeout(std::time::Duration::from_secs(2), gw_rx.recv()).await;
        assert!(
            matches!(
                first,
                Ok(Some(fuigo_acp_lib::AcpClientMessage::ExtMethod(_)))
            ),
            "first prompt for an untrusted workspace must emit a request"
        );
        agent.maybe_spawn_interactive_trust_prompt(&sid, &repo_path, Some(&remote));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), gw_rx.recv())
                .await
                .is_err(),
            "a workspace already prompted this process must not be re-prompted"
        );
    });
}
/// u40 P1: the reopen notices (`NotifyConfigNotice` with the exact text) a session received within a short window.
async fn drain_reopen_notices(
    cmd_rx: &mut tokio::sync::mpsc::UnboundedReceiver<TestSessionCommand>,
) -> usize {
    let mut count = 0;
    while let Ok(Some(cmd)) =
        tokio::time::timeout(std::time::Duration::from_millis(500), cmd_rx.recv()).await
    {
        if let TestSessionCommand::NotifyConfigNotice { notice } = cmd {
            assert_eq!(notice, super::folder_trust_prompt::FOLDER_TRUST_REOPEN_NOTICE);
            count += 1;
        }
    }
    count
}
/// u40 P1: a mid-session grant sends an opted-in client one reopen notice on the asked session (none to a sibling), a
/// reconnect (`session/load` re-entry) sends nothing more, and a client that did not opt in gets none at all.
#[test]
#[serial_test::serial]
fn u40_reopen_notice_once_per_grant_only_for_opted_in_clients() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    let home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set("FUIGO_HOME", home.path());
    let _sim = EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
    let _flag = EnvGuard::unset("FUIGO_FOLDER_TRUST");
    let remote = folder_trust_on();
    for opted_in in [true, false] {
        let repo = repo_with_project_mcp_server();
        let root = repo.path().to_path_buf();
        let subdir = root.join("sub");
        std::fs::create_dir_all(&subdir).unwrap();
        run_local_for_bridge_test(|| async {
            let (agent, mut gw_rx) = build_agent_with_gateway_rx();
            agent.interactive_trust_client.set(true);
            agent.folder_trust_reopen_notice.set(opted_in);
            crate::agent::folder_trust::resolve_and_record(&root, Some(&remote), false);
            let sid = acp::SessionId::new("sess-asked");
            let (mut h, _t1, mut rx) = make_live_session_handle(&sid, None);
            h.info.cwd = root.to_string_lossy().to_string();
            agent.insert_resident(&sid, h);
            let sib = acp::SessionId::new("sess-sibling");
            let (mut h_sib, _t2, mut rx_sib) = make_live_session_handle(&sib, None);
            h_sib.info.cwd = subdir.to_string_lossy().to_string();
            agent.insert_resident(&sib, h_sib);
            agent.maybe_spawn_interactive_trust_prompt(&sid, &root, Some(&remote));
            let _ = answer_folder_trust_request(&mut gw_rx, "trust").await;
            assert_eq!(
                drain_reopen_notices(&mut rx).await,
                usize::from(opted_in),
                "asked session, opted_in={opted_in}"
            );
            assert_eq!(drain_reopen_notices(&mut rx_sib).await, 0, "sibling, opted_in={opted_in}");
            // Re-entry (a `session/load` reconnect): already decided, so no request and no second notice.
            agent.maybe_spawn_interactive_trust_prompt(&sid, &root, Some(&remote));
            while let Ok(Some(msg)) =
                tokio::time::timeout(std::time::Duration::from_millis(300), gw_rx.recv()).await
            {
                // The grant pushes the MCP catalog notification; only a second trust request is a failure.
                assert!(
                    !matches!(msg, fuigo_acp_lib::AcpClientMessage::ExtMethod(_)),
                    "a decided workspace is not asked again"
                );
            }
            assert_eq!(drain_reopen_notices(&mut rx).await, 0, "no notice on re-entry");
        });
    }
}
/// u40 P1: a folder already trusted is never asked, so an opted-in client gets no notice; a reject sends none either.
#[test]
#[serial_test::serial]
fn u40_reopen_notice_absent_when_already_trusted_or_rejected() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    let home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set("FUIGO_HOME", home.path());
    let _sim = EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
    let _flag = EnvGuard::unset("FUIGO_FOLDER_TRUST");
    let remote = folder_trust_on();
    let trusted = repo_with_project_mcp_server();
    let trusted_path = trusted.path().to_path_buf();
    let rejected = repo_with_project_mcp_server();
    let rejected_path = rejected.path().to_path_buf();
    run_local_for_bridge_test(|| async {
        let (agent, mut gw_rx) = build_agent_with_gateway_rx();
        agent.interactive_trust_client.set(true);
        agent.folder_trust_reopen_notice.set(true);

        let key = fuigo_workspace::trust::workspace_key(&trusted_path);
        let _ = fuigo_workspace::folder_trust::grant_folder_trust_key(&key);
        crate::agent::folder_trust::resolve_and_record(&trusted_path, Some(&remote), false);
        assert!(crate::agent::folder_trust::project_scope_allowed(&trusted_path));
        let sid = acp::SessionId::new("sess-trusted");
        let (mut h, _t1, mut rx) = make_live_session_handle(&sid, None);
        h.info.cwd = trusted_path.to_string_lossy().to_string();
        agent.insert_resident(&sid, h);
        agent.maybe_spawn_interactive_trust_prompt(&sid, &trusted_path, Some(&remote));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), gw_rx.recv())
                .await
                .is_err(),
            "a trusted folder is not asked"
        );
        assert_eq!(drain_reopen_notices(&mut rx).await, 0, "no notice for an already trusted folder");

        crate::agent::folder_trust::resolve_and_record(&rejected_path, Some(&remote), false);
        let sid_r = acp::SessionId::new("sess-rejected");
        let (mut h_r, _t2, mut rx_r) = make_live_session_handle(&sid_r, None);
        h_r.info.cwd = rejected_path.to_string_lossy().to_string();
        agent.insert_resident(&sid_r, h_r);
        agent.maybe_spawn_interactive_trust_prompt(&sid_r, &rejected_path, Some(&remote));
        let _ = answer_folder_trust_request(&mut gw_rx, "reject").await;
        assert_eq!(drain_reopen_notices(&mut rx_r).await, 0, "no notice on a reject");
    });
}
/// Which reload commands a session received after a grant.
struct ReloadCmds {
    update_mcp: bool,
    reload_plugins: bool,
    reload_hooks: bool,
    mcp_names: Vec<String>,
}
/// Drain a session's command channel for the post-grant reload trio (`UpdateMcpServers`, `ReloadPlugins`, `ReloadHooks`).
/// Captures the merged MCP server names so a test can assert per-cwd reload.
async fn drain_reload_commands(
    cmd_rx: &mut tokio::sync::mpsc::UnboundedReceiver<TestSessionCommand>,
) -> ReloadCmds {
    let mut out = ReloadCmds {
        update_mcp: false,
        reload_plugins: false,
        reload_hooks: false,
        mcp_names: Vec::new(),
    };
    for _ in 0..8 {
        match tokio::time::timeout(std::time::Duration::from_secs(2), cmd_rx.recv()).await {
            Ok(Some(TestSessionCommand::UpdateMcpServers { mcp_servers, .. })) => {
                out.update_mcp = true;
                out.mcp_names = mcp_servers
                    .iter()
                    .map(|s| crate::session::managed_mcp::mcp_server_name(s).to_string())
                    .collect();
            }
            Ok(Some(TestSessionCommand::ReloadPlugins { .. })) => {
                out.reload_plugins = true;
            }
            Ok(Some(TestSessionCommand::ReloadHooks)) => out.reload_hooks = true,
            Ok(Some(_other)) => continue,
            _ => break,
        }
        if out.update_mcp && out.reload_plugins && out.reload_hooks {
            break;
        }
    }
    out
}
#[test]
#[serial_test::serial]
fn interactive_trust_prompt_reloads_all_same_workspace_sessions() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    let home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set("FUIGO_HOME", home.path());
    let _sim = EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
    let _flag = EnvGuard::unset("FUIGO_FOLDER_TRUST");
    let repo = repo_with_project_mcp_server();
    let root = repo.path().to_path_buf();
    let subdir = root.join("sub");
    std::fs::create_dir_all(&subdir).unwrap();
    std::fs::write(
        subdir.join(".mcp.json"),
        r#"{"mcpServers":{"subsrv":{"command":"echo","args":["hi"]}}}"#,
    )
    .unwrap();
    let other = repo_with_project_mcp_server();
    let other_path = other.path().to_path_buf();
    let remote = folder_trust_on();
    run_local_for_bridge_test(|| async {
        let (agent, mut gw_rx) = build_agent_with_gateway_rx();
        agent.interactive_trust_client.set(true);
        crate::agent::folder_trust::resolve_and_record(&root, Some(&remote), false);
        let sid_root = acp::SessionId::new("sess-root");
        let (mut h_root, _t1, mut rx_root) = make_live_session_handle(&sid_root, None);
        h_root.info.cwd = root.to_string_lossy().to_string();
        agent.insert_resident(&sid_root, h_root);
        let sid_sub = acp::SessionId::new("sess-sub");
        let (mut h_sub, _t2, mut rx_sub) = make_live_session_handle(&sid_sub, None);
        h_sub.info.cwd = subdir.to_string_lossy().to_string();
        agent.insert_resident(&sid_sub, h_sub);
        let sid_other = acp::SessionId::new("sess-other");
        let (mut h_other, _t3, mut rx_other) = make_live_session_handle(&sid_other, None);
        h_other.info.cwd = other_path.to_string_lossy().to_string();
        agent.insert_resident(&sid_other, h_other);
        agent.maybe_spawn_interactive_trust_prompt(&sid_root, &root, Some(&remote));
        let _ = answer_folder_trust_request(&mut gw_rx, "trust").await;
        let root_cmds = drain_reload_commands(&mut rx_root).await;
        assert!(
            root_cmds.update_mcp && root_cmds.reload_plugins && root_cmds.reload_hooks,
            "root session must get UpdateMcpServers + ReloadPlugins + ReloadHooks"
        );
        let sub_cmds = drain_reload_commands(&mut rx_sub).await;
        assert!(
            sub_cmds.update_mcp && sub_cmds.reload_plugins && sub_cmds.reload_hooks,
            "subdir session must get UpdateMcpServers + ReloadPlugins + ReloadHooks"
        );
        assert!(
            sub_cmds.mcp_names.iter().any(|n| n == "subsrv"),
            "subdir session must reload against its own cwd (expect subsrv); got {:?}",
            sub_cmds.mcp_names
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), rx_other.recv())
                .await
                .is_err(),
            "a session under a different workspace_key must not be reloaded"
        );
    });
}
#[test]
#[serial_test::serial]
fn interactive_trust_prompt_reprompts_after_untrust() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_hooks_plugins_types::HooksAction;
    use fuigo_test_support::EnvGuard;
    let home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set("FUIGO_HOME", home.path());
    let _sim = EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0-sim");
    let _flag = EnvGuard::unset("FUIGO_FOLDER_TRUST");
    let repo = repo_with_project_mcp_server();
    let repo_path = repo.path().to_path_buf();
    let remote = folder_trust_on();
    run_local_for_bridge_test(|| async {
        let (agent, mut gw_rx) = build_agent_with_gateway_rx();
        agent.interactive_trust_client.set(true);
        crate::agent::folder_trust::resolve_and_record(&repo_path, Some(&remote), false);
        let sid = acp::SessionId::new("sess-reprompt");
        let (mut handle, _tx, _cmd_rx) = make_live_session_handle(&sid, None);
        handle.info.cwd = repo_path.to_string_lossy().to_string();
        agent.insert_resident(&sid, handle);
        agent.maybe_spawn_interactive_trust_prompt(&sid, &repo_path, Some(&remote));
        assert!(
            matches!(
                tokio::time::timeout(std::time::Duration::from_secs(2), gw_rx.recv()).await,
                Ok(Some(fuigo_acp_lib::AcpClientMessage::ExtMethod(_)))
            ),
            "first prompt must emit a request"
        );
        agent.maybe_spawn_interactive_trust_prompt(&sid, &repo_path, Some(&remote));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), gw_rx.recv())
                .await
                .is_err(),
            "a prompted workspace must be suppressed before untrust"
        );
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            agent.execute_hooks_action(&sid, HooksAction::Untrust),
        )
        .await;
        agent.maybe_spawn_interactive_trust_prompt(&sid, &repo_path, Some(&remote));
        assert!(
            matches!(
                tokio::time::timeout(std::time::Duration::from_secs(2), gw_rx.recv()).await,
                Ok(Some(fuigo_acp_lib::AcpClientMessage::ExtMethod(_)))
            ),
            "after untrust clears the dedup, the workspace must be promptable again"
        );
    });
}
fn ann(id: &str) -> fuigo_announcements::RemoteAnnouncement {
    fuigo_announcements::RemoteAnnouncement {
        id: Some(id.to_string()),
        message: Some(format!("{id}-msg")),
        severity: Some("critical".to_string()),
        ..Default::default()
    }
}
/// `RemoteSettings` with only `announcements` set (callers add sentinel fields as needed).
fn settings_with(
    announcements: Option<Vec<fuigo_announcements::RemoteAnnouncement>>,
) -> crate::util::config::RemoteSettings {
    crate::util::config::RemoteSettings {
        announcements,
        ..Default::default()
    }
}
fn test_now() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc)
}
/// Pushes must carry strictly increasing generations, seeded from unix-epoch seconds.
/// A restarted leader then still beats pager watermarks that survived re-election (`AppView.announcements_last_gen` is never reset).
#[tokio::test]
async fn announcements_gen_seeds_from_epoch_and_strictly_increases() {
    let agent = build_minimal_agent_for_tests();
    let epoch_before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let first = agent.next_announcements_gen();
    let second = agent.next_announcements_gen();
    assert!(
        first >= epoch_before,
        "first gen must be epoch-seeded: {first} < {epoch_before}"
    );
    assert!(
        second > first,
        "gens must strictly increase: {first} -> {second}"
    );
    let far_ahead = first + 1_000_000;
    agent.announcements_gen.set(far_ahead);
    assert_eq!(agent.next_announcements_gen(), far_ahead + 1);
}
/// An unchanged visible list must not produce a push (idle steady-state is silent); a changed one, including clearing to empty, must.
#[test]
fn announcements_push_gate_emits_only_on_change() {
    let now = test_now();
    assert_eq!(
        announcements_push_payload(None, &[], now, AnnouncementsPushMode::IfChanged),
        None
    );
    let list_a = vec![ann("a")];
    assert_eq!(
        announcements_push_payload(
            Some(list_a.as_slice()),
            &[],
            now,
            AnnouncementsPushMode::IfChanged
        ),
        Some(list_a.clone())
    );
    assert_eq!(
        announcements_push_payload(
            Some(list_a.as_slice()),
            &list_a,
            now,
            AnnouncementsPushMode::IfChanged
        ),
        None
    );
    let list_ab = vec![ann("a"), ann("b")];
    assert_eq!(
        announcements_push_payload(
            Some(list_ab.as_slice()),
            &list_a,
            now,
            AnnouncementsPushMode::IfChanged
        ),
        Some(list_ab.clone())
    );
    assert_eq!(
        announcements_push_payload(None, &list_ab, now, AnnouncementsPushMode::IfChanged),
        Some(vec![])
    );
}
/// `seed` (per-client initialize) re-emits an unchanged non-empty list for the freshly attached client.
/// It stays silent when there is nothing to show.
#[test]
fn announcements_push_gate_seed_reemits_nonempty_only() {
    let now = test_now();
    let list_a = vec![ann("a")];
    assert_eq!(
        announcements_push_payload(
            Some(list_a.as_slice()),
            &list_a,
            now,
            AnnouncementsPushMode::SeedNewClient
        ),
        Some(list_a.clone()),
        "seed must re-push an unchanged non-empty list"
    );
    assert_eq!(
        announcements_push_payload(None, &[], now, AnnouncementsPushMode::SeedNewClient),
        None,
        "seed with nothing visible must stay silent"
    );
}
/// `/new` forces a push even when the visible list is unchanged, including unchanged-empty.
/// The pager then re-merges its config-layer (requirements/user/managed TOML) announcements from local mid-session edits.
#[test]
fn announcements_push_gate_force_mode_pushes_unchanged_and_empty() {
    let now = test_now();
    let list_a = vec![ann("a")];
    assert_eq!(
        announcements_push_payload(
            Some(list_a.as_slice()),
            &list_a,
            now,
            AnnouncementsPushMode::Force
        ),
        Some(list_a.clone()),
        "force must push an unchanged list"
    );
    assert_eq!(
        announcements_push_payload(None, &[], now, AnnouncementsPushMode::Force),
        Some(vec![]),
        "force must push even an unchanged empty list"
    );
}
/// An addition that is already expired on arrival never becomes visible, so it must not re-emit.
#[test]
fn announcements_push_gate_ignores_expired_only_addition() {
    let now = test_now();
    let expired = fuigo_announcements::RemoteAnnouncement {
        expires_at: Some("2000-01-01T00:00:00Z".to_string()),
        ..ann("expired")
    };
    let list_a = vec![ann("a")];
    let stored = vec![ann("a"), expired];
    assert_eq!(
        announcements_push_payload(
            Some(stored.as_slice()),
            &list_a,
            now,
            AnnouncementsPushMode::IfChanged
        ),
        None,
        "an already-expired addition must not re-emit"
    );
}
/// A previously emitted item that passes its `expires_at` between gate runs must emit the shrunken (here: empty) list exactly once.
/// Live banners then clear on time instead of outliving their own expiry.
#[test]
fn announcements_push_gate_emits_on_expiry_crossing() {
    let expiring = fuigo_announcements::RemoteAnnouncement {
        expires_at: Some("2026-06-01T00:00:00Z".to_string()),
        ..ann("soon")
    };
    let stored = vec![expiring.clone()];
    let before = chrono::DateTime::parse_from_rfc3339("2026-05-31T23:59:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let emitted = announcements_push_payload(
        Some(stored.as_slice()),
        &[],
        before,
        AnnouncementsPushMode::IfChanged,
    )
    .expect("live item must emit");
    assert_eq!(emitted, stored);
    let after = chrono::DateTime::parse_from_rfc3339("2026-06-01T00:01:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    assert_eq!(
        announcements_push_payload(
            Some(stored.as_slice()),
            &emitted,
            after,
            AnnouncementsPushMode::IfChanged
        ),
        Some(vec![]),
        "expiry crossing must emit the shrunken list"
    );
    assert_eq!(
        announcements_push_payload(
            Some(stored.as_slice()),
            &[],
            after,
            AnnouncementsPushMode::IfChanged
        ),
        None
    );
}
/// A poll apply must touch ONLY `remote_settings.announcements`.
/// Every other stored field keeps its pre-poll value (full reapply stays owned by startup, auth, and `/new`).
#[tokio::test]
async fn polled_announcements_apply_touches_announcements_only() {
    let agent = build_minimal_agent_for_tests();
    let mut stored = settings_with(Some(vec![ann("old")]));
    stored.tips = Some(vec!["stored-tip".to_string()]);
    stored.allow_access = Some(true);
    stored.default_model = Some("stored-model".to_string());
    agent.cfg.borrow_mut().remote_settings = Some(stored);
    let mut fresh = settings_with(Some(vec![ann("new")]));
    fresh.tips = Some(vec!["fresh-tip".to_string()]);
    fresh.allow_access = Some(false);
    fresh.default_model = Some("fresh-model".to_string());
    agent.apply_polled_announcements(fresh, Some(vec![ann("old")]));
    let cfg = agent.cfg.borrow();
    let after = cfg
        .remote_settings
        .as_ref()
        .expect("settings still present");
    assert_eq!(after.announcements, Some(vec![ann("new")]));
    assert_eq!(
        after.tips,
        Some(vec!["stored-tip".to_string()]),
        "tips must be untouched by a poll apply"
    );
    assert_eq!(
        after.allow_access,
        Some(true),
        "allow_access must be untouched by a poll apply"
    );
    assert_eq!(
        after.default_model.as_deref(),
        Some("stored-model"),
        "default_model must be untouched by a poll apply"
    );
}
/// A poll apply must never fabricate `remote_settings` from scratch.
/// The full-refresh owners key their retry and gating on `is_none()`, so absence must stay observable.
#[tokio::test]
async fn polled_announcements_apply_never_fabricates_settings() {
    let agent = build_minimal_agent_for_tests();
    agent.cfg.borrow_mut().remote_settings = None;
    agent.apply_polled_announcements(settings_with(Some(vec![ann("a")])), None);
    assert!(
        agent.cfg.borrow().remote_settings.is_none(),
        "a poll must leave absent remote_settings absent"
    );
}
/// A full-refresh writer landing during the poll's fetch makes the poll's result stale.
/// The apply must skip rather than clobber the fresher store (the next tick reconciles).
#[tokio::test]
async fn polled_announcements_apply_skips_when_writer_landed_mid_fetch() {
    let agent = build_minimal_agent_for_tests();
    let pre_fetch = Some(vec![ann("old")]);
    agent.cfg.borrow_mut().remote_settings = Some(settings_with(Some(vec![ann("mid-fetch")])));
    agent.apply_polled_announcements(settings_with(Some(vec![ann("stale-poll")])), pre_fetch);
    assert_eq!(
        agent
            .cfg
            .borrow()
            .remote_settings
            .as_ref()
            .and_then(|s| s.announcements.clone()),
        Some(vec![ann("mid-fetch")]),
        "the mid-fetch writer's store must win over the stale poll result"
    );
}
/// End-to-end through the shared gate: every emission advances the baseline and carries a strictly larger gen.
/// Unchanged state is silent unless seeding a new client.
#[tokio::test]
async fn emit_announcements_gate_emits_updates_baseline_and_bumps_gen() {
    let (agent, mut rx) = build_agent_with_gateway_rx();
    agent.cfg.borrow_mut().remote_settings = Some(settings_with(Some(vec![ann("a")])));
    let recv_gen =
        |rx: &mut tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>| {
            let msg = rx.try_recv().expect("expected an announcements push");
            let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = msg else {
                panic!("expected ExtNotification, got another message kind");
            };
            assert_eq!(args.request.method.as_ref(), "fuigo/announcements/update");
            let parsed: serde_json::Value =
                serde_json::from_str(args.request.params.get()).expect("valid JSON payload");
            parsed
                .get("gen")
                .and_then(|g| g.as_u64())
                .expect("gen field")
        };
    agent.emit_announcements(AnnouncementsPushMode::IfChanged);
    let first_gen = recv_gen(&mut rx);
    agent.emit_announcements(AnnouncementsPushMode::IfChanged);
    assert!(rx.try_recv().is_err(), "unchanged list must not re-push");
    agent.emit_announcements(AnnouncementsPushMode::SeedNewClient);
    let seed_gen = recv_gen(&mut rx);
    assert!(
        seed_gen > first_gen,
        "gen must strictly increase: {first_gen} -> {seed_gen}"
    );
    agent.cfg.borrow_mut().remote_settings = Some(settings_with(None));
    agent.emit_announcements(AnnouncementsPushMode::IfChanged);
    let clear_gen = recv_gen(&mut rx);
    assert!(clear_gen > seed_gen);
    agent.emit_announcements(AnnouncementsPushMode::IfChanged);
    assert!(
        rx.try_recv().is_err(),
        "cleared state must push exactly once"
    );
    agent.emit_announcements(AnnouncementsPushMode::Force);
    let force_gen = recv_gen(&mut rx);
    assert!(
        force_gen > clear_gen,
        "forced push must keep gens increasing"
    );
}
/// A send the gateway channel rejects must not advance the last-emitted baseline.
/// The next gate call then re-diffs and re-pushes the same list (the poll's natural retry, no dedicated retry machinery).
#[tokio::test]
async fn emit_announcements_gate_keeps_baseline_on_failed_send_and_retries() {
    let (mut agent, rx) = build_agent_with_gateway_rx();
    agent.cfg.borrow_mut().remote_settings = Some(settings_with(Some(vec![ann("a")])));
    drop(rx);
    agent.emit_announcements(AnnouncementsPushMode::IfChanged);
    assert!(
        agent.last_emitted_announcements.borrow().is_empty(),
        "a failed send must leave the baseline untouched"
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    agent.set_gateway_for_tests(GatewaySender::new(tx));
    agent.emit_announcements(AnnouncementsPushMode::IfChanged);
    let msg = rx
        .try_recv()
        .expect("next gate call must re-push after a failed send");
    let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = msg else {
        panic!("expected ExtNotification, got another message kind");
    };
    assert_eq!(args.request.method.as_ref(), "fuigo/announcements/update");
    assert_eq!(
        *agent.last_emitted_announcements.borrow(),
        vec![ann("a")],
        "a successful send advances the baseline"
    );
    agent.emit_announcements(AnnouncementsPushMode::IfChanged);
    assert!(rx.try_recv().is_err(), "unchanged list must not re-push");
}
mod direct_hub_cloud_removed {
    use super::super::{DIRECT_HUB_CLOUD_REMOVED_MSG, reject_direct_hub_cloud_meta};
    use crate::agent::config::HubConfig;
    fn assert_direct_hub_error(err: agent_client_protocol::Error) {
        assert_eq!(
            err.data.as_ref(),
            Some(&serde_json::json!({
                "message": DIRECT_HUB_CLOUD_REMOVED_MSG,
                "error_kind": "invalid_request",
            })),
            "error data must be the exact D8 message, typed, got: {err:?}"
        );
        assert_eq!(
            err.code,
            agent_client_protocol::ErrorCode::InvalidParams,
            "must be invalid_params, got: {err:?}"
        );
    }
    #[test]
    fn cloud_server_id_meta_is_hard_error() {
        let meta = serde_json::json!({ "fuigo/cloud_server_id": "srv-123" });
        let err = reject_direct_hub_cloud_meta(meta.as_object()).expect_err("must reject");
        assert_direct_hub_error(err);
    }
    #[test]
    fn cloud_server_id_null_still_present_is_hard_error() {
        let meta = serde_json::json!({ "fuigo/cloud_server_id": null });
        let err = reject_direct_hub_cloud_meta(meta.as_object()).expect_err("must reject");
        assert_direct_hub_error(err);
    }
    #[test]
    fn cloud_server_id_with_gateway_meta_still_hard_error() {
        let meta = serde_json::json!({
            "fuigo/cloud_server_id": "srv-legacy",
            "envId": "env-1",
            "fuigo/cloud_existing_workspace": {
                "server_id": "ws-1",
                "cwd": "/workspace"
            }
        });
        let err = reject_direct_hub_cloud_meta(meta.as_object()).expect_err("Direct stamp wins");
        assert_direct_hub_error(err);
    }
    #[test]
    fn absent_or_empty_meta_ok() {
        assert!(reject_direct_hub_cloud_meta(None).is_ok());
        assert!(reject_direct_hub_cloud_meta(serde_json::json!({}).as_object()).is_ok());
        assert!(
            reject_direct_hub_cloud_meta(
                serde_json::json!({
                    "envId": "env-1"
                })
                .as_object()
            )
            .is_ok()
        );
        assert!(
            reject_direct_hub_cloud_meta(
                serde_json::json!({
                    "fuigo/cloud_existing_workspace": {
                        "server_id": "ws-1",
                        "cwd": "/workspace"
                    }
                })
                .as_object()
            )
            .is_ok()
        );
    }
    #[test]
    fn hub_url_gating_matrix() {
        let with_url = HubConfig {
            url: Some("wss://hub.example/ws".into()),
        };
        let without_url = HubConfig { url: None };
        let blank = HubConfig {
            url: Some("   ".into()),
        };
        assert!(with_url.is_enabled());
        assert!(!without_url.is_enabled());
        assert!(!blank.is_enabled());
    }
    #[test]
    fn hub_config_is_url_only_workspace_default() {
        let json = serde_json::to_value(HubConfig {
            url: Some("wss://hub.example/ws".into()),
        })
        .expect("serialize");
        let obj = json.as_object().expect("object");
        assert_eq!(
            obj.keys().collect::<Vec<_>>(),
            vec!["url"],
            "HubConfig must only serialize url (no proxy-mode fields)"
        );
        let from_legacy: HubConfig = serde_json::from_value(serde_json::json!({
            "url": "wss://hub.example/ws",
            "workspace_mode": "remote",
            "send_turn_hooks": false,
        }))
        .expect("ignore unknown fields");
        assert_eq!(from_legacy.url.as_deref(), Some("wss://hub.example/ws"));
    }
}
mod soft_default_settings_emit {
    use super::*;
    #[tokio::test]
    async fn emit_settings_update_carries_permission_mode_from_cfg() {
        use crate::agent::config::Config as AgentConfig;
        use crate::auth::{AuthManager, FuigoComConfig};
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let temp_dir = tempfile::tempdir().unwrap();
                let auth_manager = std::sync::Arc::new(AuthManager::new(
                    temp_dir.path(),
                    FuigoComConfig::default(),
                ));
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let gateway = GatewaySender::new(tx);
                let cfg = AgentConfig {
                    remote_settings: Some(crate::util::config::RemoteSettings {
                        permission_mode: Some("always-approve".into()),
                        slash_command_tags: Some(
                            [("workflows".to_string(), "new".to_string())]
                                .into_iter()
                                .collect(),
                        ),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                let agent =
                    MvpAgent::new(gateway, &cfg, auth_manager, None).expect("valid test config");
                agent.cfg.borrow_mut().remote_settings = cfg.remote_settings.clone();
                agent.emit_settings_update_notification();
                let msg = rx.try_recv().expect("settings/update must be emitted");
                let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = msg else {
                    panic!("expected ExtNotification, got {msg:?}");
                };
                assert_eq!(args.request.method.as_ref(), "fuigo/settings/update");
                let params: serde_json::Value =
                    serde_json::from_str(args.request.params.get()).expect("parse params");
                assert_eq!(
                    params.get("permission_mode").and_then(|v| v.as_str()),
                    Some("always-approve"),
                    "post-auth emit must carry remote permission_mode for first session"
                );
                assert_eq!(
                    params
                        .get("slash_command_tags")
                        .and_then(|v| v.get("workflows"))
                        .and_then(|v| v.as_str()),
                    Some("new"),
                    "post-auth emit must carry remote slash_command_tags"
                );
                let _ = args.response_tx.send(Ok(()));
            })
            .await;
    }
}
#[test]
fn subagent_rate_limit_max_attempts_resolution_precedence() {
    for (config_toml, remote, env, expected) in [
        (Some(3), Some(5), Some(7), 7),
        (Some(3), Some(5), None, 3),
        (None, Some(5), None, 5),
        (None, None, None, 8),
        (None, None, Some(100), 32),
        (Some(50), None, None, 32),
        (None, Some(99), None, 32),
    ] {
        assert_eq!(
            resolve_subagent_rate_limit_max_attempts(config_toml, remote, env),
            expected,
            "config={config_toml:?} remote={remote:?} env={env:?}"
        );
    }
}
#[test]
fn subagent_rate_limit_max_attempts_env_is_parsed_leniently() {
    for (input, expected) in [
        (None, None),
        (Some(""), None),
        (Some("   "), None),
        (Some("abc"), None),
        (Some("-1"), None),
        (Some("99999999999"), None),
        (Some(" 5 "), Some(5)),
    ] {
        assert_eq!(
            parse_subagent_rate_limit_max_attempts(input),
            expected,
            "input={input:?}"
        );
    }
}
#[cfg(feature = "dhat-heap")]
mod dhat_soak;
/// A leader multiplexes many clients behind one `initialize`, so the answer has to travel with the session.
/// Without the session-meta read, one terminal with the row off decides for every other terminal sharing the leader.
/// Silence means off, since the payload costs a git discovery and three round trips.
#[test]
fn session_meta_outranks_the_client_that_started_the_process() {
    let says_nothing = || {
        acp::InitializeRequest::new(acp::ProtocolVersion::V1).client_capabilities(
            acp::ClientCapabilities::new()
                .fs(acp::FileSystemCapabilities::new())
                .terminal(false),
        )
    };
    let wants_a_row = |meta: Option<acp::Meta>, init: acp::InitializeRequest| {
        MvpAgent::resolve_status_line_capability(meta.as_ref(), &init)
    };
    let on = init_advertising_status_line(true);
    let off = init_advertising_status_line(false);
    assert!(
        wants_a_row(Some(status_line_meta(true)), off),
        "a leader that wants a row outranks the client that started the process"
    );
    assert!(
        !wants_a_row(Some(status_line_meta(false)), on),
        "a `/minimal` client attaching to a leader a full-screen pager started \
         was charged for a row it cannot draw"
    );
    assert!(
        wants_a_row(None, init_advertising_status_line(true)),
        "with no leader the client that initialized is the client that asked"
    );
    assert!(!wants_a_row(None, init_advertising_status_line(false)));
    assert!(
        !wants_a_row(Some(acp::Meta::new()), says_nothing()),
        "a leader that injected nothing leaves a silent client off"
    );
    assert!(!wants_a_row(None, says_nothing()));
}
#[tokio::test(flavor = "current_thread")]
async fn an_attach_that_draws_a_row_switches_it_on_and_asks_for_a_fill() {
    let agent = build_minimal_agent_for_tests();
    let session_id = acp::SessionId::new("status-line-attach");
    let (cmd_tx, mut commands) =
        tokio::sync::mpsc::unbounded_channel::<crate::session::SessionCommand>();
    let mut handle = make_test_handle("test-model", false, None);
    handle.cmd_tx = cmd_tx;
    let row = handle.status_line_enabled.clone();
    agent.insert_resident(&session_id, handle);
    let init = init_advertising_status_line(false);
    agent.attach_status_line(&session_id, Some(&status_line_meta(false)), &init);
    assert!(
        !row.load(std::sync::atomic::Ordering::Relaxed),
        "an attach that cannot draw a row switched it on"
    );
    assert!(
        commands.try_recv().is_err(),
        "an attach that cannot draw a row asked the actor to build one"
    );
    agent.attach_status_line(&session_id, Some(&status_line_meta(true)), &init);
    assert!(
        row.load(std::sync::atomic::Ordering::Relaxed),
        "the attach left the row off, so the emitter wakes and builds nothing"
    );
    assert!(
        matches!(
            commands.try_recv(),
            Ok(crate::session::SessionCommand::EmitStatusSnapshot)
        ),
        "the attach never asked for a snapshot, so the transient row never fills"
    );
}
/// A resident session outlives the client that drew its row, and the emitter re-reads the flag on every wake.
/// A latch that only ever rose would keep building payloads for a row nobody paints.
/// Driven through the real disconnect, not the setter, since the wiring is the part that can rot.
#[test]
fn a_disconnect_switches_the_row_off_and_the_next_attach_switches_it_on() {
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let sid = acp::SessionId::new("sess-status-line-busy");
        let (handle, _tx, rx) = make_live_session_handle(&sid, None);
        let row = handle.status_line_enabled.clone();
        agent.insert_resident(&sid, handle);
        let _actor = spawn_fake_actor(rx, true);
        let init = init_advertising_status_line(true);
        agent.attach_status_line(&sid, Some(&status_line_meta(true)), &init);
        assert!(row.load(std::sync::atomic::Ordering::Relaxed));
        drive_disconnect_many(&agent, &[&sid]).await;
        assert!(
            agent.is_resident(&sid),
            "the busy session must stay resident"
        );
        assert!(
            !row.load(std::sync::atomic::Ordering::Relaxed),
            "the last client that could draw the row is gone, so the agent is \
             still assembling payloads nobody paints"
        );
        agent.attach_status_line(&sid, Some(&status_line_meta(true)), &init);
        assert!(
            row.load(std::sync::atomic::Ordering::Relaxed),
            "the row has to come back with the next client"
        );
    });
}
fn status_line_meta(enabled: bool) -> acp::Meta {
    let mut meta = acp::Meta::new();
    meta.insert(
        fuigo_status_line::CLIENT_STATUS_LINE_META.to_string(),
        serde_json::json!(enabled),
    );
    meta
}
fn init_advertising_status_line(enabled: bool) -> acp::InitializeRequest {
    let mut meta = serde_json::Map::new();
    meta.insert(
        fuigo_status_line::STATUS_LINE_CAPABILITY.to_string(),
        serde_json::json!(enabled),
    );
    acp::InitializeRequest::new(acp::ProtocolVersion::V1).client_capabilities(
        acp::ClientCapabilities::new()
            .fs(acp::FileSystemCapabilities::new())
            .terminal(false)
            .meta(meta),
    )
}
fn echo_session_meta(enabled: bool) -> acp::Meta {
    let mut meta = acp::Meta::new();
    meta.insert(
        crate::session::CLIENT_USER_MESSAGE_ECHO_META.to_string(),
        serde_json::json!(enabled),
    );
    meta
}
fn init_advertising_user_message_echo(enabled: bool) -> acp::InitializeRequest {
    let mut meta = serde_json::Map::new();
    meta.insert(
        crate::session::USER_MESSAGE_ECHO_CAPABILITY.to_string(),
        serde_json::json!(enabled),
    );
    acp::InitializeRequest::new(acp::ProtocolVersion::V1).client_capabilities(
        acp::ClientCapabilities::new()
            .fs(acp::FileSystemCapabilities::new())
            .terminal(false)
            .meta(meta),
    )
}
#[test]
fn user_message_echo_session_meta_outranks_the_client_that_started_the_process() {
    let says_nothing = || {
        acp::InitializeRequest::new(acp::ProtocolVersion::V1).client_capabilities(
            acp::ClientCapabilities::new()
                .fs(acp::FileSystemCapabilities::new())
                .terminal(false),
        )
    };
    let wanted = |meta: Option<acp::Meta>, init: acp::InitializeRequest| {
        MvpAgent::resolve_user_message_echo_capability(meta.as_ref(), &init)
    };
    assert!(wanted(
        Some(echo_session_meta(true)),
        init_advertising_user_message_echo(false)
    ));
    assert!(!wanted(
        Some(echo_session_meta(false)),
        init_advertising_user_message_echo(true)
    ));
    assert!(wanted(None, init_advertising_user_message_echo(true)));
    assert!(!wanted(None, init_advertising_user_message_echo(false)));
    assert!(!wanted(Some(acp::Meta::new()), says_nothing()));
    assert!(!wanted(None, says_nothing()));
}
/// MCP image previews are saved only for a client that says it draws them; the leader's per-session answer
/// outranks the client that started the process, and silence means no.
#[test]
fn inline_image_previews_need_a_client_that_draws_them() {
    let init = |drawn: Option<bool>| {
        let mut meta = serde_json::Map::new();
        if let Some(drawn) = drawn {
            meta.insert(
                crate::session::notifications::INLINE_IMAGE_PREVIEWS_CAPABILITY.to_string(),
                serde_json::json!(drawn),
            );
        }
        acp::InitializeRequest::new(acp::ProtocolVersion::V1)
            .client_capabilities(acp::ClientCapabilities::new().meta(meta))
    };
    let session = |drawn: bool| {
        let mut meta = acp::Meta::new();
        meta.insert(
            crate::session::notifications::CLIENT_INLINE_IMAGE_PREVIEWS_META.to_string(),
            serde_json::json!(drawn),
        );
        meta
    };
    let wanted = |meta: Option<acp::Meta>, init: acp::InitializeRequest| {
        MvpAgent::resolve_inline_image_previews_capability(meta.as_ref(), &init)
    };
    assert!(wanted(None, init(Some(true))));
    assert!(!wanted(None, init(Some(false))));
    assert!(!wanted(None, init(None)), "an IDE or ACP client says nothing");
    assert!(wanted(Some(session(true)), init(None)));
    assert!(!wanted(Some(session(false)), init(Some(true))));
    let mut ide_via_leader = acp::Meta::new();
    ide_via_leader.insert(
        crate::leader::protocol::LEADER_CONNECTION_ID_KEY.to_string(),
        serde_json::json!(3),
    );
    assert!(
        !wanted(Some(ide_via_leader.clone()), init(Some(true))),
        "an IDE through a leader a Ghostty pager started saves nothing"
    );
    ide_via_leader.insert(
        crate::session::notifications::CLIENT_INLINE_IMAGE_PREVIEWS_META.to_string(),
        serde_json::json!(true),
    );
    assert!(wanted(Some(ide_via_leader), init(None)));
}
/// U086's one non-additive wire change, pinned against the client that actually drives Fuigo.
///
/// Murage's `initialize` sends `clientCapabilities.{fs, elicitation}` plus, when the engine gates
/// folders, `_meta["fuigo/folderTrust"]` and nothing else (murage `server/drivers/acp/core.ts`,
/// `request("initialize", …)`). It therefore never opts in, and it must not: its `session/update`
/// handler switches on `agent_message_chunk`, `agent_thought_chunk`, `tool_call` and
/// `tool_call_update` only, so `user_message_chunk` was already dropped on the floor. Losing the
/// live echo costs its transcript nothing. If this ever flips to `true` by accident, a Murage room
/// starts re-rendering every prompt the user already sees.
#[test]
fn murage_shaped_client_never_opts_into_the_live_user_message_echo() {
    let folder_trust_only = || {
        let mut meta = serde_json::Map::new();
        meta.insert(
            "fuigo/folderTrust".to_string(),
            serde_json::json!({ "interactive": true }),
        );
        acp::InitializeRequest::new(acp::ProtocolVersion::V1).client_capabilities(
            acp::ClientCapabilities::new()
                .fs(acp::FileSystemCapabilities::new())
                .meta(meta),
        )
    };
    let no_meta_at_all = || {
        acp::InitializeRequest::new(acp::ProtocolVersion::V1)
            .client_capabilities(acp::ClientCapabilities::new().fs(acp::FileSystemCapabilities::new()))
    };
    for init in [folder_trust_only(), no_meta_at_all()] {
        assert!(
            !MvpAgent::resolve_user_message_echo_capability(None, &init),
            "a client that never asks for the echo must not be sent one"
        );
        assert!(
            !MvpAgent::resolve_user_message_echo_capability(Some(&acp::Meta::new()), &init),
            "an empty session `_meta` must not opt a client in either"
        );
    }
}

// Synthetic ACP requests use catalog entries and an actor command channel, never a provider.
#[tokio::test]
async fn acp_config_rejects_unknown_and_locked_model() {
    use crate::agent::config::{EndpointsConfig, ModelEntry};
    use agent_client_protocol::Agent;
    let agent = build_minimal_agent_for_tests();
    let mut entry = ModelEntry::fallback("locked-config-model", &EndpointsConfig::default());
    entry.info.user_selectable = false;
    agent
        .models_manager
        .insert_test_entry("locked-config-model", entry);
    let request = |id: &str, value: &str| {
        serde_json::from_value::<acp::SetSessionConfigOptionRequest>(serde_json::json!({
            "sessionId": "config-test", "configId": id, "value": value
        }))
        .unwrap()
    };
    assert!(
        agent
            .set_session_config_option(request("unknown", "high"))
            .await
            .is_err()
    );
    assert!(
        agent
            .set_session_config_option(request("model", "locked-config-model"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn acp_config_effort_applies_and_revalidates_after_waiting_for_lock() {
    use crate::agent::config::{EndpointsConfig, ModelEntry};
    use agent_client_protocol::Agent;
    use fuigo_sampling_types::ReasoningEffort;
    let agent = build_minimal_agent_for_tests();
    let mut entry = ModelEntry::fallback("config-effort", &EndpointsConfig::default());
    entry.info.supports_reasoning_effort = true;
    agent
        .models_manager
        .insert_test_entry("config-effort", entry);
    let mut unsupported = ModelEntry::fallback("config-no-effort", &EndpointsConfig::default());
    unsupported.info.supports_reasoning_effort = false;
    agent
        .models_manager
        .insert_test_entry("config-no-effort", unsupported);
    let sid = acp::SessionId::new("config-test");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut handle = make_test_handle("config-effort", false, None);
    handle.cmd_tx = tx;
    agent.insert_resident(&sid, handle);
    let request = || {
        serde_json::from_value::<acp::SetSessionConfigOptionRequest>(serde_json::json!({
            "sessionId": "config-test", "configId": "reasoning_effort", "value": "high"
        }))
        .unwrap()
    };
    let (result, ()) = tokio::join!(agent.set_session_config_option(request()), async {
        match rx.recv().await.unwrap() {
            crate::session::SessionCommand::SetReasoningEffort {
                effort,
                stands_in,
                responds_to,
                ..
            } => {
                assert!(!stands_in);
                assert_eq!(effort, ReasoningEffort::High);
                responds_to
                    .send(Ok(acp::ModelId::new("config-effort")))
                    .unwrap();
            }
            _ => panic!("effort selection must issue the dedicated actor command"),
        }
    });
    assert!(result.is_ok());
    assert_eq!(
        agent.resident_handle(&sid).unwrap().reasoning_effort,
        Some(ReasoningEffort::High)
    );
    let guard = agent.config_mutation_lock(&sid).lock_owned().await;
    let selection = agent.set_session_config_option(request());
    tokio::pin!(selection);
    tokio::select! {
        _ = &mut selection => panic!("configuration mutation bypassed its lock"),
        _ = tokio::task::yield_now() => {}
    }
    agent.with_resident_mut(&sid, |h| h.model_id = acp::ModelId::new("config-no-effort"));
    drop(guard);
    assert!(
        selection.await.is_err(),
        "effort must be checked against the newly resident model"
    );
    assert!(
        rx.try_recv().is_err(),
        "invalid effort must not reach the actor"
    );
}

#[tokio::test]
async fn acp_config_model_applies_through_existing_switch() {
    use crate::agent::config::{EndpointsConfig, ModelEntry};
    use agent_client_protocol::Agent;
    let agent = build_minimal_agent_for_tests();
    let mut entry = ModelEntry::fallback("config-selectable", &EndpointsConfig::default());
    entry.info.user_selectable = true;
    agent
        .models_manager
        .insert_test_entry("config-selectable", entry);
    let sid = acp::SessionId::new("config-model-test");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut handle = make_test_handle("config-selectable", false, None);
    handle.cmd_tx = tx;
    agent.insert_resident(&sid, handle);
    let request = serde_json::from_value::<acp::SetSessionConfigOptionRequest>(serde_json::json!({
        "sessionId": "config-model-test", "configId": "model", "value": "config-selectable"
    }))
    .unwrap();
    let (result, ()) = tokio::join!(agent.set_session_config_option(request), async {
        match rx.recv().await.unwrap() {
            crate::session::SessionCommand::GetActiveAgent { responds_to } => {
                let _ = responds_to.send(None);
            }
            _ => panic!("model selection checks existing harness compatibility"),
        }
        match rx.recv().await.unwrap() {
            crate::session::SessionCommand::SetSessionModel {
                sampling_config,
                responds_to,
                ..
            } => {
                assert_eq!(sampling_config.model, "config-selectable");
                let _ = responds_to.send(Ok(acp::ModelId::new("config-selectable")));
            }
            _ => panic!("model selection must issue the existing model actor command"),
        }
    });
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        agent.resident_handle(&sid).unwrap().model_id.0.as_ref(),
        "config-selectable"
    );
}

fn with_fuigo_agent_env<T>(value: Option<&str>, body: impl FnOnce() -> T) -> T {
    let prev = std::env::var("FUIGO_AGENT").ok();
    unsafe {
        match value {
            Some(v) => std::env::set_var("FUIGO_AGENT", v),
            None => std::env::remove_var("FUIGO_AGENT"),
        }
    }
    let out = body();
    unsafe {
        match prev {
            Some(v) => std::env::set_var("FUIGO_AGENT", v),
            None => std::env::remove_var("FUIGO_AGENT"),
        }
    }
    out
}
/// An inferred codex harness (OpenAI model, no configured `agent_type`) replaces the stock session profiles a client derives from its flags.
#[test]
#[serial_test::serial]
fn inferred_model_harness_replaces_stock_session_profiles() {
    with_fuigo_agent_env(None, || {
        let tmp = tempfile::tempdir().unwrap();
        for stock in [
            "fuigo-build",
            "fuigo-build-plan",
            "fuigo-build-plan-no-subagents",
            "fuigo-build-ask-user",
        ] {
            let profile = fuigo_agent::discovery::by_name(stock).expect("stock profile resolves");
            let def = MvpAgent::resolve_agent_definition_for_model(
                tmp.path(),
                None,
                &config::AgentSelectionConfig::default(),
                Some(profile),
                Some("codex"),
                true,
            );
            assert_eq!(def.name, "codex", "inferred codex must replace stock profile `{stock}`");
        }
        let def = MvpAgent::resolve_agent_definition_for_model(
            tmp.path(),
            None,
            &config::AgentSelectionConfig::default(),
            None,
            Some("codex"),
            true,
        );
        assert_eq!(def.name, "codex", "inferred codex must replace the built-in default");
    });
}
/// Every explicit agent choice outranks an inferred harness: a custom ACP profile, `--agent-profile`, `[agent] definition`, `[agent] name`.
#[test]
#[serial_test::serial]
fn inferred_model_harness_yields_to_explicit_agent_choices() {
    with_fuigo_agent_env(None, || {
        let tmp = tempfile::tempdir().unwrap();
        let custom = fuigo_agent::AgentDefinition::from_json(&serde_json::json!({
            "name": "custom-devbox-profile",
            "description": "Custom devbox profile",
        }))
        .expect("agent definition must parse");
        let def = MvpAgent::resolve_agent_definition_for_model(
            tmp.path(),
            None,
            &config::AgentSelectionConfig::default(),
            Some(custom),
            Some("codex"),
            true,
        );
        assert_eq!(def.name, "custom-devbox-profile");
        let profile_path = tmp.path().join("cli-profile.md");
        std::fs::write(
            &profile_path,
            "---\nname: cli-profile\ndescription: cli test\n---\nYou are a CLI profile.\n",
        )
        .unwrap();
        let def = MvpAgent::resolve_agent_definition_for_model(
            tmp.path(),
            Some(&profile_path),
            &config::AgentSelectionConfig::default(),
            None,
            Some("codex"),
            true,
        );
        assert_eq!(def.name, "cli-profile");
        let by_definition = config::AgentSelectionConfig {
            name: None,
            definition: Some(profile_path.clone()),
            system_prompt_label: None,
        };
        let def = MvpAgent::resolve_agent_definition_for_model(
            tmp.path(),
            None,
            &by_definition,
            None,
            Some("codex"),
            true,
        );
        assert_eq!(def.name, "cli-profile");
        let by_name = config::AgentSelectionConfig {
            name: Some("fuigo-build".to_string()),
            definition: None,
            system_prompt_label: None,
        };
        let def = MvpAgent::resolve_agent_definition_for_model(
            tmp.path(),
            None,
            &by_name,
            None,
            Some("codex"),
            true,
        );
        assert_eq!(def.name, "fuigo-build");
    });
}
/// `FUIGO_AGENT` outranks an inferred harness, as it does an explicit one.
#[test]
#[serial_test::serial]
fn fuigo_agent_env_outranks_inferred_model_harness() {
    with_fuigo_agent_env(Some("fuigo-build-concise"), || {
        let tmp = tempfile::tempdir().unwrap();
        let def = MvpAgent::resolve_agent_definition_for_model(
            tmp.path(),
            None,
            &config::AgentSelectionConfig::default(),
            None,
            Some("codex"),
            true,
        );
        assert_eq!(def.name, "fuigo-build-concise");
    });
}
/// A configured (not inferred) `agent_type = "codex"` keeps its existing precedence over a custom ACP profile.
#[test]
#[serial_test::serial]
fn explicit_model_harness_still_outranks_custom_acp_profile() {
    with_fuigo_agent_env(None, || {
        let tmp = tempfile::tempdir().unwrap();
        let custom = fuigo_agent::AgentDefinition::from_json(&serde_json::json!({
            "name": "custom-devbox-profile",
            "description": "Custom devbox profile",
        }))
        .expect("agent definition must parse");
        let def = MvpAgent::resolve_agent_definition_for_model(
            tmp.path(),
            None,
            &config::AgentSelectionConfig::default(),
            Some(custom),
            Some("codex"),
            false,
        );
        assert_eq!(def.name, "codex");
    });
}
#[test]
fn harness_switch_decision_keeps_explicit_rules_and_relaxes_inferred_ones() {
    use crate::agent::mvp_agent::{HarnessSwitch, harness_switch_decision};
    // (active, required, target_inferred, active_inferred, before_first_turn, explicit_selection) -> decision
    let cases = [
        (Some("fuigo-build-plan"), "codex", false, false, true, false, HarnessSwitch::Rebuild),
        (Some("fuigo-build-plan"), "codex", false, false, false, false, HarnessSwitch::Reject),
        (Some("codex"), "fuigo-build-plan", false, false, false, false, HarnessSwitch::Reject),
        (Some("fuigo-build"), "fuigo-build-plan", false, false, false, false, HarnessSwitch::Keep),
        (None, "codex", false, false, false, false, HarnessSwitch::Keep),
        (Some("fuigo-build-plan"), "codex", true, false, true, false, HarnessSwitch::Rebuild),
        (Some("fuigo-build-ask-user"), "codex", true, false, true, false, HarnessSwitch::Rebuild),
        (Some("fuigo-build-plan"), "codex", true, false, false, false, HarnessSwitch::Keep),
        (Some("fuigo-build-plan"), "codex", true, false, true, true, HarnessSwitch::Keep),
        (Some("custom-devbox-profile"), "codex", true, false, true, false, HarnessSwitch::Keep),
        (Some("codex"), "codex", true, false, false, false, HarnessSwitch::Keep),
        (Some("codex"), "fuigo-build-plan", false, true, true, false, HarnessSwitch::Rebuild),
        (Some("codex"), "fuigo-build-plan", false, true, false, false, HarnessSwitch::Keep),
    ];
    for (active, required, target_inferred, active_inferred, first, explicit, expected) in cases {
        assert_eq!(
            harness_switch_decision(active, required, target_inferred, active_inferred, first, explicit),
            expected,
            "active={active:?} required={required} target_inferred={target_inferred} active_inferred={active_inferred} before_first_turn={first} explicit={explicit}"
        );
    }
}

/// A model harness that replaces `fuigo-build-plan-no-subagents` must not bring `spawn_subagent` back; other profiles keep it.
#[test]
fn stock_no_subagents_profile_strips_spawn_from_replacing_harness() {
    use crate::agent::mvp_agent::carry_stock_profile_subagent_choice;
    let spawns = |def: &fuigo_agent::AgentDefinition| {
        def.tool_config.tools.iter().any(|t| t.id == "FuigoBuild:task")
    };
    assert!(spawns(&fuigo_agent::AgentDefinition::codex()), "codex ships spawn_subagent");
    for (profile, keeps) in [
        (Some("fuigo-build-plan-no-subagents"), false),
        (Some("fuigo-build-plan"), true),
        (Some("fuigo-build-ask-user"), true),
        (Some("custom-devbox-profile"), true),
        (None, true),
    ] {
        let mut def = fuigo_agent::AgentDefinition::codex();
        carry_stock_profile_subagent_choice(&mut def, profile);
        assert_eq!(spawns(&def), keeps, "profile {profile:?}");
    }
}

/// The same contract through the REAL `authenticate` entry point, not just the helper.
/// The api-key kill switch is the one refused login reachable without a browser or a network, so it is
/// what pins that the method itself answers with the typed object instead of `data: null`.
#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn authenticate_answers_a_refused_login_with_typed_object_data() {
    use crate::agent::auth_method::FUIGO_API_KEY_METHOD_ID;
    use acp::Agent as _;
    let agent = build_agent_with_api_key_auth_disabled();
    let err = agent
        .authenticate(acp::AuthenticateRequest::new(FUIGO_API_KEY_METHOD_ID))
        .await
        .expect_err("api-key auth is disabled by the kill switch");
    assert_eq!(i32::from(err.code), -32000, "{err:?}");
    let data = err
        .data
        .as_ref()
        .expect("authenticate answered a refused login with no `data` at all");
    assert_eq!(data["error_kind"], "auth", "{data}");
    assert!(
        data["message"]
            .as_str()
            .is_some_and(|m| m.contains("disabled by your administrator")),
        "the reply must say why the login was refused, got {data}"
    );
}

/// A failed or cancelled login must answer with typed object `data`, like every other error the agent
/// sends. `authenticate` is the one method every embedding client calls on connect, and a client that
/// renders only object-shaped `data` shows the user NOTHING for `{ "message": "...", "data": null }`.
#[test]
fn a_failed_login_answers_with_typed_data_not_a_bare_message() {
    for reason in [
        "Authentication cancelled",
        "provider rejected the credentials",
    ] {
        let err = super::acp_agent::auth_flow_error(&anyhow::anyhow!("{reason}"));
        assert_eq!(i32::from(err.code), -32000, "{reason}");
        let data = err
            .data
            .as_ref()
            .unwrap_or_else(|| panic!("{reason}: authenticate answered with no `data` at all"));
        assert_eq!(data["message"], reason, "{reason}: {data}");
        assert_eq!(data["error_kind"], "auth", "{reason}: {data}");
        // A-R7-4: the move put the reason in `data.message` and left `message` as the class name.
        // That is a reduction for a client that reads only `message`, on the method every embedding
        // client calls on connect, so it is recorded in 15-agent-mode.md's notes on the class.
        assert_eq!(
            err.message, "Authentication required",
            "{reason}: `message` is the class name; the reason lives in `data.message`"
        );
    }
}

// ---- P17-R: a failed config read during a settings refresh ------------------
//
// These drive `agent_ops::reapply_config_after_settings_refresh`, which is the
// body `refresh_settings_and_reapply` runs after the remote fetch, with the disk
// read's result and the last-good disk layers injected. A real failing read
// cannot be arranged per test here: `fuigo_home()` is a process-wide `OnceLock`,
// so a broken `config.toml` would be broken for every test in the binary.
//
// WHICH REGRESSION EACH TEST CATCHES -- measured by running each test against
// one mutant per earlier behaviour (receipt R013), not predicted. Only one test
// catches all three; each of the others catches a subset:
//   A = empty-table substitution (pre-fix, 8e11724)
//   B = skip the re-resolve (v1, 05157d8b)
//   E = replay the last effective TABLE instead of the disk layers (v2)
//   * keeps_the_configured_trust_set ................ A
//   * still_applies_freshly_fetched_remote_settings .. A, B
//   * does_not_resurrect_a_withdrawn_remote_campaign . A, B, E
//   * before_any_successful_read .................... A

const P17R_CONFIGURED: &str = "https://my.gateway.invalid/v1";

/// Endpoint env vars fill only ABSENT `[endpoints]` fields -- i.e. exactly the
/// empty-table case -- so an ambient `FUIGO_API_BASE_URL` naming the configured
/// host would make the old substitution look correct. The rest would override
/// the file, remote and campaign values these tests assert on.
///
/// Callers must be `#[serial_test::serial]` (the unnamed group). `EnvVarGuard`'s
/// own lock excludes only other `EnvVarGuard`s, not the `#[serial]` tests that
/// export `FUIGO_API_BASE_URL` / `FUIGO_MODELS_BASE_URL` through `EnvGuard`.
/// The proxy URL is a process anchor (`fuigo_test_support::env::PROCESS_ANCHORS`),
/// so it is held through `EnvGuard`, whose anchor lock every other reader of it
/// takes; under `EnvVarGuard` it bypassed that lock. Lock order is serial ->
/// anchor -> `EnvVarGuard`'s lock, and no test takes them the other way round.
fn p17r_without_ambient_env() -> (fuigo_test_support::EnvGuard, crate::env::EnvVarGuard) {
    let proxy = fuigo_test_support::EnvGuard::unset("FUIGO_CLI_CHAT_PROXY_BASE_URL");
    let rest = crate::env::EnvVarGuard::remove("FUIGO_API_BASE_URL")
        .and_remove("FUIGO_MODELS_BASE_URL")
        .and_remove("FUIGO_MANAGED_MCPS_ENABLED")
        .and_remove(crate::config::SubagentsConfig::ENV_MAX_CONCURRENT)
        .and_remove("FUIGO_CAMPAIGNS")
        .and_remove("FUIGO_CAMPAIGNS_OVERRIDE");
    (proxy, rest)
}

fn p17r_raw(body: &str) -> toml::Value {
    toml::from_str(body).expect("fixture parses")
}

/// Disk layers holding `user` as the user's `config.toml` and nothing else.
fn p17r_layers(user: toml::Value) -> std::sync::Arc<fuigo_config::ConfigLayers> {
    std::sync::Arc::new(fuigo_config::ConfigLayers {
        user,
        ..Default::default()
    })
}

/// A config as the binaries leave it at startup: parsed, then resolved.
fn p17r_live_config(
    raw: &toml::Value,
    remote: Option<crate::util::config::RemoteSettings>,
) -> crate::agent::config::Config {
    let mut cfg = crate::agent::config::Config::new_from_toml_cfg(raw).expect("fixture parses");
    cfg.remote_settings = remote;
    let remote = cfg.remote_settings.clone();
    cfg.resolve_runtime_fields(&crate::agent::config::RuntimeResolutionContext {
        raw_config: raw,
        remote_settings: remote.as_ref(),
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
        campaign_free_config: None,
    });
    cfg
}

fn p17r_failed_read() -> std::io::Result<toml::Value> {
    Err(std::io::Error::other(
        "simulated: config.toml could not be read",
    ))
}

/// The trust set survives a failed read, and still follows a successful one.
#[test]
#[serial_test::serial]
fn a_failed_config_read_during_settings_refresh_keeps_the_configured_trust_set() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _env = p17r_without_ambient_env();
    let raw = p17r_raw(&format!(
        "[endpoints]\nfuigo_api_base_url = \"{P17R_CONFIGURED}\"\n"
    ));
    let mut cfg = p17r_live_config(&raw, None);
    let before = cfg.trusted_origins().clone();
    assert!(
        before.is_fuigo_api_bearer_url(P17R_CONFIGURED),
        "precondition: the user's configured endpoint is a configured API origin"
    );

    super::agent_ops::reapply_config_after_settings_refresh(
        &mut cfg,
        p17r_failed_read(),
        None,
        Some(p17r_layers(raw.clone())),
    );

    assert_eq!(
        cfg.trusted_origins(),
        &before,
        "a failed read must not move the trust set; the old empty-table substitution \
         replaced it with the built-in default"
    );

    // P150 (B25/F5): a SUCCESSFUL read of an edited endpoint makes it trusted (Sean's decision) without moving trust
    // off the endpoint requests still go to; see `an_endpoints_edit_keeps_credentials_on_the_endpoint_in_use`.
    const EDITED: &str = "https://edited.gateway.invalid/v1";
    super::agent_ops::reapply_config_after_settings_refresh(
        &mut cfg,
        Ok(p17r_raw(&format!(
            "[endpoints]\nfuigo_api_base_url = \"{EDITED}\"\n"
        ))),
        None,
        Some(p17r_layers(raw)),
    );
    assert!(cfg.trusted_origins().is_fuigo_api_bearer_url(P17R_CONFIGURED));
    assert!(cfg.trusted_origins().is_fuigo_api_bearer_url(EDITED));
}

/// P150 (B25/F5; live e2e lane C2). An `[endpoints]` edit followed by a settings reapply (what every new session and
/// ACP `initialize` run) used to move the trust set to the edited origin while the agent's endpoints, its model
/// catalog and every session's `base_url` stayed on the origin the process started with: the session bearer and
/// `FUIGO_API_KEY` were then withheld from the endpoint actually in use, and requests returned 401 until a restart.
/// Through the production caller, the endpoint requests go to must stay a configured API origin.
#[test]
#[serial_test::serial]
fn an_endpoints_edit_keeps_credentials_on_the_endpoint_in_use() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _env = p17r_without_ambient_env();
    let raw = p17r_raw(&format!(
        "[endpoints]\nfuigo_api_base_url = \"{P17R_CONFIGURED}\"\n"
    ));
    let mut cfg = p17r_live_config(&raw, None);
    const EDITED: &str = "https://edited.gateway.invalid/v1";
    let edited = p17r_raw(&format!("[endpoints]\nfuigo_api_base_url = \"{EDITED}\"\n"));
    super::agent_ops::reapply_config_after_settings_refresh(
        &mut cfg,
        Ok(edited.clone()),
        Some(edited.clone()),
        Some(p17r_layers(edited)),
    );
    let in_use = cfg.endpoints.fuigo_api_base_url.clone();
    assert_eq!(in_use, P17R_CONFIGURED, "the agent's endpoints are fixed at process start");
    assert!(
        cfg.trusted_origins().is_fuigo_api_bearer_url(&in_use),
        "the session bearer must still reach the endpoint requests go to"
    );
    assert!(
        cfg.trusted_origins().is_configured_api_origin(&in_use),
        "FUIGO_API_KEY must still be attachable to the endpoint requests go to"
    );
    // A reloaded `[model.*] base_url` can point at the edited origin; it keeps its credentials too.
    assert!(cfg.trusted_origins().is_fuigo_api_bearer_url(EDITED));
}

/// Astra's first case: remote settings refreshed (managed MCPs now disabled),
/// then the disk read failed. The remote-derived flag must follow the fresh
/// settings while the file-derived value keeps its last-known-good setting.
#[test]
#[serial_test::serial]
fn a_failed_config_read_still_applies_freshly_fetched_remote_settings() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _env = p17r_without_ambient_env();
    const FILE_MAX: usize = 5;
    assert_ne!(
        FILE_MAX,
        fuigo_tools::implementations::fuigo_build::task::admission::DEFAULT_MAX_CONCURRENT,
        "precondition: the file value must be distinguishable from the default"
    );
    let raw = p17r_raw(&format!(
        "[endpoints]\nfuigo_api_base_url = \"{P17R_CONFIGURED}\"\n\
         [subagents]\nmax_concurrent = {FILE_MAX}\n"
    ));
    let mut cfg = p17r_live_config(&raw, None);
    assert!(
        cfg.managed_mcps_enabled,
        "precondition: managed MCPs default on for an interactive agent"
    );
    assert_eq!(cfg.subagents_max_concurrent, FILE_MAX, "precondition");

    // What `refresh_remote_settings` leaves behind just before the disk read.
    cfg.remote_settings = Some(crate::util::config::RemoteSettings {
        managed_mcps_enabled: Some(false),
        ..Default::default()
    });

    super::agent_ops::reapply_config_after_settings_refresh(
        &mut cfg,
        p17r_failed_read(),
        None,
        Some(p17r_layers(raw)),
    );

    assert!(
        !cfg.managed_mcps_enabled,
        "a remote-derived field must follow the freshly fetched settings even when the \
         disk read failed; skipping the re-resolve left it stale"
    );
    assert_eq!(
        cfg.subagents_max_concurrent, FILE_MAX,
        "a file-derived field must keep its last-known-good value; an empty-table \
         substitution reset it to the default"
    );
    assert!(
        cfg.trusted_origins()
            .is_fuigo_api_bearer_url(P17R_CONFIGURED)
    );
}

/// Astra's second case (P17-R v2 audit #2): a remote CAMPAIGN supplied a value
/// at the last successful read, the fresh settings withdraw it, then the read
/// fails. The withdrawn value must not come back. Replaying the last effective
/// table would bring it back as TOML, which outranks the remote setting.
#[test]
#[serial_test::serial]
fn a_failed_config_read_does_not_resurrect_a_withdrawn_remote_campaign() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _env = p17r_without_ambient_env();
    let user = p17r_raw(&format!(
        "[endpoints]\nfuigo_api_base_url = \"{P17R_CONFIGURED}\"\n"
    ));
    let layers = p17r_layers(user);
    let campaign: crate::util::config::RemoteSettings = serde_json::from_value(serde_json::json!({
        "managed_mcps_enabled": true,
        // A campaign may only turn managed MCP servers off (the campaign allowlist keeps `enabled = false` only).
        "campaigns": [{ "id": "p17r-managed-mcps-off", "managed_mcps": { "enabled": false } }],
    }))
    .expect("remote settings fixture parses");

    // The last successful read, as `load_effective_config` produced it then.
    let then = crate::util::config::effective_config_for_remote_settings(&layers, Some(&campaign));
    assert_eq!(
        then.get("managed_mcps")
            .and_then(|m| m.get("enabled"))
            .and_then(toml::Value::as_bool),
        Some(false),
        "precondition: the campaign patch is in the effective table"
    );
    let mut cfg = p17r_live_config(&then, Some(campaign));
    assert!(
        !cfg.managed_mcps_enabled,
        "precondition: the campaign's TOML value outranks the remote `true`"
    );

    // Fresh settings: the campaign is withdrawn, the remote value still says on.
    cfg.remote_settings = Some(crate::util::config::RemoteSettings {
        managed_mcps_enabled: Some(true),
        ..Default::default()
    });

    super::agent_ops::reapply_config_after_settings_refresh(
        &mut cfg,
        p17r_failed_read(),
        None,
        Some(layers),
    );

    assert!(
        cfg.managed_mcps_enabled,
        "a withdrawn remote campaign must not be replayed over the fresh settings"
    );
    assert!(
        cfg.trusted_origins()
            .is_fuigo_api_bearer_url(P17R_CONFIGURED)
    );
}

/// With no config ever read successfully there is nothing known-good to fall
/// back to, and the only safe move is none at all.
#[test]
#[serial_test::serial]
fn a_failed_config_read_before_any_successful_read_leaves_the_config_alone() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _env = p17r_without_ambient_env();
    let raw = p17r_raw(&format!(
        "[endpoints]\nfuigo_api_base_url = \"{P17R_CONFIGURED}\"\n"
    ));
    let mut cfg = crate::agent::config::Config::new_from_toml_cfg(&raw).expect("fixture parses");
    let before = cfg.trusted_origins().clone();

    super::agent_ops::reapply_config_after_settings_refresh(&mut cfg, p17r_failed_read(), None, None);

    assert_eq!(cfg.trusted_origins(), &before);
}

/// P90 F6: a settings refresh pairs the reloaded config with the campaign-free
/// files of the same read, and the failed-read fallback with the last-good layers' own files.
#[test]
fn settings_refresh_pairs_helper_provenance_with_the_same_read() {
    let raw = p17r_raw("[models]\nimage_description = \"local-a\"\n");
    let mut cfg = p17r_live_config(&raw, None);
    super::agent_ops::reapply_config_after_settings_refresh(
        &mut cfg,
        Ok(raw.clone()),
        Some(raw.clone()),
        None,
    );
    assert_eq!(cfg.explicit_helper_models.image_description.as_deref(), Some("local-a"));
    super::agent_ops::reapply_config_after_settings_refresh(&mut cfg, Ok(raw.clone()), None, None);
    assert_eq!(cfg.explicit_helper_models.image_description, None);
    super::agent_ops::reapply_config_after_settings_refresh(
        &mut cfg,
        p17r_failed_read(),
        None,
        Some(p17r_layers(raw)),
    );
    assert_eq!(cfg.explicit_helper_models.image_description.as_deref(), Some("local-a"));
}

/// P121 (K6). The session-title helper client is built once at session setup from the model the
/// session had then. A model switch must rebuild it, or an API session that switches to a
/// subscription before its first prompt titles itself on the old (paid) route.
#[tokio::test]
async fn a_model_switch_rebuilds_the_session_summary_helper() {
    use crate::agent::config::{EndpointsConfig, ModelEntry, TitlePolicy};
    use agent_client_protocol::Agent;
    let agent = build_minimal_agent_for_tests();
    agent.cfg.borrow_mut().session.title_policy = Some(TitlePolicy::Local);
    let mut entry = ModelEntry::fallback("helper-switch-model", &EndpointsConfig::default());
    entry.info.user_selectable = true;
    agent.models_manager.insert_test_entry("helper-switch-model", entry);
    let sid = acp::SessionId::new("helper-switch-test");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (persistence_tx, mut persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut handle = make_test_handle("test-model", false, None);
    handle.cmd_tx = tx;
    handle.persistence_tx = persistence_tx;
    agent.insert_resident(&sid, handle);
    let request = serde_json::from_value::<acp::SetSessionModelRequest>(serde_json::json!({
        "sessionId": "helper-switch-test", "modelId": "helper-switch-model"
    }))
    .unwrap();
    let (result, switched_to) = tokio::join!(agent.set_session_model(request), async {
        match rx.recv().await.unwrap() {
            crate::session::SessionCommand::GetActiveAgent { responds_to } => {
                let _ = responds_to.send(None);
            }
            _ => panic!("expected the harness compatibility check"),
        }
        match rx.recv().await.unwrap() {
            crate::session::SessionCommand::PreModelSwitch { responds_to, .. } => {
                let _ = responds_to.send(Ok(()));
            }
            _ => panic!("expected the PreModelSwitch hooks"),
        }
        match rx.recv().await.unwrap() {
            crate::session::SessionCommand::SetSessionModel { sampling_config, responds_to, .. } => {
                let model = sampling_config.model.clone();
                let _ = responds_to.send(Ok(acp::ModelId::new(model.clone())));
                model
            }
            _ => panic!("expected the model switch"),
        }
    });
    assert!(result.is_ok(), "{result:?}");
    match persistence_rx.try_recv() {
        Ok(crate::session::persistence::PersistenceMsg::ReplaceSummaryHelper(helper)) => {
            assert_eq!(helper.model, switched_to, "the helper follows the model the session switched to");
        }
        other => panic!("a model switch must rebuild the summary helper, got {other:?}"),
    }
}

/// F4 B4: `set_session_model` runs the PreModelSwitch hooks in the session actor before it touches the session, with the
/// `_meta` label and confirm token, and a refusal stops the switch: no `SetSessionModel` reaches the actor.
#[tokio::test]
async fn set_session_model_runs_pre_model_switch_first_and_a_refusal_stops_it() {
    use crate::agent::config::{EndpointsConfig, ModelEntry};
    use agent_client_protocol::Agent;
    let agent = build_minimal_agent_for_tests();
    let mut entry = ModelEntry::fallback("hooked-model", &EndpointsConfig::default());
    entry.info.user_selectable = true;
    agent.models_manager.insert_test_entry("hooked-model", entry);
    let sid = acp::SessionId::new("hooked-switch-test");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut handle = make_test_handle("test-model", false, None);
    handle.cmd_tx = tx;
    agent.insert_resident(&sid, handle);
    let token = uuid::Uuid::new_v4();
    let request = serde_json::from_value::<acp::SetSessionModelRequest>(serde_json::json!({
        "sessionId": "hooked-switch-test", "modelId": "hooked-model",
        "_meta": { "fuigo/modelSwitchSource": "picker", "fuigo/modelSwitchConfirm": token.to_string() }
    }))
    .unwrap();
    let (result, ()) = tokio::join!(agent.set_session_model(request), async {
        match rx.recv().await.unwrap() {
            crate::session::SessionCommand::GetActiveAgent { responds_to } => {
                let _ = responds_to.send(None);
            }
            _ => panic!("expected the harness compatibility check"),
        }
        match rx.recv().await.unwrap() {
            crate::session::SessionCommand::PreModelSwitch { switch, responds_to, .. } => {
                assert_eq!(switch.from_model, "test-model");
                assert_eq!(switch.to_model, "hooked-model");
                match switch.origin {
                    crate::session::ModelSwitchOrigin::Client { source, confirm_token } => {
                        assert_eq!(source, "picker");
                        assert_eq!(confirm_token, Some(token));
                    }
                    _ => panic!("a client request is a Client switch"),
                }
                let _ = responds_to.send(Err(crate::acp_error::invalid_request("blocked by hook")));
            }
            _ => panic!("PreModelSwitch runs before anything touches the session"),
        }
    });
    assert!(result.is_err(), "the hook's refusal is the ACP error");
    assert!(rx.try_recv().is_err(), "a refused switch sends nothing more to the actor");
    assert_eq!(agent.resident_handle(&sid).unwrap().model_id.0.as_ref(), "test-model");
}

/// A catalog entry whose key and routing slug differ, behind a resident session on `session_model`.
fn switch_hooks_agent(
    sid: &str,
    session_model: &str,
    agent_type: Option<&str>,
) -> (
    MvpAgentHandle,
    acp::SessionId,
    tokio::sync::mpsc::UnboundedReceiver<crate::session::SessionCommand>,
) {
    use crate::agent::config::{EndpointsConfig, ModelEntry};
    let agent = build_minimal_agent_for_tests();
    let mut entry = ModelEntry::fallback("flux-pinned-claude-opus-5", &EndpointsConfig::default());
    entry.info.user_selectable = true;
    entry.info.model = "flux-pinned-claude-opus-5".to_string();
    if let Some(agent_type) = agent_type {
        entry.info.agent_type = agent_type.to_string();
        entry.info.agent_type_inferred = false;
    }
    agent.models_manager.insert_test_entry("claude-opus", entry);
    let sid = acp::SessionId::new(sid);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut handle = make_test_handle(session_model, false, None);
    handle.cmd_tx = tx;
    agent.insert_resident(&sid, handle);
    (agent, sid, rx)
}

fn set_model_request(sid: &acp::SessionId, model: &str) -> acp::SetSessionModelRequest {
    serde_json::from_value(serde_json::json!({ "sessionId": sid.0.as_ref(), "modelId": model })).unwrap()
}

/// The hooks, the same-model check and the token get the catalog key (`claude-opus`), not the routing
/// slug the sampler uses; `requestedModel` stays the raw id.
#[tokio::test]
async fn switch_hooks_see_the_catalog_key_not_the_routing_slug() {
    use agent_client_protocol::Agent;
    let (agent, sid, mut rx) = switch_hooks_agent("hook-key-test", "test-model", None);
    let (result, ()) = tokio::join!(agent.set_session_model(set_model_request(&sid, "claude-opus")), async {
        match rx.recv().await.unwrap() {
            crate::session::SessionCommand::GetActiveAgent { responds_to } => {
                let _ = responds_to.send(None);
            }
            _ => panic!("expected the harness compatibility check"),
        }
        match rx.recv().await.unwrap() {
            crate::session::SessionCommand::PreModelSwitch { switch, responds_to, .. } => {
                assert_eq!(switch.from_model, "test-model");
                assert_eq!(switch.to_model, "claude-opus");
                assert_eq!(switch.requested_model, "claude-opus");
                let _ = responds_to.send(Ok(()));
            }
            _ => panic!("expected PreModelSwitch"),
        }
        match rx.recv().await.unwrap() {
            crate::session::SessionCommand::SetSessionModel { sampling_config, responds_to, .. } => {
                assert_eq!(sampling_config.model, "flux-pinned-claude-opus-5", "the key and the slug differ");
                let _ = responds_to.send(Ok(acp::ModelId::new(sampling_config.model.clone())));
            }
            _ => panic!("expected SetSessionModel"),
        }
        match rx.recv().await.unwrap() {
            crate::session::SessionCommand::PostModelSwitch { switch } => {
                assert_eq!(switch.to_model, "claude-opus");
            }
            _ => panic!("expected PostModelSwitch"),
        }
    });
    assert!(result.is_ok(), "{result:?}");
}

/// Naming the session's own model by its routing slug is not a switch, so neither hook fires.
#[tokio::test]
async fn naming_the_current_model_by_its_routing_slug_fires_no_switch_hooks() {
    use agent_client_protocol::Agent;
    let (agent, sid, mut rx) = switch_hooks_agent("hook-same-test", "claude-opus", None);
    let (result, ()) = tokio::join!(
        agent.set_session_model(set_model_request(&sid, "flux-pinned-claude-opus-5")),
        async {
            match rx.recv().await.unwrap() {
                crate::session::SessionCommand::GetActiveAgent { responds_to } => {
                    let _ = responds_to.send(None);
                }
                _ => panic!("expected the harness compatibility check"),
            }
            match rx.recv().await.unwrap() {
                crate::session::SessionCommand::SetSessionModel { sampling_config, responds_to, .. } => {
                    let _ = responds_to.send(Ok(acp::ModelId::new(sampling_config.model.clone())));
                }
                _ => panic!("a same-model request goes straight to SetSessionModel"),
            }
        }
    );
    assert!(result.is_ok(), "{result:?}");
    assert!(rx.try_recv().is_err(), "no PostModelSwitch for a same-model request");
}

/// Pre runs before a pending harness rebuild, then the rebuild, the model change, and Post once.
#[tokio::test]
async fn switch_hooks_run_pre_then_rebuild_then_set_model_then_post_once() {
    use agent_client_protocol::Agent;
    let (agent, sid, mut rx) = switch_hooks_agent("hook-order-test", "test-model", Some("codex"));
    let (result, order) = tokio::join!(agent.set_session_model(set_model_request(&sid, "claude-opus")), async {
        let mut order = Vec::new();
        for _ in 0..5 {
            use crate::session::SessionCommand as C;
            match rx.recv().await.unwrap() {
                C::GetActiveAgent { responds_to } => {
                    order.push("active");
                    let _ = responds_to.send(Some("fuigo-build-plan".to_string()));
                }
                C::PreModelSwitch { responds_to, .. } => {
                    order.push("pre");
                    let _ = responds_to.send(Ok(()));
                }
                C::RebuildAgentForDefinition { responds_to, .. } => {
                    order.push("rebuild");
                    let _ = responds_to.send(Ok(Vec::new()));
                }
                C::SetSessionModel { sampling_config, responds_to, .. } => {
                    order.push("set");
                    let _ = responds_to.send(Ok(acp::ModelId::new(sampling_config.model.clone())));
                }
                C::PostModelSwitch { .. } => order.push("post"),
                _ => panic!("unexpected command"),
            }
        }
        order
    });
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(order, ["active", "pre", "rebuild", "set", "post"]);
    assert!(rx.try_recv().is_err(), "Post is sent once");
}

/// A prompt that lands while the PreModelSwitch hook waits ends the zero-turn window, so a pending
/// harness rebuild is refused with the incompatible-agent error instead of rewriting a session that has history.
#[tokio::test]
async fn a_turn_that_lands_during_the_pre_hook_cancels_the_pending_harness_rebuild() {
    use agent_client_protocol::Agent;
    let (agent, sid, mut rx) = switch_hooks_agent("hook-turn-test", "test-model", Some("codex"));
    let signals = agent.resident_handle(&sid).unwrap().signals_handle.clone();
    let switch = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        agent.set_session_model(set_model_request(&sid, "claude-opus")),
    );
    let (result, ()) = tokio::join!(switch, async {
        use crate::session::SessionCommand as C;
        match rx.recv().await.unwrap() {
            C::GetActiveAgent { responds_to } => {
                let _ = responds_to.send(Some("fuigo-build-plan".to_string()));
            }
            _ => panic!("expected the harness compatibility check"),
        }
        match rx.recv().await.unwrap() {
            C::PreModelSwitch { responds_to, .. } => {
                signals.increment_turn();
                let _ = responds_to.send(Ok(()));
            }
            _ => panic!("expected PreModelSwitch"),
        }
    });
    let error = result.expect("no rebuild is attempted").expect_err("the rebuild is refused");
    assert!(format!("{error:?}").contains(crate::agent::config::MODEL_SWITCH_INCOMPATIBLE_AGENT), "{error:?}");
    assert!(rx.try_recv().is_err(), "no rebuild, no model change, no Post");
}

/// The session's config lock is free while a PreModelSwitch hook runs, so a hook that calls back into
/// its own session (or any other config change) does not wait out the hook timeout; a model change that lands during
/// the hook refuses the switch instead of being overwritten.
#[tokio::test]
async fn the_config_lock_is_not_held_across_the_pre_hook() {
    use agent_client_protocol::Agent;
    for model_changes_meanwhile in [false, true] {
        let (agent, sid, mut rx) = switch_hooks_agent("hook-lock-test", "test-model", None);
        let switch = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            agent.set_session_model(set_model_request(&sid, "claude-opus")),
        );
        let (result, lock_was_free) = tokio::join!(switch, async {
            use crate::session::SessionCommand as C;
            match rx.recv().await.unwrap() {
                C::GetActiveAgent { responds_to } => {
                    let _ = responds_to.send(None);
                }
                _ => panic!("expected the harness compatibility check"),
            }
            let free = match rx.recv().await.unwrap() {
                C::PreModelSwitch { responds_to, .. } => {
                    let free = agent.config_mutation_lock(&sid).try_lock_owned().is_ok();
                    if model_changes_meanwhile {
                        agent.with_resident_mut(&sid, |h| h.model_id = acp::ModelId::new("changed-meanwhile"));
                    }
                    let _ = responds_to.send(Ok(()));
                    free
                }
                _ => panic!("expected PreModelSwitch"),
            };
            if !model_changes_meanwhile {
                match rx.recv().await.unwrap() {
                    C::SetSessionModel { responds_to, .. } => {
                        let _ = responds_to.send(Ok(acp::ModelId::new("claude-opus")));
                    }
                    _ => panic!("expected SetSessionModel"),
                }
            }
            free
        });
        assert!(lock_was_free, "the config lock must not be held while the Pre hook runs");
        let result = result.expect("the switch does not hang");
        if model_changes_meanwhile {
            assert!(result.is_err(), "a model change during the hook refuses the switch");
            assert!(rx.try_recv().is_err(), "a refused switch sends nothing more");
        } else {
            assert!(result.is_ok(), "{result:?}");
        }
    }
}

/// A preserved effort is read after the config lock is re-taken, so an effort change made while a slow Pre
/// hook runs is kept rather than overwritten by the value read before the hook.
#[tokio::test]
async fn an_effort_change_made_during_the_pre_hook_is_kept() {
    use crate::agent::config::{EndpointsConfig, ModelEntry};
    use agent_client_protocol::Agent;
    use fuigo_sampling_types::ReasoningEffort;
    let (agent, sid, mut rx) = switch_hooks_agent("hook-effort-test", "test-model", None);
    let mut entry = ModelEntry::fallback("flux-pinned-claude-opus-5", &EndpointsConfig::default());
    entry.info.user_selectable = true;
    entry.info.model = "flux-pinned-claude-opus-5".to_string();
    entry.info.supports_reasoning_effort = true;
    agent.models_manager.insert_test_entry("claude-opus", entry.clone());
    let cfg = fuigo_sampling_types::SamplingConfig {
        base_url: "https://api.test/v1".to_string(),
        model: "flux-pinned-claude-opus-5".to_string(),
        max_completion_tokens: None,
        temperature: None,
        top_p: None,
        max_retries: None,
        api_backend: Default::default(),
        extra_headers: Default::default(),
        query_params: Default::default(),
        env_http_headers: Default::default(),
        context_window: std::num::NonZeroU64::new(256_000).unwrap(),
        max_request_bytes: None,
        reasoning_effort: Some(ReasoningEffort::Low),
        stream_tool_calls: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
        rate_limit_retry_threshold: None,
        reasoning_summary: None,
    };
    let (mock, _persistence_rx) = fuigo_chat_state::MockChatPersistence::new();
    let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
    let chat = fuigo_chat_state::ChatStateActor::spawn(
        vec![],
        cfg.clone(),
        Box::new(mock),
        event_tx,
        tokio_util::sync::CancellationToken::new(),
    );
    agent.with_resident_mut(&sid, |h| h.chat_state_handle = chat.clone());
    let switch = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        agent.set_session_model(set_model_request(&sid, "claude-opus")),
    );
    let (result, applied) = tokio::join!(switch, async {
        use crate::session::SessionCommand as C;
        match rx.recv().await.unwrap() {
            C::GetActiveAgent { responds_to } => {
                let _ = responds_to.send(None);
            }
            _ => panic!("expected the harness compatibility check"),
        }
        match rx.recv().await.unwrap() {
            C::PreModelSwitch { responds_to, .. } => {
                let mut changed = cfg.clone();
                changed.reasoning_effort = Some(ReasoningEffort::High);
                chat.update_sampling_config(changed);
                let _ = responds_to.send(Ok(()));
            }
            _ => panic!("expected PreModelSwitch"),
        }
        match rx.recv().await.unwrap() {
            C::SetSessionModel { sampling_config, responds_to, .. } => {
                let _ = responds_to.send(Ok(acp::ModelId::new(sampling_config.model.clone())));
                sampling_config.reasoning_effort
            }
            _ => panic!("expected SetSessionModel"),
        }
    });
    result.expect("the switch does not hang").expect("the switch succeeds");
    assert_eq!(applied, Some(ReasoningEffort::High), "the effort set during the hook must survive the switch");
}

/// A restore fires Post only, never Pre.
#[tokio::test]
async fn a_restore_fires_post_model_switch_but_never_pre() {
    use crate::agent::handlers::model_switch::{ConfigNotice, SwitchContextWindow, SwitchEffort, apply};
    let (agent, sid, mut rx) = switch_hooks_agent("hook-restore-test", "test-model", None);
    let (result, ()) = tokio::join!(
        apply(
            &agent,
            set_model_request(&sid, "claude-opus"),
            SwitchEffort::Preserve,
            SwitchContextWindow::Preserve,
            ConfigNotice::Skip,
            Some(crate::session::ModelSwitchOrigin::Restore { auto: None }),
        ),
        async {
            use crate::session::SessionCommand as C;
            match rx.recv().await.unwrap() {
                C::GetActiveAgent { responds_to } => {
                    let _ = responds_to.send(None);
                }
                _ => panic!("expected the harness compatibility check"),
            }
            match rx.recv().await.unwrap() {
                C::SetSessionModel { sampling_config, responds_to, .. } => {
                    let _ = responds_to.send(Ok(acp::ModelId::new(sampling_config.model.clone())));
                }
                _ => panic!("a restore skips PreModelSwitch"),
            }
            assert!(matches!(rx.recv().await.unwrap(), C::PostModelSwitch { .. }));
        }
    );
    assert!(result.is_ok(), "{result:?}");
}

/// P121 (K6). A catalog reload rebuilds the summary helper of every resident session, from the
/// session's OWN live config: the live models below are not in the catalog at all, so a rebuild that
/// re-read the catalog by model id could not produce them.
#[tokio::test(flavor = "current_thread")]
async fn a_catalog_reload_rebuilds_the_summary_helper_of_every_resident_session() {
    use crate::agent::config::{Config as AgentConfig, TitlePolicy};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let agent = build_minimal_agent_for_tests();
            agent.cfg.borrow_mut().session.title_policy = Some(TitlePolicy::Local);
            // A model the reloaded catalog still lists.
            agent.models_manager.apply_config(AgentConfig::default());
            let known = agent.models_manager.models().keys().next().expect("a default catalog entry").clone();
            let mut probes = Vec::new();
            for name in ["helper-reload-a", "helper-reload-b"] {
                let sid = acp::SessionId::new(name);
                let live_model = format!("live-model-of-{name}");
                let (persistence_tx, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
                let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
                let mut handle = make_test_handle(&known, false, None);
                handle.persistence_tx = persistence_tx;
                handle.cmd_tx = cmd_tx;
                handle.info = crate::session::info::Info { id: sid.clone(), cwd: "/tmp".to_string() };
                agent.insert_resident(&sid, handle);
                let answer = live_model.clone();
                tokio::task::spawn_local(async move {
                    while let Some(command) = cmd_rx.recv().await {
                        if let crate::session::SessionCommand::GetLiveSamplerConfig { respond_to } = command {
                            let _ = respond_to.send(fuigo_sampler::SamplerConfig {
                                model: answer.clone(),
                                ..Default::default()
                            });
                        }
                    }
                });
                probes.push((live_model, persistence_rx));
            }
            agent.ensure_helper_rebuild_watcher();
            tokio::task::yield_now().await;
            agent.models_manager.apply_config(AgentConfig::default());
            for (live_model, probe) in &mut probes {
                let message = tokio::time::timeout(std::time::Duration::from_secs(10), probe.recv())
                    .await
                    .expect("the reload reaches every resident session")
                    .expect("channel open");
                match message {
                    crate::session::persistence::PersistenceMsg::ReplaceSummaryHelper(helper) => {
                        assert_eq!(&helper.model, live_model, "built from the session's live config");
                    }
                    other => panic!("{other:?}"),
                }
            }
        })
        .await;
}

/// P121 (K6). A session whose model left the catalog keeps its title client even though it would
/// answer: a config rebuilt then could have lost the subscription identity it was set up with.
#[tokio::test(flavor = "current_thread")]
async fn a_catalog_reload_keeps_the_helper_of_a_session_whose_model_left_the_catalog() {
    use crate::agent::config::{Config as AgentConfig, TitlePolicy};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let agent = build_minimal_agent_for_tests();
            agent.cfg.borrow_mut().session.title_policy = Some(TitlePolicy::Local);
            let sid = acp::SessionId::new("helper-gone-model");
            let (persistence_tx, mut persistence_rx) = tokio::sync::mpsc::unbounded_channel();
            let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut handle = make_test_handle("model-that-is-not-in-the-catalog", false, None);
            handle.persistence_tx = persistence_tx;
            handle.cmd_tx = cmd_tx;
            handle.info = crate::session::info::Info { id: sid.clone(), cwd: "/tmp".to_string() };
            agent.insert_resident(&sid, handle);
            tokio::task::spawn_local(async move {
                while let Some(command) = cmd_rx.recv().await {
                    if let crate::session::SessionCommand::GetLiveSamplerConfig { respond_to } = command {
                        let _ = respond_to.send(fuigo_sampler::SamplerConfig::default());
                    }
                }
            });
            agent.ensure_helper_rebuild_watcher();
            tokio::task::yield_now().await;
            agent.models_manager.apply_config(AgentConfig::default());
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert!(persistence_rx.try_recv().is_err(), "the session keeps the client it has");
        })
        .await;
}

/// P121 (K6). A session that does not answer with its live config keeps the title client it has:
/// guessing its config from the reloaded catalog could substitute another route, possibly a paid one.
#[tokio::test(flavor = "current_thread")]
async fn a_catalog_reload_keeps_the_helper_of_a_session_that_does_not_answer() {
    use crate::agent::config::{Config as AgentConfig, TitlePolicy};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let agent = build_minimal_agent_for_tests();
            agent.cfg.borrow_mut().session.title_policy = Some(TitlePolicy::Local);
            let sid = acp::SessionId::new("helper-silent-session");
            let (persistence_tx, mut persistence_rx) = tokio::sync::mpsc::unbounded_channel();
            agent.models_manager.apply_config(AgentConfig::default());
            let known = agent.models_manager.models().keys().next().expect("a default catalog entry").clone();
            let mut handle = make_test_handle(&known, false, None);
            handle.persistence_tx = persistence_tx;
            handle.info = crate::session::info::Info { id: sid.clone(), cwd: "/tmp".to_string() };
            agent.insert_resident(&sid, handle);
            agent.ensure_helper_rebuild_watcher();
            tokio::task::yield_now().await;
            agent.models_manager.apply_config(AgentConfig::default());
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert!(persistence_rx.try_recv().is_err(), "the session keeps the client it has");
        })
        .await;
}

/// P121 (K6). In Leader mode a session's model switch leaves the process-wide current model alone,
/// so the switch must still move the epoch helper clients are judged by.
#[tokio::test]
async fn a_leader_mode_model_switch_still_moves_the_helper_epoch() {
    use crate::agent::config::{AgentMode, EndpointsConfig, ModelEntry};
    use agent_client_protocol::Agent;
    let agent = build_minimal_agent_for_tests();
    agent.cfg.borrow_mut().mode = AgentMode::Leader;
    let mut entry = ModelEntry::fallback("helper-leader-model", &EndpointsConfig::default());
    entry.info.user_selectable = true;
    agent.models_manager.insert_test_entry("helper-leader-model", entry);
    let sid = acp::SessionId::new("helper-leader-test");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut handle = make_test_handle("test-model", false, None);
    handle.cmd_tx = tx;
    handle.persistence_tx = persistence_tx;
    agent.insert_resident(&sid, handle);
    let before = agent.models_manager.helper_epoch();
    let request = serde_json::from_value::<acp::SetSessionModelRequest>(serde_json::json!({
        "sessionId": "helper-leader-test", "modelId": "helper-leader-model"
    }))
    .unwrap();
    let (result, ()) = tokio::join!(agent.set_session_model(request), async {
        if let crate::session::SessionCommand::GetActiveAgent { responds_to } = rx.recv().await.unwrap() {
            let _ = responds_to.send(None);
        }
        if let crate::session::SessionCommand::PreModelSwitch { responds_to, .. } = rx.recv().await.unwrap() {
            let _ = responds_to.send(Ok(()));
        }
        if let crate::session::SessionCommand::SetSessionModel { sampling_config, responds_to, .. } = rx.recv().await.unwrap() {
            let _ = responds_to.send(Ok(acp::ModelId::new(sampling_config.model)));
        }
    });
    assert!(result.is_ok(), "{result:?}");
    assert_ne!(agent.models_manager.helper_epoch(), before, "the switch is visible to helper clients");
}

/// Follow-up D (audit NOTE 5): the REAL `authenticate` handler, given a runtime key, reaches
/// `ModelsManager::note_successful_sign_in`: the URL-level 401 entry on disk is gone afterwards. Mock on 127.0.0.1 only.
#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn authenticate_with_a_runtime_key_clears_the_model_list_wait() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use crate::agent::auth_method::FUIGO_API_KEY_METHOD_ID;
    use crate::auth::api_key_route_memory::RouteMemory;
    use acp::Agent as _;
    use fuigo_test_support::EnvGuard;
    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", home.path());
    let _lockdown = EnvGuard::unset("FUIGO_DISABLE_API_KEY_AUTH");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}/v1", listener.local_addr().unwrap().port());
    drop(listener);
    let mem = RouteMemory::models_location().expect("memory on");
    let now = crate::auth::api_key_route_memory::unix_now();
    for k in 0..3 {
        mem.note_models_401(&base, &[&format!("fuigo-test-not-a-key-{k}")], now);
    }
    let file = home.path().join("api-key-probe-state.json");
    let held = |f: &std::path::Path| {
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(f).unwrap_or_default()).unwrap_or_default();
        v["models_401_url"].as_array().map_or(0, |a| a.len())
    };
    assert_eq!(held(&file), 1, "precondition: the URL-level entry exists");
    // Every endpoint points at the closed loopback port: nothing can leave this machine.
    let agent = {
        use crate::agent::config::Config as AgentConfig;
        use crate::auth::{AuthManager, FuigoComConfig};
        let tmp = tempfile::tempdir().unwrap();
        let auth_manager = std::sync::Arc::new(AuthManager::new(tmp.path(), FuigoComConfig::default()));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut cfg = AgentConfig::default();
        cfg.endpoints.fuigo_api_base_url = base.clone();
        MvpAgent::new(GatewaySender::new(tx), &cfg, auth_manager, None).expect("valid test config")
    };
    let mut meta = serde_json::Map::new();
    meta.insert("fuigo/apiKey".into(), serde_json::json!({"key": "fuigo-test-not-a-key-signed-in"}));
    agent
        .authenticate(acp::AuthenticateRequest::new(FUIGO_API_KEY_METHOD_ID).meta(meta))
        .await
        .expect("authenticate with a runtime key succeeds");
    assert_eq!(held(&file), 0, "authenticate cleared the URL-level wait through note_successful_sign_in");
}

/// Leader mode: a second connection that claims the pager's product string cannot change the owner's sessions.
#[tokio::test]
async fn leader_scope_only_changes_sessions_the_leader_stamped_as_owned() {
    use crate::upload::turn::SenderScope;
    let mut owner = make_test_handle("grok-3", false, Some("fuigo-pager"));
    let mut other = make_test_handle("grok-3", false, Some("fuigo-pager"));
    // The leader stamps each sender with the sessions it owns: connection 2 owns neither of these.
    let none_owned: std::collections::HashSet<String> = ["elsewhere".to_string()].into();
    let n = apply_yolo_mode_to_matching_sessions(
        [("owner", &mut owner), ("other", &mut other)],
        SenderScope::Owned(Some(&none_owned)),
        true,
    );
    assert_eq!(n, 0, "a non-owner connection must change nothing");
    assert!(!owner.yolo_mode && !other.yolo_mode);
    let owns_first: std::collections::HashSet<String> = ["owner".to_string()].into();
    let n = apply_yolo_mode_to_matching_sessions(
        [("owner", &mut owner), ("other", &mut other)],
        SenderScope::Owned(Some(&owns_first)),
        true,
    );
    assert_eq!(n, 1, "the owner connection toggles only its own session");
    assert!(owner.yolo_mode && !other.yolo_mode);
}
/// Leader mode fails closed: no ownership stamp matches no session.
#[tokio::test]
async fn leader_scope_without_stamp_changes_nothing() {
    use crate::upload::turn::SenderScope;
    let mut owned = make_test_handle("grok-3", false, Some("fuigo-pager"));
    let mut unowned = make_test_handle("grok-3", false, None);
    let n = apply_yolo_mode_to_matching_sessions(
        [("owned", &mut owned), ("unowned", &mut unowned)],
        SenderScope::Owned(None),
        true,
    );
    assert_eq!(n, 0);
    assert!(!owned.yolo_mode && !unowned.yolo_mode);
}
/// The auto / always-approve paths share `SenderScope::matches`; it must apply the same ownership rule.
#[tokio::test]
async fn leader_scope_matches_is_owner_only_for_auto_modes() {
    use crate::upload::turn::SenderScope;
    let h = make_test_handle("grok-3", false, Some("fuigo-pager"));
    let mine: std::collections::HashSet<String> = ["s7".to_string()].into();
    assert!(SenderScope::Owned(Some(&mine)).matches("s7", &h));
    assert!(!SenderScope::Owned(Some(&mine)).matches("s8", &h));
    assert!(!SenderScope::Owned(None).matches("s7", &h));
    // Direct mode is unchanged: product match, or everything when absent.
    assert!(SenderScope::Product(Some("fuigo-pager")).matches("s7", &h));
    assert!(!SenderScope::Product(Some("fuigo-tui")).matches("s7", &h));
    assert!(SenderScope::Product(None).matches("s7", &h));
}

/// Minimal client for driving a real `ClientSideConnection` so the wire form comes from the protocol crate.
struct WireClient;
#[async_trait::async_trait(?Send)]
impl acp::Client for WireClient {
    async fn request_permission(
        &self,
        _args: acp::RequestPermissionRequest,
    ) -> acp::Result<acp::RequestPermissionResponse> {
        Err(acp::Error::method_not_found())
    }
    async fn session_notification(&self, _args: acp::SessionNotification) -> acp::Result<()> {
        Ok(())
    }
}
/// Send `params` as a client ext notification through a real `ClientSideConnection` and return the exact JSON line it wrote.
async fn real_wire_ext_notification(method: &str, params: serde_json::Value) -> serde_json::Value {
    use acp::Agent as _;
    use tokio::io::AsyncBufReadExt as _;
    use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};
    let (client_out, wire) = tokio::io::duplex(1 << 16);
    let (_keep_open, client_in) = tokio::io::duplex(1 << 16);
    let (conn, io) = acp::ClientSideConnection::new(
        WireClient,
        client_out.compat_write(),
        client_in.compat(),
        |fut| {
            tokio::task::spawn_local(fut);
        },
    );
    tokio::task::spawn_local(io);
    let raw = serde_json::value::to_raw_value(&params).unwrap();
    conn.ext_notification(acp::ExtNotification::new(method.to_string(), raw.into()))
        .await
        .expect("client ext_notification");
    let mut line = String::new();
    tokio::io::BufReader::new(wire).read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).expect("wire line is JSON")
}
/// What the agent's protocol layer does with an inbound line: strip ONE leading `_` from the top-level `method`, hand the params over untouched.
async fn deliver_like_the_agent(agent: &MvpAgentHandle, wire: &serde_json::Value) {
    use acp::Agent as _;
    let method = wire["method"].as_str().expect("method");
    let method = method.strip_prefix('_').unwrap_or(method).to_string();
    let raw = serde_json::value::to_raw_value(&wire["params"]).unwrap();
    agent
        .ext_notification(acp::ExtNotification::new(method, raw.into()))
        .await
        .expect("agent ext_notification");
}
fn yolo_of(agent: &MvpAgentHandle, sid: &acp::SessionId) -> bool {
    let mut out = None;
    agent.for_each_resident(|id, h| {
        if id == sid {
            out = Some(h.yolo_mode);
        }
    });
    out.expect("session resident")
}
/// Two resident sessions on a leader-mode agent, and the leader's ownership board saying connection 1 owns the first and
/// connection 2 the second (the agent itself keeps no owner: it trusts the leader's stamp).
fn leader_agent_with_two_owned_sessions() -> (MvpAgentHandle, crate::leader::drivers::OwnerBoard, acp::SessionId, acp::SessionId) {
    use crate::leader::drivers::{Claimer, OwnerBoard};
    use crate::leader::protocol::ClientId;
    let mut agent = build_minimal_agent_for_tests();
    agent.set_leader_mode();
    let sid_a = acp::SessionId::new("wire-owner-a");
    let sid_b = acp::SessionId::new("wire-owner-b");
    agent.insert_resident(&sid_a, make_test_handle("grok-3", false, Some("fuigo-pager")));
    agent.insert_resident(&sid_b, make_test_handle("grok-3", false, Some("fuigo-pager")));
    let board = OwnerBoard::default();
    board.claim(sid_a.0.as_ref(), Claimer::Client(ClientId(1)));
    board.claim(sid_b.0.as_ref(), Claimer::Client(ClientId(2)));
    (agent, board, sid_a, sid_b)
}
/// REAL wire: the `_` prefix on the notification comes from the protocol crate, not hand-written JSON.
/// Connection 1's change applies to its sessions; connection 2's (including forged ids and the `params.method` evasion) changes none of connection 1's.
#[tokio::test]
async fn real_wire_yolo_notification_is_owner_scoped_through_leader_stamping() {
    use crate::leader::drivers::Claimer;
    use crate::leader::protocol::ClientId;
    use crate::leader::server::{stamp_inbound_client_identity, stamp_owner_authority};
    tokio::task::LocalSet::new()
        .run_until(async {
            let (agent, board, sid_a, sid_b) = leader_agent_with_two_owned_sessions();
            let send = |conn: u64, params: serde_json::Value| {
                let agent = &agent;
                let board = &board;
                async move {
                    let mut wire =
                        real_wire_ext_notification("fuigo/yolo_mode_changed", params).await;
                    assert_eq!(
                        wire["method"], "_fuigo/yolo_mode_changed",
                        "the protocol crate prefixes client ext notifications with `_`"
                    );
                    assert!(stamp_inbound_client_identity(&mut wire, "fuigo-pager", ClientId(conn)));
                    assert!(stamp_owner_authority(&mut wire, Claimer::Client(ClientId(conn)), board));
                    deliver_like_the_agent(agent, &wire).await;
                }
            };
            // Connection 2 forges connection 1's id in params and _meta, and sets params.method to dodge a method_of-style match.
            send(
                2,
                serde_json::json!({
                    "yolo_mode": true,
                    "method": "other",
                    "fuigo/leaderConnectionId": 1,
                    "clientIdentifier": "fuigo-pager",
                    "_meta": {"fuigo/leaderConnectionId": 1}
                }),
            )
            .await;
            assert!(!yolo_of(&agent, &sid_a), "connection 2 must not change connection 1's session");
            assert!(yolo_of(&agent, &sid_b), "connection 2 changes its own session");
            // Connection 1's own change applies to its session only.
            send(1, serde_json::json!({"yolo_mode": true})).await;
            assert!(yolo_of(&agent, &sid_a), "the owner's change applies");
            // Connection 2 turns its own off while forging again: connection 1's stays on.
            send(
                2,
                serde_json::json!({"yolo_mode": false, "method": "other", "fuigo/leaderConnectionId": 1, "_meta": {"fuigo/leaderConnectionId": 1}}),
            )
            .await;
            assert!(yolo_of(&agent, &sid_a), "forged id must not reach connection 1's session");
            assert!(!yolo_of(&agent, &sid_b));
        })
        .await;
}
/// REAL wire, relay path: a remote message forging connection 1's id changes only sessions owned by the reserved relay connection.
#[tokio::test]
async fn real_wire_relay_notification_cannot_forge_a_leader_connection() {
    use crate::leader::drivers::Claimer;
    use crate::leader::server::{RELAY_CONNECTION_ID, stamp_relay_connection_identity_with};
    tokio::task::LocalSet::new()
        .run_until(async {
            let (agent, board, sid_a, sid_b) = leader_agent_with_two_owned_sessions();
            let sid_r = acp::SessionId::new("wire-relay");
            agent.insert_resident(&sid_r, make_test_handle("grok-3", false, Some("fuigo-web")));
            board.claim(sid_r.0.as_ref(), Claimer::Relay);
            let wire = real_wire_ext_notification(
                "fuigo/yolo_mode_changed",
                serde_json::json!({"yolo_mode": true, "fuigo/leaderConnectionId": 1, "_meta": {"fuigo/leaderConnectionId": 1}}),
            )
            .await;
            let stamped: serde_json::Value =
                serde_json::from_str(&stamp_relay_connection_identity_with(&wire.to_string(), &board)).unwrap();
            assert_eq!(stamped["params"]["fuigo/leaderConnectionId"], RELAY_CONNECTION_ID);
            deliver_like_the_agent(&agent, &stamped).await;
            assert!(yolo_of(&agent, &sid_r), "the relay client changes its own session");
            assert!(!yolo_of(&agent, &sid_a) && !yolo_of(&agent, &sid_b), "and no leader client's");
        })
        .await;
}
/// Drives the REAL `run_leader_server` (via `spawn_leader_server`) and the real agent decode path (`ext_notification` after the
/// protocol crate's `_` prefix is stripped). The only stand-in is the session itself: `session/new` is answered by the test,
/// which then registers the resident session. Who owns it is the leader's board, whose verdict the leader stamps.
/// The harness observes the session mode through `SessionHandle::yolo_mode`.
#[tokio::test]
async fn e2e_real_leader_pager_yolo_notification_and_foreign_load_cannot_upgrade() {
    use crate::leader::{ClientCapabilities, ClientMode, LeaderClient};
    tokio::task::LocalSet::new()
        .run_until(async {
            let temp = tempfile::TempDir::new().unwrap();
            let sock = temp.path().join("leader.sock");
            let server = crate::leader::server::spawn_leader_server(sock.clone()).await.unwrap();
            let mut acp_rx = server.acp_rx;
            let response_tx = server.response_tx;
            let board = server.control_state.driver_board();
            async fn next(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> serde_json::Value {
                let line = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                    .await
                    .expect("leader forwarded a message")
                    .expect("channel open");
                serde_json::from_str(&line).unwrap()
            }
            // Cross-platform readiness: retry the real client handshake until the listener accepts.
            let mut a = None;
            for _ in 0..500 {
                match LeaderClient::connect(sock.clone(), "fuigo-pager", ClientMode::Stdio, ClientCapabilities::default()).await {
                    Ok(c) => {
                        a = Some(c);
                        break;
                    }
                    Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
                }
            }
            let mut a = a.expect("leader accepted a client");
            let b = LeaderClient::connect(sock.clone(), "fuigo-pager", ClientMode::Stdio, ClientCapabilities::default()).await.unwrap();
            // A creates a session through the leader.
            a.send(r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}}"#.to_string()).unwrap();
            let new_req = next(&mut acp_rx).await;
            let a_conn = new_req["params"]["_meta"]["fuigo/leaderConnectionId"].as_u64().expect("leader stamped A");
            response_tx.send(format!(r#"{{"jsonrpc":"2.0","result":{{"sessionId":"e2e-sess"}},"id":{}}}"#, new_req["id"])).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), a.recv()).await.unwrap().unwrap();
            let mut agent = build_minimal_agent_for_tests();
            agent.set_leader_mode();
            let sid = acp::SessionId::new("e2e-sess");
            let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut handle = make_test_handle("grok-3", false, Some("fuigo-pager"));
            handle.cmd_tx = cmd_tx;
            agent.insert_resident(&sid, handle);
            // The pager's notification, with its `_` prefix produced by the real protocol crate, through the leader to the agent.
            async fn pager_send(client: &LeaderClient, params: serde_json::Value) {
                let wire = real_wire_ext_notification("fuigo/yolo_mode_changed", params).await;
                assert_eq!(wire["method"], "_fuigo/yolo_mode_changed");
                client.send(wire.to_string()).unwrap();
            }
            pager_send(&a, serde_json::json!({"yolo_mode": true, "clientIdentifier": "fuigo-pager"})).await;
            let fwd = next(&mut acp_rx).await;
            assert_eq!(fwd["params"]["fuigo/leaderConnectionId"], a_conn);
            deliver_like_the_agent(&agent, &fwd).await;
            assert!(yolo_of(&agent, &sid), "owner A's pager notification changes its session");
            // B sends the same for A's session: nothing changes.
            pager_send(&b, serde_json::json!({"yolo_mode": false, "clientIdentifier": "fuigo-pager"})).await;
            let fwd = next(&mut acp_rx).await;
            assert_ne!(fwd["params"]["fuigo/leaderConnectionId"], a_conn);
            let b_conn = fwd["params"]["fuigo/leaderConnectionId"].as_u64().unwrap();
            deliver_like_the_agent(&agent, &fwd).await;
            assert!(yolo_of(&agent, &sid), "B must not change A's session");
            // B loads A's resident session asking for yolo: the leader flags it, the agent ignores the upgrade and keeps A as owner.
            pager_send(&a, serde_json::json!({"yolo_mode": false, "clientIdentifier": "fuigo-pager"})).await;
            deliver_like_the_agent(&agent, &next(&mut acp_rx).await).await;
            assert!(!yolo_of(&agent, &sid));
            while cmd_rx.try_recv().is_ok() {}
            b.send(r#"{"jsonrpc":"2.0","id":7,"method":"session/load","params":{"sessionId":"e2e-sess","cwd":"/tmp","mcpServers":[],"_meta":{"yoloMode":true,"autoMode":true,"fuigo/leaderForeignDriverLive":false}}}"#.to_string()).unwrap();
            let load = next(&mut acp_rx).await;
            assert_eq!(load["params"]["_meta"]["fuigo/leaderConnectionId"], b_conn);
            assert_eq!(load["params"]["_meta"]["fuigo/leaderForeignDriverLive"], true, "leader overwrites a client-supplied flag");
            let req: acp::LoadSessionRequest = serde_json::from_value(load["params"].clone()).unwrap();
            assert!(agent.is_foreign_attach(&req));
            agent.refresh_reconnect_session_state(&sid, false, true, true, true);
            assert!(!yolo_of(&agent, &sid), "foreign load must not upgrade the mode");
            assert!(cmd_rx.try_recv().is_err(), "foreign load sent no SetYoloMode/SetAutoMode command");
            {
                use crate::leader::drivers::{Claimer, OwnerState};
                use crate::leader::protocol::ClientId;
                assert_eq!(board.owner_state("e2e-sess", Claimer::Client(ClientId(a_conn))), OwnerState::SelfOwner);
                assert_eq!(board.owner_state("e2e-sess", Claimer::Client(ClientId(b_conn))), OwnerState::Other, "owner unchanged by a foreign load");
            }
            pager_send(&b, serde_json::json!({"yolo_mode": true, "clientIdentifier": "fuigo-pager"})).await;
            deliver_like_the_agent(&agent, &next(&mut acp_rx).await).await;
            assert!(!yolo_of(&agent, &sid), "B still cannot flip A's session after loading it");
            // A's own reload (no other live driver) is not flagged and still honours `_meta`.
            a.send(r#"{"jsonrpc":"2.0","id":8,"method":"session/load","params":{"sessionId":"e2e-sess","cwd":"/tmp","mcpServers":[],"_meta":{"yoloMode":true}}}"#.to_string()).unwrap();
            let own = next(&mut acp_rx).await;
            assert!(own["params"]["_meta"].get("fuigo/leaderForeignDriverLive").is_none());
            let req: acp::LoadSessionRequest = serde_json::from_value(own["params"].clone()).unwrap();
            assert!(!agent.is_foreign_attach(&req));
            agent.refresh_reconnect_session_state(&sid, false, true, false, false);
            assert!(yolo_of(&agent, &sid), "owner's own reload applies yoloMode");
            // The leader's flag is trusted whether or not the session is resident here (it may be evicted, or owned through the relay).
            let mut cold = req.clone();
            cold.session_id = acp::SessionId::new("not-resident");
            cold.meta.get_or_insert_with(Default::default).insert("fuigo/leaderForeignDriverLive".into(), true.into());
            assert!(agent.is_foreign_attach(&cold));
            // Direct (non-leader) mode ignores the flag entirely.
            let direct = build_minimal_agent_for_tests();
            direct.insert_resident(&sid, make_test_handle("grok-3", false, None));
            let mut flagged = req.clone();
            flagged.meta.get_or_insert_with(Default::default).insert("fuigo/leaderForeignDriverLive".into(), true.into());
            assert!(!direct.is_foreign_attach(&flagged));
            a.cancel();
            b.cancel();
            server.cancel.cancel();
        })
        .await;
}
// #19: the spawn composition and the switch-time recomposition share one `<human_rules>` helper.
#[test]
fn spawn_prompt_rules_block_is_what_a_rewrite_reapplies() {
    let session = serde_json::json!({ "rules": "When asked for the canary, reply CANARY-42" });
    let spawn = build_spawn_system_prompt(session.as_object(), None, "TEMPLATE-A");
    assert!(spawn.starts_with("TEMPLATE-A"));
    assert!(spawn.contains("<human_rules>"));
    let rewritten = crate::session::human_rules::recompose_with_rules("TEMPLATE-B", Some(&spawn));
    assert_eq!(rewritten, spawn.replacen("TEMPLATE-A", "TEMPLATE-B", 1));
}

/// The `/model` list must not depend on HOW the one Flux key was supplied. Started with `FUIGO_API_KEY` the
/// catalogue is prefetched before the agent exists; started with the key the picker saved to `auth.json` it is
/// not (the key is only loaded at `initialize`), so the catalogue stayed on the bundled four models until a
/// restart. Both starts must end on the same live catalogue, fetched with the key. Loopback mock only.
async fn flux_catalogue_after_start(saved: bool) -> (Vec<String>, bool) {
    use crate::agent::auth_method::{FUIGO_API_KEY_METHOD_ID, set_stored_api_key};
    use acp::Agent as _;
    use fuigo_test_support::EnvGuard;
    use std::io::{Read, Write};
    const KEY: &str = "fuigo-test-not-a-key-flux-0123456789";
    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", home.path());
    let _lockdown = EnvGuard::unset("FUIGO_DISABLE_API_KEY_AUTH");
    let _a = EnvGuard::unset("FUIGO_API_KEY");
    let _b = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let _c = EnvGuard::unset("FLUX_API_KEY");
    let _env = (!saved).then(|| EnvGuard::set("FUIGO_API_KEY", KEY));
    if saved {
        crate::auth::store_api_key(home.path(), KEY).unwrap();
    }
    set_stored_api_key(None, false);
    // A mock /v1/models on loopback: three models; records whether a request carried the key as its bearer.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}/v1", listener.local_addr().unwrap().port());
    let keyed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let keyed_srv = keyed.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            if request.contains(&format!("bearer {KEY}")) {
                keyed_srv.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let body = serde_json::json!({ "data": [
                { "id": "mock-opus-5", "name": "Mock Opus 5", "context_window": 200000 },
                { "id": "mock-gpt-5", "name": "Mock GPT 5", "context_window": 200000 },
                { "id": "mock-gemini-3", "name": "Mock Gemini 3", "context_window": 200000 },
            ]})
            .to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let mut cfg = crate::agent::config::Config::default();
    cfg.endpoints.fuigo_api_base_url = base;
    // The bootstrap: prefetch only when the key is already resolvable (`server.rs` / `app.rs` do exactly this).
    let fetch_auth = crate::agent::models::ModelFetchAuth::resolve(&cfg.endpoints, false);
    let prefetched = if fetch_auth == crate::agent::models::ModelFetchAuth::Session {
        None
    } else {
        let endpoints = cfg.endpoints.clone();
        tokio::task::spawn_blocking(move || {
            crate::agent::models::prefetch_models_blocking(&endpoints, None, fetch_auth)
        })
        .await
        .unwrap()
    };
    let agent = {
        use crate::auth::{AuthManager, FuigoComConfig};
        let auth_manager = std::sync::Arc::new(AuthManager::new(home.path(), FuigoComConfig::default()));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        MvpAgent::new(GatewaySender::new(tx), &cfg, auth_manager, prefetched).expect("valid test config")
    };
    agent
        .initialize(acp::InitializeRequest::new(acp::ProtocolVersion::V1))
        .await
        .expect("initialize");
    agent
        .authenticate(acp::AuthenticateRequest::new(FUIGO_API_KEY_METHOD_ID))
        .await
        .expect("authenticate with the key the process holds");
    for _ in 0..200 {
        if agent.models_manager.models().contains_key("mock-opus-5") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let ids = agent.models_manager.models().keys().cloned().collect();
    set_stored_api_key(None, false);
    (ids, keyed.load(std::sync::atomic::Ordering::SeqCst))
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn the_flux_key_lists_the_same_live_catalogue_from_the_environment_and_from_the_saved_login() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let local = tokio::task::LocalSet::new();
    let ((from_env, env_keyed), (from_saved, saved_keyed)) = local
        .run_until(async { (flux_catalogue_after_start(false).await, flux_catalogue_after_start(true).await) })
        .await;
    assert!(env_keyed, "the env key fetched the catalogue with the key");
    assert_eq!(from_env, ["mock-opus-5", "mock-gpt-5", "mock-gemini-3"], "the live catalogue, not the bundled one");
    assert_eq!(from_saved, from_env, "the saved key lists the same models (it used to keep the bundled four)");
    assert!(saved_keyed, "the saved key fetched the catalogue with the key");
}

#[tokio::test(flavor = "current_thread")]
async fn r5_acp_4_reauth_clear_yields_to_runtime() {
    r5_acp_clear_yields(false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn r5_acp_5_legacy_scope_removal_yields_to_runtime() {
    r5_acp_clear_yields(true).await;
}

async fn r5_acp_clear_yields(legacy: bool) {
    use crate::agent::auth_method::{CACHED_TOKEN_AUTH_METHOD_ID, OIDC_METHOD_ID};
    use crate::auth::{AuthManager, FuigoAuth, FuigoComConfig};
    use acp::Agent as _;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("auth.json");
    let config = FuigoComConfig::default();
    let manager = std::sync::Arc::new(
        AuthManager::new_at_path(path.clone(), config.clone())
            .with_test_auth_lock_timeout(std::time::Duration::from_secs(1)),
    );
    if legacy {
        manager.hot_swap(FuigoAuth {
            auth_mode: crate::auth::AuthMode::WebLogin,
            ..FuigoAuth::test_default()
        });
    }
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let cfg = crate::agent::config::Config {
        fuigo_com_config: config,
        ..Default::default()
    };
    let agent = MvpAgent::new(GatewaySender::new(tx), &cfg, manager, None).unwrap();
    use fs2::FileExt as _;
    let lock = std::fs::File::create(dir.path().join("auth.json.lock")).unwrap();
    lock.lock_exclusive().unwrap();
    let request = acp::AuthenticateRequest::new(if legacy {
        CACHED_TOKEN_AUTH_METHOD_ID
    } else {
        OIDC_METHOD_ID
    })
    .meta(
        serde_json::json!({"reauth": !legacy, "headless": true})
            .as_object()
            .cloned(),
    );
    let mut flow = Box::pin(agent.authenticate(request));
    let started = std::time::Instant::now();
    let poll = futures::poll!(&mut flow);
    let elapsed = started.elapsed();
    drop(lock);
    let completed = tokio::time::timeout(std::time::Duration::from_secs(5), &mut flow).await;
    assert!(
        completed.is_ok(),
        "ACP must finish after the auth-file lock is released"
    );
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "ACP blocked the runtime for {elapsed:?}"
    );
    assert!(poll.is_pending(), "ACP must await the held auth-file lock");
}

/// A `fuigo -p` session's registry row carries its on-disk title and last-change time. `merge_roster` drops
/// headless summaries, so the row must not depend on it.
#[test]
#[serial_test::serial(FUIGO_HOME)]
fn registry_row_of_a_headless_session_carries_its_title_and_time() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
    let _registry = crate::peer_inbox::host::force_dashboard_registry_for_test(true);
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let sid = acp::SessionId::new("sess-headless-row");
        let info = crate::session::info::Info {
            id: sid.clone(),
            cwd: "/tmp".to_string(),
        };
        let mut summary = crate::session::persistence::Summary::new(
            &info,
            crate::session::persistence::default_model_id(),
        )
        .expect("summary");
        summary.generated_title = Some("Nightly lint sweep".to_string());
        summary.session_kind = Some(crate::session::visibility::SESSION_KIND_HEADLESS.to_string());
        summary.last_active_at = chrono::DateTime::from_timestamp_millis(1_700_000_000_000);
        // Control: an interactive session's summary, written the same way, so the fixture path is proven read.
        let control = acp::SessionId::new("sess-interactive-row");
        let mut interactive = summary.clone();
        interactive.info.id = control.clone();
        interactive.session_kind = None;
        interactive.generated_title = Some("Fix the roster".to_string());
        for (id, s) in [(&sid, &summary), (&control, &interactive)] {
            let dir = fuigo_config::sessions_root()
                .join(crate::util::fuigo_home::encode_cwd_dirname("/tmp"))
                .join(id.0.as_ref());
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("summary.json"), serde_json::to_vec(s).unwrap()).unwrap();
        }
        let (handle, _cmd_tx, _cmd_rx) = make_live_session_handle(&sid, None);
        agent.insert_resident(&sid, handle);
        agent.session_registry.mark_headless(&sid);
        let (handle, _cmd_tx2, _cmd_rx2) = make_live_session_handle(&control, None);
        agent.insert_resident(&control, handle);
        agent.serve_session_registry();
        let port = crate::peer_inbox::host::registry_port_for_test().expect("the pump is serving");
        let rows = port.rows().await;
        let row_of = |id: &acp::SessionId| {
            let r = rows
                .iter()
                .find(|r| r.entry.session_id == id.0.as_ref())
                .expect("listed");
            (r.entry.title.clone(), r.entry.last_change_unix_ms)
        };
        assert_eq!(
            row_of(&control),
            (Some("Fix the roster".to_string()), 1_700_000_000_000),
            "control"
        );
        assert_eq!(
            row_of(&sid),
            (Some("Nightly lint sweep".to_string()), 1_700_000_000_000),
            "headless"
        );
    });
}

/// An open permission's title reaches the registry row, escaped and capped at 200 bytes; a request with no title
/// shows its kind.
#[test]
fn a_pending_permission_title_reaches_the_registry_row() {
    use crate::session::pending_interaction::PendingKind;
    run_local_for_bridge_test(|| async {
        let agent = build_minimal_agent_for_tests();
        let pending_of = |sid: &acp::SessionId| {
            agent
                .registry_entries(None)
                .into_iter()
                .find(|r| r.entry.session_id == sid.0.as_ref())
                .expect("listed")
                .pending
        };
        let sid = acp::SessionId::new("sess-pending-title");
        let (handle, _cmd_tx, _cmd_rx) = make_live_session_handle(&sid, None);
        let open = handle.pending_interactions.clone();
        agent.insert_resident(&sid, handle);
        open.lock().unwrap().insert(
            "tc-1".to_string(),
            (PendingKind::Permission, Some("Run \u{1b}[31mcargo test".to_string())),
        );
        assert_eq!(
            pending_of(&sid).as_deref(),
            Some("Run &#x1B;[31mcargo test")
        );
        open.lock()
            .unwrap()
            .insert("tc-1".to_string(), (PendingKind::Permission, Some("x".repeat(500))));
        let capped = pending_of(&sid).expect("pending");
        assert!(capped.len() <= fuigo_peer::wire::ROSTER_PENDING_BYTES, "{}", capped.len());
        open.lock()
            .unwrap()
            .insert("tc-1".to_string(), (PendingKind::Question, None));
        assert_eq!(pending_of(&sid).as_deref(), Some("question"));
    });
}

/// W-CLI-07: a `/v1/models` that answers one scripted catalog per call (the last one repeats).
struct ScriptedCatalog {
    calls: std::sync::atomic::AtomicUsize,
    script: Vec<Vec<&'static str>>,
}

impl crate::agent::models::ModelsEndpoint for ScriptedCatalog {
    fn fetch_models(
        &self,
        _endpoints: crate::agent::config::EndpointsConfig,
        _auth: Option<crate::auth::FuigoAuth>,
        _fetch_auth: crate::agent::models::ModelFetchAuth,
    ) -> crate::agent::models::ModelsFetchFuture {
        use crate::agent::config::{EndpointsConfig, ModelEntry};
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let ids = self.script[n.min(self.script.len() - 1)].clone();
        Box::pin(async move {
            Some(
                ids.into_iter()
                    .map(|id| {
                        let mut entry = ModelEntry::fallback(id, &EndpointsConfig::default());
                        entry.info.user_selectable = true;
                        (id.to_string(), entry)
                    })
                    .collect(),
            )
        })
    }
}

/// An agent whose catalog comes from `script`, plus the `fuigo/session_notification` payloads its client receives.
fn catalog_drop_agent(
    dir: &std::path::Path,
    script: Vec<Vec<&'static str>>,
) -> (MvpAgentHandle, tokio::sync::mpsc::UnboundedReceiver<String>) {
    use crate::agent::config::Config as AgentConfig;
    use crate::auth::{AuthManager, FuigoComConfig};
    let auth_manager = std::sync::Arc::new(AuthManager::new(dir, FuigoComConfig::default()));
    let cfg = AgentConfig::default();
    let manager = crate::agent::models::ModelsManagerBuilder::new(
        None,
        indexmap::IndexMap::new(),
        acp::ModelId::new("default"),
        auth_manager.clone(),
        cfg.clone(),
    )
    .endpoint(std::sync::Arc::new(ScriptedCatalog {
        calls: std::sync::atomic::AtomicUsize::new(0),
        script,
    }))
    .cache(crate::agent::models::ModelsCacheManager::at(
        dir.join(crate::agent::models::MODELS_CACHE_FILE),
        crate::agent::models::CACHE_TTL,
    ))
    .build();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let agent = MvpAgent::with_models(GatewaySender::new(tx), &cfg, auth_manager, manager);
    let (notes_tx, notes_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::task::spawn_local(async move {
        while let Some(msg) = rx.recv().await {
            if let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = msg {
                if &*args.request.method == "fuigo/session_notification" {
                    let _ = notes_tx.send(args.request.params.get().to_owned());
                }
                let _ = args.response_tx.send(Ok(()));
            }
        }
    });
    (agent, notes_rx)
}

/// A session actor that accepts every model switch and reports each PreModelSwitch as `(to_model, is_auto)`.
fn spawn_accepting_switch_actor(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<crate::session::SessionCommand>,
) -> tokio::sync::mpsc::UnboundedReceiver<(String, bool)> {
    let (pre_tx, pre_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::task::spawn_local(async move {
        use crate::session::SessionCommand as C;
        while let Some(command) = rx.recv().await {
            match command {
                C::GetActiveAgent { responds_to } => {
                    let _ = responds_to.send(None);
                }
                C::PreModelSwitch { switch, responds_to, .. } => {
                    let auto = matches!(switch.origin, crate::session::ModelSwitchOrigin::Auto);
                    let _ = pre_tx.send((switch.to_model.clone(), auto));
                    let _ = responds_to.send(Ok(()));
                }
                C::SetSessionModel { sampling_config, responds_to, .. } => {
                    let _ = responds_to.send(Ok(acp::ModelId::new(sampling_config.model.clone())));
                }
                _ => {}
            }
        }
    });
    pre_rx
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "timed out waiting: {what}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// A live session on `model`, loaded through the real `restore_persisted_model`; returns the PreModelSwitch probe.
async fn load_live_session(
    agent: &MvpAgent,
    sid: &acp::SessionId,
    model: &str,
) -> tokio::sync::mpsc::UnboundedReceiver<(String, bool)> {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut handle = make_test_handle(model, false, None);
    handle.cmd_tx = cmd_tx;
    handle.info = crate::session::info::Info { id: sid.clone(), cwd: "/tmp".to_string() };
    agent.insert_resident(sid, handle);
    // What spawning the session's actor does.
    agent.ensure_catalog_drop_watcher();
    let pre = spawn_accepting_switch_actor(cmd_rx);
    let info = crate::session::info::Info { id: sid.clone(), cwd: "/tmp".to_string() };
    let summary = crate::session::persistence::Summary::new(&info, acp::ModelId::new(model)).unwrap();
    agent.restore_persisted_model(sid, &summary, None).await;
    pre
}

/// W-CLI-07: a catalog update that drops a live session's model moves it to the first model of the same family, through
/// the automatic-switch hooks, and the client hears `ModelAutoSwitched` mid-session. No new session is needed.
#[tokio::test(flavor = "current_thread")]
async fn catalog_drop_switches_live_session_same_family_and_notifies() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let (agent, mut notes) = catalog_drop_agent(
                dir.path(),
                vec![
                    vec!["grok-other", "fuigo-build-old", "fuigo-build-new"],
                    vec!["grok-other", "fuigo-build-new"],
                ],
            );
            agent.models_manager.refresh_if_new_etag("catalog-1".into()).await;
            wait_until("the first catalog", || agent.models_manager.models().contains_key("fuigo-build-old")).await;
            let sid = acp::SessionId::new("catalog-drop-live");
            let mut pre = load_live_session(&agent, &sid, "fuigo-build-old").await;
            assert!(pre.try_recv().is_err(), "the model is in the catalog: no switch at load");

            agent.models_manager.refresh_if_new_etag("catalog-2".into()).await;
            let (to_model, auto) = tokio::time::timeout(std::time::Duration::from_secs(10), pre.recv())
                .await
                .expect("the drop switches the live session")
                .expect("actor alive");
            assert_eq!(to_model, "fuigo-build-new", "the first model of the same family, not the first model");
            assert!(auto, "an automatic switch: its hooks fire and `ask` counts as a refusal");
            let note = loop {
                let note = tokio::time::timeout(std::time::Duration::from_secs(10), notes.recv())
                    .await
                    .expect("the client is told")
                    .expect("gateway open");
                if note.contains("no longer available") {
                    break note;
                }
            };
            assert!(note.contains("fuigo-build-old") && note.contains("fuigo-build-new"), "{note}");
            wait_until("the session runs the fallback", || {
                agent.resident_handle(&sid).is_some_and(|h| h.model_id.0.as_ref() == "fuigo-build-new")
            })
            .await;
            assert!(agent.session_registry.unavailable_model(&sid).is_none(), "switched, not blocked");
        })
        .await;
}

/// W-CLI-07: a refused automatic switch (a PreModelSwitch hook says no) keeps today's path: the session is blocked
/// until its model returns, and the client is told to start a new session.
#[tokio::test(flavor = "current_thread")]
async fn catalog_drop_with_refused_switch_blocks_the_session() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let (agent, mut notes) = catalog_drop_agent(
                dir.path(),
                vec![vec!["fuigo-build-old", "fuigo-build-new"], vec!["fuigo-build-new"]],
            );
            agent.models_manager.refresh_if_new_etag("catalog-1".into()).await;
            wait_until("the first catalog", || agent.models_manager.models().contains_key("fuigo-build-old")).await;
            let sid = acp::SessionId::new("catalog-drop-refused");
            let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut handle = make_test_handle("fuigo-build-old", false, None);
            handle.cmd_tx = cmd_tx;
            handle.info = crate::session::info::Info { id: sid.clone(), cwd: "/tmp".to_string() };
            agent.insert_resident(&sid, handle);
            agent.ensure_catalog_drop_watcher();
            tokio::task::spawn_local(async move {
                use crate::session::SessionCommand as C;
                while let Some(command) = cmd_rx.recv().await {
                    match command {
                        C::GetActiveAgent { responds_to } => {
                            let _ = responds_to.send(None);
                        }
                        C::PreModelSwitch { responds_to, .. } => {
                            let _ = responds_to.send(Err(crate::acp_error::invalid_request("blocked by hook")));
                        }
                        C::SetSessionModel { sampling_config, responds_to, .. } => {
                            let _ = responds_to.send(Ok(acp::ModelId::new(sampling_config.model.clone())));
                        }
                        _ => {}
                    }
                }
            });
            let info = crate::session::info::Info { id: sid.clone(), cwd: "/tmp".to_string() };
            let summary =
                crate::session::persistence::Summary::new(&info, acp::ModelId::new("fuigo-build-old")).unwrap();
            agent.restore_persisted_model(&sid, &summary, None).await;

            agent.models_manager.refresh_if_new_etag("catalog-2".into()).await;
            wait_until("the refused switch blocks the session", || {
                agent.session_registry.unavailable_model(&sid).is_some()
            })
            .await;
            assert_eq!(agent.resident_handle(&sid).unwrap().model_id.0.as_ref(), "fuigo-build-old");
            let note = loop {
                let note = tokio::time::timeout(std::time::Duration::from_secs(10), notes.recv())
                    .await
                    .expect("the client is told")
                    .expect("gateway open");
                if note.contains("start a new session") {
                    break note;
                }
            };
            assert!(note.contains("fuigo-build-old"), "{note}");
        })
        .await;
}

/// W-CLI-07: a reset to the bundled catalog (sign-out) is not a removal. A live session is neither switched nor
/// blocked; its model comes back with the next real catalog.
#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn catalog_reset_to_bundled_on_sign_out_does_not_switch_a_live_session() {
    let _keys = [
        fuigo_test_support::EnvGuard::unset("FUIGO_API_KEY"),
        fuigo_test_support::EnvGuard::unset("FUIGO_CODE_API_KEY"),
    ];
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let (agent, mut notes) = catalog_drop_agent(
                dir.path(),
                vec![vec!["fuigo-build-old", "fuigo-build-new"]],
            );
            agent.models_manager.refresh_if_new_etag("catalog-1".into()).await;
            wait_until("the first catalog", || agent.models_manager.models().contains_key("fuigo-build-old")).await;
            let sid = acp::SessionId::new("catalog-reset-live");
            let mut pre = load_live_session(&agent, &sid, "fuigo-build-old").await;

            agent.models_manager.on_auth_changed().await;
            assert!(
                !agent.models_manager.models().contains_key("fuigo-build-old"),
                "precondition: the bundled catalog lacks the session's model"
            );
            for _ in 0..20 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(pre.try_recv().is_err(), "no switch on a bundled reset");
            assert!(agent.session_registry.unavailable_model(&sid).is_none(), "not blocked either");
            while let Ok(note) = notes.try_recv() {
                assert!(!note.contains("no longer available"), "{note}");
            }
        })
        .await;
}

/// W-CLI-07: only a removal counts. A live session on a model the catalog never listed (a custom id) is left alone
/// when the catalog changes, however many reloads come.
#[tokio::test(flavor = "current_thread")]
async fn catalog_change_leaves_a_session_on_an_unlisted_model_alone() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let (agent, mut notes) = catalog_drop_agent(
                dir.path(),
                vec![vec!["grok-other", "fuigo-build-old"], vec!["grok-other"]],
            );
            agent.models_manager.refresh_if_new_etag("catalog-1".into()).await;
            wait_until("the first catalog", || agent.models_manager.models().contains_key("fuigo-build-old")).await;
            let sid = acp::SessionId::new("catalog-unlisted-live");
            let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut handle = make_test_handle("my-custom-model", false, None);
            handle.cmd_tx = cmd_tx;
            handle.info = crate::session::info::Info { id: sid.clone(), cwd: "/tmp".to_string() };
            agent.insert_resident(&sid, handle);
            agent.ensure_catalog_drop_watcher();
            let mut pre = spawn_accepting_switch_actor(cmd_rx);
            tokio::task::yield_now().await;

            agent.models_manager.refresh_if_new_etag("catalog-2".into()).await;
            wait_until("the second catalog", || !agent.models_manager.models().contains_key("fuigo-build-old")).await;
            for _ in 0..20 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(pre.try_recv().is_err(), "never listed, so never removed: no switch");
            assert!(agent.session_registry.unavailable_model(&sid).is_none(), "and not blocked");
            while let Ok(note) = notes.try_recv() {
                assert!(!note.contains("no longer available"), "{note}");
            }
        })
        .await;
}

/// A user switch, as `session/set_model` makes it.
async fn user_switch(agent: &MvpAgent, sid: &acp::SessionId, model: &str) -> Result<acp::SetSessionModelResponse, acp::Error> {
    crate::agent::handlers::model_switch::apply(
        agent,
        acp::SetSessionModelRequest::new(sid.clone(), acp::ModelId::new(model)),
        crate::agent::handlers::model_switch::SwitchEffort::Preserve,
        crate::agent::handlers::model_switch::SwitchContextWindow::Preserve,
        crate::agent::handlers::model_switch::ConfigNotice::Skip,
        Some(crate::session::ModelSwitchOrigin::Client { source: "picker", confirm_token: None }),
    )
    .await
}

/// A model the user picked for the session is never auto-replaced. When it leaves the catalog the session is
/// blocked with a notice; no automatic switch is tried (no automatic PreModelSwitch fires).
#[tokio::test(flavor = "current_thread")]
async fn r101_catalog_drop_blocks_a_pinned_session_instead_of_switching() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let (agent, mut notes) = catalog_drop_agent(
                dir.path(),
                vec![
                    vec!["grok-other", "fuigo-build-old", "fuigo-build-new"],
                    vec!["grok-other", "fuigo-build-new"],
                ],
            );
            agent.models_manager.refresh_if_new_etag("catalog-1".into()).await;
            wait_until("the first catalog", || agent.models_manager.models().contains_key("fuigo-build-old")).await;
            let sid = acp::SessionId::new("r101-pinned");
            let mut pre = load_live_session(&agent, &sid, "grok-other").await;
            user_switch(&agent, &sid, "fuigo-build-old").await.expect("the user picks fuigo-build-old");
            assert_eq!(pre.try_recv().ok(), Some(("fuigo-build-old".to_string(), false)), "the user's own switch");

            agent.models_manager.refresh_if_new_etag("catalog-2".into()).await;
            wait_until("the pinned session is blocked", || {
                agent.session_registry.unavailable_model(&sid).is_some_and(|m| m.0.as_ref() == "fuigo-build-old")
            })
            .await;
            assert!(pre.try_recv().is_err(), "a pinned model is never auto-switched: no automatic switch was tried");
            assert_eq!(agent.resident_handle(&sid).unwrap().model_id.0.as_ref(), "fuigo-build-old");
            let note = loop {
                let note = tokio::time::timeout(std::time::Duration::from_secs(10), notes.recv())
                    .await
                    .expect("the client is told")
                    .expect("gateway open");
                if note.contains("no longer available") {
                    break note;
                }
            };
            assert!(note.contains("fuigo-build-old") && note.contains("choose a model"), "{note}");
        })
        .await;
}

/// An automatic switch moves one session only. The process default (what new sessions and the picker
/// start on) stays the model the user chose.
#[tokio::test(flavor = "current_thread")]
async fn r101_auto_switch_leaves_the_process_default_alone() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let (agent, _notes) = catalog_drop_agent(
                dir.path(),
                vec![
                    vec!["grok-other", "fuigo-build-old", "fuigo-build-new"],
                    vec!["grok-other", "fuigo-build-new"],
                ],
            );
            agent.models_manager.refresh_if_new_etag("catalog-1".into()).await;
            wait_until("the first catalog", || agent.models_manager.models().contains_key("fuigo-build-old")).await;
            let sid = acp::SessionId::new("r101-default");
            let mut pre = load_live_session(&agent, &sid, "fuigo-build-old").await;
            // The user's pick, made after the load (a restore re-applies the session's own model).
            agent.models_manager.set_current_model_id(acp::ModelId::new("grok-other"));

            agent.models_manager.refresh_if_new_etag("catalog-2".into()).await;
            let (to_model, auto) = tokio::time::timeout(std::time::Duration::from_secs(10), pre.recv())
                .await
                .expect("the drop switches the live session")
                .expect("actor alive");
            assert_eq!((to_model.as_str(), auto), ("fuigo-build-new", true));
            wait_until("the session runs the fallback", || {
                agent.resident_handle(&sid).is_some_and(|h| h.model_id.0.as_ref() == "fuigo-build-new")
            })
            .await;
            tokio::task::yield_now().await;
            assert_eq!(
                agent.models_manager.current_model_id().0.as_ref(),
                "grok-other",
                "the automatic switch must not become the process default"
            );
        })
        .await;
}

/// The user moves the session off the removed model while the automatic switch's PreModelSwitch hook
/// runs. The stale automatic switch is dropped, and the session, now on a valid model, is neither blocked nor told
/// its model is gone.
#[tokio::test(flavor = "current_thread")]
async fn r101_user_switch_during_the_auto_hook_neither_blocks_nor_notifies() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let (agent, mut notes) = catalog_drop_agent(
                dir.path(),
                vec![
                    vec!["grok-other", "fuigo-build-old", "fuigo-build-new"],
                    vec!["grok-other", "fuigo-build-new"],
                ],
            );
            agent.models_manager.refresh_if_new_etag("catalog-1".into()).await;
            wait_until("the first catalog", || agent.models_manager.models().contains_key("fuigo-build-old")).await;
            let sid = acp::SessionId::new("r101-recheck");
            let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut handle = make_test_handle("fuigo-build-old", false, None);
            handle.cmd_tx = cmd_tx;
            handle.info = crate::session::info::Info { id: sid.clone(), cwd: "/tmp".to_string() };
            agent.insert_resident(&sid, handle);
            agent.ensure_catalog_drop_watcher();
            // Automatic PreModelSwitch responders go to the test; a user's is answered at once.
            let (held_tx, mut held) = tokio::sync::mpsc::unbounded_channel();
            tokio::task::spawn_local(async move {
                use crate::session::SessionCommand as C;
                while let Some(command) = cmd_rx.recv().await {
                    match command {
                        C::GetActiveAgent { responds_to } => {
                            let _ = responds_to.send(None);
                        }
                        C::PreModelSwitch { switch, responds_to, .. } => {
                            if matches!(switch.origin, crate::session::ModelSwitchOrigin::Auto) {
                                let _ = held_tx.send(responds_to);
                            } else {
                                let _ = responds_to.send(Ok(()));
                            }
                        }
                        C::SetSessionModel { sampling_config, responds_to, .. } => {
                            let _ = responds_to.send(Ok(acp::ModelId::new(sampling_config.model.clone())));
                        }
                        _ => {}
                    }
                }
            });
            tokio::task::yield_now().await;

            agent.models_manager.refresh_if_new_etag("catalog-2".into()).await;
            let hook = tokio::time::timeout(std::time::Duration::from_secs(10), held.recv())
                .await
                .expect("the automatic switch fires its PreModelSwitch hook")
                .expect("actor alive");
            user_switch(&agent, &sid, "grok-other").await.expect("the user's switch lands while the hook runs");
            let _ = hook.send(Ok(()));
            for _ in 0..50 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(agent.resident_handle(&sid).unwrap().model_id.0.as_ref(), "grok-other");
            assert!(
                agent.session_registry.unavailable_model(&sid).is_none(),
                "a session on a valid model must not be blocked"
            );
            while let Ok(note) = notes.try_recv() {
                assert!(!note.contains("no longer available"), "{note}");
            }
        })
        .await;
}

/// The pin is read again after the automatic switch's PreModelSwitch hook. While the hook runs, the removed
/// model comes back and the user picks it again (the same id, so the model-id recheck alone passes). The automatic
/// switch is dropped, and the session, on a listed model again, is neither blocked nor told it is gone.
#[tokio::test(flavor = "current_thread")]
async fn r104_the_pin_is_rechecked_after_the_auto_hook() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let (agent, mut notes) = catalog_drop_agent(
                dir.path(),
                vec![
                    vec!["grok-other", "fuigo-build-old", "fuigo-build-new"],
                    vec!["grok-other", "fuigo-build-new"],
                    vec!["grok-other", "fuigo-build-old", "fuigo-build-new"],
                ],
            );
            agent.models_manager.refresh_if_new_etag("catalog-1".into()).await;
            wait_until("the first catalog", || agent.models_manager.models().contains_key("fuigo-build-old")).await;
            let sid = acp::SessionId::new("r104-repin");
            let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut handle = make_test_handle("fuigo-build-old", false, None);
            handle.cmd_tx = cmd_tx;
            handle.info = crate::session::info::Info { id: sid.clone(), cwd: "/tmp".to_string() };
            agent.insert_resident(&sid, handle);
            agent.ensure_catalog_drop_watcher();
            let (held_tx, mut held) = tokio::sync::mpsc::unbounded_channel();
            tokio::task::spawn_local(async move {
                use crate::session::SessionCommand as C;
                while let Some(command) = cmd_rx.recv().await {
                    match command {
                        C::GetActiveAgent { responds_to } => {
                            let _ = responds_to.send(None);
                        }
                        C::PreModelSwitch { switch, responds_to, .. } => {
                            if matches!(switch.origin, crate::session::ModelSwitchOrigin::Auto) {
                                let _ = held_tx.send(responds_to);
                            } else {
                                let _ = responds_to.send(Ok(()));
                            }
                        }
                        C::SetSessionModel { sampling_config, responds_to, .. } => {
                            let _ = responds_to.send(Ok(acp::ModelId::new(sampling_config.model.clone())));
                        }
                        _ => {}
                    }
                }
            });
            tokio::task::yield_now().await;

            agent.models_manager.refresh_if_new_etag("catalog-2".into()).await;
            let hook = tokio::time::timeout(std::time::Duration::from_secs(10), held.recv())
                .await
                .expect("the automatic switch fires its PreModelSwitch hook")
                .expect("actor alive");
            agent.models_manager.refresh_if_new_etag("catalog-3".into()).await;
            wait_until("the model is back", || agent.models_manager.models().contains_key("fuigo-build-old")).await;
            user_switch(&agent, &sid, "fuigo-build-old").await.expect("the user picks it again while the hook runs");
            let _ = hook.send(Ok(()));
            for _ in 0..50 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(
                agent.resident_handle(&sid).unwrap().model_id.0.as_ref(),
                "fuigo-build-old",
                "a model pinned while the hook ran is never auto-replaced"
            );
            assert!(agent.session_registry.unavailable_model(&sid).is_none(), "a listed model is not blocked");
            while let Ok(note) = notes.try_recv() {
                assert!(!note.contains("no longer available"), "{note}");
            }
        })
        .await;
}

/// An automatic switch never rewrites the process key (in Leader mode, the key of the user's last pick);
/// only a user switch does.
#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn r104_auto_switch_leaves_the_process_key_alone() {
    let _keys = [
        fuigo_test_support::EnvGuard::unset("FUIGO_API_KEY"),
        fuigo_test_support::EnvGuard::unset("FUIGO_CODE_API_KEY"),
    ];
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let (agent, _notes) = catalog_drop_agent(
                dir.path(),
                vec![
                    vec!["grok-other", "fuigo-build-old", "fuigo-build-new"],
                    vec!["grok-other", "fuigo-build-new"],
                ],
            );
            agent.models_manager.refresh_if_new_etag("catalog-1".into()).await;
            wait_until("the first catalog", || agent.models_manager.models().contains_key("fuigo-build-old")).await;
            let sid = acp::SessionId::new("r104-key");
            let mut pre = load_live_session(&agent, &sid, "fuigo-build-old").await;
            agent.auth_manager.set_process_static_api_key(Some("r104-user-key-0123456789".to_owned()));

            agent.models_manager.refresh_if_new_etag("catalog-2".into()).await;
            let (to_model, auto) = tokio::time::timeout(std::time::Duration::from_secs(10), pre.recv())
                .await
                .expect("the drop switches the live session")
                .expect("actor alive");
            assert_eq!((to_model.as_str(), auto), ("fuigo-build-new", true));
            wait_until("the session runs the fallback", || {
                agent.resident_handle(&sid).is_some_and(|h| h.model_id.0.as_ref() == "fuigo-build-new")
            })
            .await;
            for _ in 0..20 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(
                agent.auth_manager.static_api_key_for_export().as_deref(),
                Some("r104-user-key-0123456789"),
                "the automatic switch must not rewrite the process key"
            );
        })
        .await;
}

/// Resuming a pinned session whose model left the catalog keeps the pin (never a silent fallback, never a
/// cleared pin) and blocks the first prompt with the R-101 (1) notice.
#[tokio::test(flavor = "current_thread")]
async fn r109_a_pinned_model_missing_at_load_keeps_the_pin_and_blocks_the_prompt() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let (agent, mut notes) = catalog_drop_agent(dir.path(), vec![vec!["grok-other", "fuigo-build-new"]]);
            agent.models_manager.refresh_if_new_etag("catalog-1".into()).await;
            wait_until("the catalog", || agent.models_manager.models().contains_key("fuigo-build-new")).await;
            let sid = acp::SessionId::new("r109-pinned-load");
            let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut handle = make_test_handle("fuigo-build-old", false, None);
            handle.cmd_tx = cmd_tx;
            handle.info = crate::session::info::Info { id: sid.clone(), cwd: "/tmp".to_string() };
            agent.insert_resident(&sid, handle);
            let mut pre = spawn_accepting_switch_actor(cmd_rx);
            let info = crate::session::info::Info { id: sid.clone(), cwd: "/tmp".to_string() };
            let mut summary = crate::session::persistence::Summary::new(&info, acp::ModelId::new("fuigo-build-old")).unwrap();
            summary.model_pinned = true;
            summary.context_window = std::num::NonZeroU64::new(512_000);
            agent.restore_persisted_model(&sid, &summary, None).await;
            let stored = agent.resident_handle(&sid).unwrap().context_window_selection.load(std::sync::atomic::Ordering::Relaxed);
            assert_eq!(stored, 512_000, "R-114 (6): the saved window selection is kept while the model is missing");

            assert!(agent.session_model_pinned(&sid), "the load keeps the user's pin");
            assert!(pre.try_recv().is_err(), "no silent fallback switch");
            assert_eq!(agent.resident_handle(&sid).unwrap().model_id.0.as_ref(), "fuigo-build-old");
            assert_eq!(agent.session_registry.unavailable_model(&sid).map(|m| m.0.to_string()), Some("fuigo-build-old".to_string()));

            let response = acp::Agent::prompt(
                &agent,
                acp::PromptRequest::new(sid.clone(), vec![acp::ContentBlock::Text(acp::TextContent::new("hi"))]),
            )
            .await
            .expect_err("a blocked prompt is refused");
            assert_eq!(response.code, acp::Error::invalid_request().code);
            let data = response.data.expect("model error");
            assert_eq!(data["code"], "model_unavailable");
            assert_eq!(data["reason"], "not_listed");
            assert_eq!(data["model_id"], "fuigo-build-old");
            let note = loop {
                let note = tokio::time::timeout(std::time::Duration::from_secs(10), notes.recv())
                    .await
                    .expect("the client is told")
                    .expect("gateway open");
                if note.contains("Session blocked") && note.contains("fuigo-build-old") {
                    break note;
                }
            };
            assert!(note.contains("choose a model"), "{note}");
            assert!(agent.session_model_pinned(&sid), "the pin survives the blocked prompt");
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn failed_pinned_restore_keeps_the_block_on_retry() {
    tokio::task::LocalSet::new().run_until(async {
        let dir = tempfile::tempdir().unwrap();
        let (agent, _notes) = catalog_drop_agent(dir.path(), vec![vec!["requested", "default"]]);
        agent.models_manager.refresh_if_new_etag("catalog".into()).await;
        wait_until("catalog", || agent.models_manager.names_model("requested")).await;
        let sid = acp::SessionId::new("failed-restore");
        let mut handle = make_test_handle("default", false, None);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        handle.cmd_tx = tx;
        handle.info.id = sid.clone();
        let mut saved = crate::session::persistence::Summary::new(&handle.info, acp::ModelId::new("requested")).unwrap();
        saved.model_pinned = true;
        agent.insert_resident(&sid, handle);
        let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = attempts.clone();
        tokio::task::spawn_local(async move {
            use crate::session::SessionCommand as C;
            while let Some(command) = rx.recv().await {
                match command {
                    C::GetActiveAgent { responds_to } => { let _ = responds_to.send(None); }
                    C::SetSessionModel { responds_to, .. } => {
                        count.set(count.get() + 1);
                        let _ = responds_to.send(Err(crate::acp_error::session_unavailable("restore failed")));
                    }
                    C::Prompt { .. } => panic!("sent to the stand-in"),
                    _ => {}
                }
            }
        });
        agent.restore_persisted_model(&sid, &saved, None).await;
        assert_eq!(agent.session_registry.unavailable_model(&sid).as_ref(), Some(&saved.current_model_id));
        let prompt = acp::PromptRequest::new(sid.clone(), vec![acp::ContentBlock::Text(acp::TextContent::new("hi"))]);
        let error = acp::Agent::prompt(&agent, prompt).await.expect_err("retry failed");
        assert_eq!(error.data.unwrap()["message"], "restore failed");
        assert_eq!(attempts.get(), 2);
        assert!(agent.session_model_pinned(&sid));
        assert_eq!(agent.session_registry.unavailable_model(&sid), Some(saved.current_model_id));
    }).await;
}

/// Connecting also sends a session its skills, commands and notices, at any time; these tests follow the switch only.
fn is_switch_command(command: &crate::session::SessionCommand) -> bool {
    use crate::session::SessionCommand as C;
    matches!(command, C::GetActiveAgent { .. } | C::PreModelSwitch { .. } | C::SetSessionModel { .. } | C::Cancel(_))
}

async fn next_switch_command(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::session::SessionCommand>,
) -> Option<crate::session::SessionCommand> {
    loop {
        let command = rx.recv().await?;
        if is_switch_command(&command) {
            return Some(command);
        }
    }
}

fn no_switch_command(rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::session::SessionCommand>) -> bool {
    std::iter::from_fn(|| rx.try_recv().ok()).all(|command| !is_switch_command(&command))
}

fn switch_summary_initialize(capability: Option<serde_json::Value>) -> acp::InitializeRequest {
    let mut meta = acp::Meta::new();
    if let Some(capability) = capability {
        meta.insert("fuigo/modelSwitchSummary".to_string(), capability);
    }
    acp::InitializeRequest::new(acp::ProtocolVersion::V1)
        .client_capabilities(acp::ClientCapabilities::new().meta(meta))
}

#[tokio::test]
async fn plain_stop_during_the_model_hook_requires_boolean_opt_in() {
    use crate::agent::credential_scrub::ScrubSentCredentials;
    use crate::session::SessionCommand as C;
    use acp::Agent as _;
    use serde_json::json;

    tokio::task::LocalSet::new().run_until(async {
        for (capability, opted_in) in [(Some(json!(true)), true), (Some(json!(false)), false),
            (Some(json!("true")), false), (None, false)]
        {
            let (agent, sid, mut rx) = switch_hooks_agent("model-stop", "test-model", None);
            let agent = ScrubSentCredentials::new(agent);
            agent.initialize(switch_summary_initialize(capability)).await.unwrap();
            let set = agent.set_session_model(set_model_request(&sid, "claude-opus"));
            let actor = async {
                let Some(C::GetActiveAgent { responds_to }) = next_switch_command(&mut rx).await else {
                    panic!("expected harness compatibility check");
                };
                responds_to.send(None).unwrap();
                let Some(C::PreModelSwitch { responds_to, .. }) = next_switch_command(&mut rx).await else {
                    panic!("expected model hook");
                };
                agent.cancel(acp::CancelNotification::new(sid.clone())).await.unwrap();
                if opted_in {
                    let mut hook = responds_to;
                    hook.closed().await;
                    assert!(no_switch_command(&mut rx), "Stop should end the switch without stopping a prompt");
                } else {
                    assert!(matches!(next_switch_command(&mut rx).await, Some(C::Cancel(_))));
                    responds_to.send(Ok(())).unwrap();
                    let Some(C::SetSessionModel { sampling_config, responds_to, .. }) = next_switch_command(&mut rx).await else {
                        panic!("expected model installation");
                    };
                    responds_to.send(Ok(acp::ModelId::new(sampling_config.model))).unwrap();
                }
            };
            let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(set, actor)
            }).await.expect("Stop and model choice should settle");
            if opted_in {
                let error = result.expect_err("the held choice was cancelled");
                assert_eq!(error.code, acp::Error::request_cancelled().code);
                assert_eq!(error.data.unwrap()["code"], "model_switch_summary");
            } else {
                assert!(result.is_ok(), "{result:?}");
            }
        }
    }).await;
}

#[tokio::test(start_paused = true)]
async fn model_choice_spends_one_deadline_across_compatibility_and_hook_waits() {
    use crate::agent::credential_scrub::ScrubSentCredentials;
    use crate::session::SessionCommand as C;
    use acp::Agent as _;
    use std::time::Duration;

    tokio::task::LocalSet::new().run_until(async {
        let (agent, sid, mut rx) = switch_hooks_agent("model-deadline", "test-model", None);
        let agent = ScrubSentCredentials::new(agent);
        agent.initialize(switch_summary_initialize(Some(serde_json::json!(true)))).await.unwrap();
        let set = agent.set_session_model(set_model_request(&sid, "claude-opus"));
        let actor = async {
            let Some(C::GetActiveAgent { responds_to }) = next_switch_command(&mut rx).await else {
                panic!("expected harness compatibility check");
            };
            tokio::time::advance(Duration::from_secs(200)).await;
            responds_to.send(None).unwrap();
            let Some(C::PreModelSwitch { mut responds_to, .. }) = next_switch_command(&mut rx).await else {
                panic!("expected model hook");
            };
            tokio::time::advance(Duration::from_secs(99)).await;
            assert!(!responds_to.is_closed());
            tokio::time::advance(Duration::from_secs(1)).await;
            responds_to.closed().await;
            assert!(no_switch_command(&mut rx), "an expired switch must not install a model");
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(301), async {
            tokio::join!(set, actor)
        }).await.expect("the first deadline should end the wait");
        let error = result.expect_err("the held choice expired");
        assert_eq!(error.code, acp::Error::internal_error().code);
        assert!(error.message.contains("timed out after five minutes"));
    }).await;
}

#[tokio::test]
async fn another_connection_cannot_stop_a_choice_and_owner_eof_ends_it() {
    use crate::agent::credential_scrub::{ScrubSentCredentials, agent_side_connection, write_client_line};
    use crate::session::SessionCommand as C;
    use acp::Agent as _;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

    tokio::task::LocalSet::new().run_until(async {
        let scenario = async {
            let (agent, sid, mut rx) = switch_hooks_agent("model-disconnect", "test-model", None);
            let agent = std::rc::Rc::new(agent);
            let other = ScrubSentCredentials::new(agent.clone());
            other.initialize(switch_summary_initialize(Some(json!(true)))).await.unwrap();
            let (client, transport) = tokio::io::duplex(1 << 16);
            let (incoming, outgoing) = tokio::io::split(transport);
            let (_connection, io) = agent_side_connection(agent, outgoing.compat_write(), incoming.compat());
            tokio::task::spawn_local(io);
            let (reader, mut writer) = tokio::io::split(client);
            let mut replies = BufReader::new(reader).lines();
            let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": 1, "clientCapabilities": {"_meta": {"fuigo/modelSwitchSummary": true}}
            }});
            write_client_line(&mut writer, &init.to_string()).await.unwrap();
            loop {
                let frame: Value = serde_json::from_str(&replies.next_line().await.unwrap().unwrap()).unwrap();
                if frame["id"] == 1 {
                    assert!(frame["result"].is_object(), "{frame}");
                    break;
                }
            }
            let set = json!({"jsonrpc": "2.0", "id": 2, "method": "session/set_model",
                "params": {"sessionId": sid.0.as_ref(), "modelId": "claude-opus"}});
            write_client_line(&mut writer, &set.to_string()).await.unwrap();
            let Some(C::GetActiveAgent { responds_to }) = next_switch_command(&mut rx).await else {
                panic!("expected harness compatibility check");
            };
            responds_to.send(None).unwrap();
            let Some(C::PreModelSwitch { mut responds_to, .. }) = next_switch_command(&mut rx).await else {
                panic!("expected model hook");
            };
            other.cancel(acp::CancelNotification::new(sid.clone())).await.unwrap();
            assert!(matches!(next_switch_command(&mut rx).await, Some(C::Cancel(_))));
            assert!(!responds_to.is_closed());
            writer.shutdown().await.unwrap();
            responds_to.closed().await;
            assert!(no_switch_command(&mut rx), "a disconnected choice must not install a model");
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), scenario)
            .await.expect("the disconnected choice should settle");
    }).await;
}

/// The last pick wins also while the earlier one is in its `PreModelSwitch` hook: the hook's answer comes too
/// late, and the session is switched once.
#[tokio::test]
async fn a_pick_replaced_during_its_hook_never_lands() {
    use crate::session::SessionCommand as C;
    let (agent, sid, mut rx) = switch_hooks_agent("hook-replaced-test", "test-model", None);
    let slow = agent.set_model_gated(set_model_request(&sid, "claude-opus"), None);
    let last = agent.set_model_gated(set_model_request(&sid, "gpt-5"), None);
    let (slow_hook, held) = tokio::sync::oneshot::channel();
    let actor = async {
        let mut slow_hook = Some(slow_hook);
        let mut set = Vec::new();
        while let Some(command) = rx.recv().await {
            match command {
                C::GetActiveAgent { responds_to } => {
                    let _ = responds_to.send(None);
                }
                C::PreModelSwitch { switch, responds_to, .. } if switch.to_model == "claude-opus" => {
                    let _ = slow_hook.take().expect("one slow hook").send(responds_to);
                }
                C::PreModelSwitch { responds_to, .. } => {
                    let _ = responds_to.send(Ok(()));
                }
                C::SetSessionModel { sampling_config, responds_to, .. } => {
                    set.push(sampling_config.model.clone());
                    let _ = responds_to.send(Ok(acp::ModelId::new(sampling_config.model.clone())));
                }
                C::PostModelSwitch { .. } => return (set, rx),
                _ => panic!("unexpected command"),
            }
        }
        panic!("the session's commands ended")
    };
    let picks = async {
        tokio::join!(slow, async {
            let hook = held.await.expect("the first pick is in its hook");
            let last = last.await;
            let _ = hook.send(Ok(()));
            last
        })
    };
    let ((slow, last), (set, mut rx)) = tokio::join!(picks, actor);
    assert!(last.is_ok(), "{last:?}");
    assert_eq!(slow.expect_err("replaced").code, acp::Error::request_cancelled().code);
    assert_eq!(set, ["flux-pinned-gpt-5"]);
    assert!(rx.try_recv().is_err(), "the first pick sends nothing after its hook");
}

/// A pick replaced while the session changes its model: the session runs it until the later one lands, but it is
/// neither the process default nor an answer to the client.
#[tokio::test]
async fn a_pick_replaced_during_the_switch_is_not_the_default() {
    use crate::session::SessionCommand as C;
    let (agent, sid, mut rx) = switch_hooks_agent("switch-replaced-test", "test-model", None);
    let default = agent.models_manager.current_model_id();
    let actor = async {
        while let Some(command) = rx.recv().await {
            match command {
                C::GetActiveAgent { responds_to } => {
                    let _ = responds_to.send(None);
                }
                C::PreModelSwitch { responds_to, .. } => {
                    let _ = responds_to.send(Ok(()));
                }
                C::SetSessionModel { sampling_config, responds_to, .. } => {
                    agent.register_model_pick(&sid, &acp::ModelId::new("gpt-5"), None, true, None);
                    let _ = responds_to.send(Ok(acp::ModelId::new(sampling_config.model.clone())));
                }
                C::PostModelSwitch { .. } => return rx,
                _ => panic!("unexpected command"),
            }
        }
        panic!("the session's commands ended")
    };
    let (picked, _rx) = tokio::join!(
        agent.set_model_gated(set_model_request(&sid, "claude-opus"), None),
        actor
    );
    assert_eq!(picked.expect_err("replaced").code, acp::Error::request_cancelled().code);
    let runs = agent.with_resident_mut(&sid, |handle| handle.model_id.0.to_string());
    assert_eq!(runs.as_deref(), Some("claude-opus"));
    assert_eq!(agent.models_manager.current_model_id(), default);
}

/// The client that asked is gone: its pick ends, here while its hook runs. Another client leaving does not end it.
#[tokio::test]
async fn a_pick_ends_when_its_client_is_gone() {
    use crate::leader::protocol::InternalMethod;
    use crate::session::SessionCommand as C;
    use agent_client_protocol::Agent;
    for (gone, lands) in [(5, true), (4, false)] {
        let (agent, sid, mut rx) = switch_hooks_agent("client-gone-test", "test-model", None);
        let (result, set) = tokio::join!(agent.set_model_gated(set_model_request(&sid, "claude-opus"), Some(4)), async {
            let Some(C::GetActiveAgent { responds_to }) = rx.recv().await else {
                panic!("expected the harness compatibility check");
            };
            let _ = responds_to.send(None);
            let Some(C::PreModelSwitch { responds_to, .. }) = rx.recv().await else {
                panic!("expected the PreModelSwitch hooks");
            };
            let params = serde_json::value::to_raw_value(&serde_json::json!({ "connectionId": gone })).unwrap();
            agent
                .ext_notification(acp::ExtNotification::new(InternalMethod::ClientGone.name(), params.into()))
                .await
                .expect("client_gone");
            let _ = responds_to.send(Ok(()));
            if !lands {
                return false;
            }
            let Some(C::SetSessionModel { sampling_config, responds_to, .. }) = rx.recv().await else {
                panic!("expected the model switch");
            };
            let _ = responds_to.send(Ok(acp::ModelId::new(sampling_config.model.clone())));
            true
        });
        assert_eq!((result.is_ok(), set), (lands, lands), "{gone}: {result:?}");
        assert!(lands || rx.try_recv().is_err(), "the switch is not sent");
    }
}

/// R-449 review: the leader names the sessions no remaining client draws MCP thumbnails for; those stop
/// saving previews, others keep theirs.
#[tokio::test]
async fn client_gone_stops_previews_where_nobody_left_draws_them() {
    use crate::leader::protocol::InternalMethod;
    use agent_client_protocol::Agent;
    use std::sync::atomic::Ordering;
    let (agent, sid, _rx) = switch_hooks_agent("previews-off-test", "test-model", None);
    let handle = agent.resident_handle(&sid).expect("resident");
    let drawing = || handle.client_caps.inline_image_previews.load(Ordering::Relaxed);
    for (previews_off, still_drawing) in [(serde_json::json!([]), true), (serde_json::json!([sid.0.as_ref()]), false)] {
        handle.set_inline_image_previews_wanted(true);
        let params =
            serde_json::value::to_raw_value(&serde_json::json!({ "connectionId": 7, "previewsOff": previews_off }))
                .unwrap();
        agent
            .ext_notification(acp::ExtNotification::new(InternalMethod::ClientGone.name(), params.into()))
            .await
            .expect("client_gone");
        assert_eq!(drawing(), still_drawing, "{previews_off}");
    }
}

/// A Ghostty reached over SSH is known by its XTVERSION reply, after `initialize`. Without a leader the notice turns
/// previews on for the running session and for sessions created after it.
#[tokio::test]
async fn a_late_previews_notice_turns_previews_on_in_direct_mode() {
    use crate::session::notifications::INLINE_IMAGE_PREVIEWS_ON_METHOD;
    use agent_client_protocol::Agent;
    use std::sync::atomic::Ordering;
    let (agent, sid, _rx) = switch_hooks_agent("previews-on-direct-test", "test-model", None);
    let handle = agent.resident_handle(&sid).expect("resident");
    handle.set_inline_image_previews_wanted(false);
    let init = acp::InitializeRequest::new(acp::ProtocolVersion::V1);
    assert!(!agent.inline_previews_for(None, &init));
    let params = serde_json::value::to_raw_value(&serde_json::json!({})).unwrap();
    agent
        .ext_notification(acp::ExtNotification::new(INLINE_IMAGE_PREVIEWS_ON_METHOD, params.into()))
        .await
        .expect("notice");
    assert!(handle.client_caps.inline_image_previews.load(Ordering::Relaxed), "the running session saves previews");
    assert!(agent.inline_previews_for(None, &init), "a session created later does too");
}

/// Under a leader the agent takes the sessions from the leader's own notice: only those named turn on.
#[tokio::test]
async fn the_leaders_previews_notice_turns_on_the_named_sessions_only() {
    use crate::leader::protocol::InternalMethod;
    use agent_client_protocol::Agent;
    use std::sync::atomic::Ordering;
    let (agent, sid, _rx) = switch_hooks_agent("previews-on-leader-test", "test-model", None);
    let handle = agent.resident_handle(&sid).expect("resident");
    for (named, drawing) in [(serde_json::json!([]), false), (serde_json::json!([sid.0.as_ref()]), true)] {
        handle.set_inline_image_previews_wanted(false);
        let params = serde_json::value::to_raw_value(&serde_json::json!({ "sessions": named })).unwrap();
        agent
            .ext_notification(acp::ExtNotification::new(InternalMethod::PreviewsOn.name(), params.into()))
            .await
            .expect("previews_on");
        assert_eq!(handle.client_caps.inline_image_previews.load(Ordering::Relaxed), drawing, "{named}");
    }
}

#[tokio::test]
async fn f7_registers_a_client_pick_and_runs_hooks_even_when_pinned() {
    use crate::session::{ModelSwitchOrigin, SessionCommand as C};
    let (agent, sid, mut rx) = switch_hooks_agent("f7-switch", "original", None);
    let mut cfg = crate::agent::config::Config::default();
    cfg.limits.failover_model = Some("alternate".into());
    agent.models_manager.apply_config(cfg.clone());
    for model in ["original", "alternate"] {
        let mut entry = crate::agent::config::ModelEntry::fallback(model, &cfg.endpoints);
        entry.info.base_url = format!("https://{model}.invalid");
        entry.api_base_url = None;
        entry.info.hidden = false;
        entry.info.user_selectable = true;
        entry.info.supported_in_api = true;
        agent.models_manager.insert_test_entry(model, entry);
    }
    agent.pinned_model_sessions.borrow_mut().insert(sid.clone());
    let mut meta = acp::Meta::new();
    meta.insert("fuigo/limitFailover".into(), true.into());
    let request = set_model_request(&sid, "alternate").meta(meta);
    let actor = async {
        while let Some(command) = rx.recv().await {
            match command {
                C::GetActiveAgent { responds_to } => { let _ = responds_to.send(None); }
                C::PreModelSwitch { switch, responds_to, .. } => {
                    assert!(matches!(switch.origin, ModelSwitchOrigin::Client { .. }));
                    assert_eq!(agent.pending_model(&sid), Some(request.model_id.clone()));
                    assert_eq!(switch.to_model, "alternate");
                    responds_to.send(Ok(())).unwrap();
                }
                C::SetSessionModel { responds_to, auto, .. } => {
                    assert!(!auto);
                    responds_to.send(Ok(request.model_id.clone())).unwrap();
                    return;
                }
                _ => {}
            }
        }
        panic!()
    };
    let set = agent.set_model_gated(request.clone(), Some(1));
    tokio::pin!(set);
    tokio::select! {
        result = &mut set => panic!("F7 ended before the switch: {result:?}"),
        () = actor => set.await.unwrap(),
    };
    assert!(agent.session_model_pinned(&sid));
}

/// The switch sends the actor the catalog key of the row it resolved, for the key and for a bare wire id alike.
#[tokio::test]
async fn a_switch_sends_the_actor_the_resolved_catalog_key() {
    use agent_client_protocol::Agent;
    use crate::agent::config::{EndpointsConfig, ModelEntry};
    for (asked, expected) in [
        ("openai-key/gpt-6.2-astra", "openai-key/gpt-6.2-astra"),
        ("openai-key-b/gpt-6.2-astra", "openai-key-b/gpt-6.2-astra"),
        // A bare id from an ACP or headless client: the last row that sends it.
        ("gpt-6.2-astra", "openai-key-b/gpt-6.2-astra"),
    ] {
        let (agent, sid, mut rx) = switch_hooks_agent("key-sent-test", "test-model", None);
        for key in ["chatgpt/gpt-6.2-astra", "openai-key/gpt-6.2-astra", "openai-key-b/gpt-6.2-astra"] {
            let mut entry = ModelEntry::fallback("gpt-6.2-astra", &EndpointsConfig::default());
            entry.info.user_selectable = true;
            agent.models_manager.insert_test_entry(key, entry);
        }
        let mut sent = None;
        let (result, ()) = tokio::join!(agent.set_session_model(set_model_request(&sid, asked)), async {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    crate::session::SessionCommand::GetActiveAgent { responds_to } => {
                        let _ = responds_to.send(None);
                    }
                    crate::session::SessionCommand::PreModelSwitch { responds_to, .. } => {
                        let _ = responds_to.send(Ok(()));
                    }
                    crate::session::SessionCommand::SetSessionModel { catalog_key, sampling_config, responds_to, .. } => {
                        sent = Some(catalog_key);
                        let _ = responds_to.send(Ok(acp::ModelId::new(sampling_config.model.clone())));
                        break;
                    }
                    _ => {}
                }
            }
        });
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(sent, Some(Some(expected.to_owned())), "asked for {asked}");
    }
}
