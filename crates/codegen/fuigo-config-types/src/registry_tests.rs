use super::*;
use crate::flags::ConfigSource;
use std::collections::BTreeMap;
use strum::IntoEnumIterator;

#[test]
fn every_feature_has_one_row_with_its_own_spellings() {
    for feature in Feature::iter() {
        assert_eq!(
            FEATURES.iter().filter(|spec| spec.id == feature).count(),
            1,
            "{feature:?} needs exactly one row in FEATURES",
        );
    }
    assert_eq!(
        Feature::iter().count(),
        FEATURES.len(),
        "the enum and FEATURES disagree: a variant has no row, or a row has no variant",
    );

    for spec in FEATURES {
        assert_eq!(spec.path, format!("features.{}", spec.key));
        assert_eq!(
            FEATURES.iter().filter(|s| s.key == spec.key).count(),
            1,
            "{} is on two rows",
            spec.key,
        );
        assert_eq!(
            FEATURES.iter().filter(|s| s.env == spec.env).count(),
            1,
            "{} is read by two features",
            spec.env,
        );
    }
}

/// Product decisions, stated here rather than read back out of the table.
#[test]
fn registered_settings() {
    let rows: BTreeMap<_, _> = FEATURES
        .iter()
        .map(|spec| (spec.key, (spec.env, spec.default_enabled)))
        .collect();
    assert_eq!(
        rows,
        BTreeMap::from([
            ("session_search", ("FUIGO_SESSION_SEARCH", true)),
            ("lsp_tools", ("FUIGO_LSP_TOOLS", false)),
            ("web_fetch", ("FUIGO_WEB_FETCH", false)),
            ("session_recap", ("FUIGO_SESSION_RECAP", true)),
            ("ask_user_question", ("FUIGO_ASK_USER_QUESTION", true)),
            ("voice_mode", ("FUIGO_VOICE_MODE", true)),
            ("write_file", ("FUIGO_WRITE_FILE", true)),
            ("feedback", ("FUIGO_FEEDBACK_ENABLED", true)),
            ("feedback_trace_card", ("FUIGO_FEEDBACK_TRACE_CARD", false)),
            ("turn_summary", ("FUIGO_TURN_SUMMARY", true)),
            ("cancel_rewind", ("FUIGO_CANCEL_REWIND", true)),
            (
                "compaction_verbatim_input",
                ("FUIGO_COMPACTION_VERBATIM_INPUT", true),
            ),
            ("two_pass_compaction", ("FUIGO_TWO_PASS_COMPACTION", true)),
            ("idle_compaction", ("FUIGO_IDLE_COMPACTION", true)),
            ("backend_tools", ("FUIGO_BACKEND_SEARCH", true)),
            ("auto_wake", ("FUIGO_AUTO_WAKE", true)),
            (
                "subagent_worktree_snapshot",
                ("FUIGO_SUBAGENT_WORKTREE_SNAPSHOT", false),
            ),
            (
                "active_agent_messages",
                ("FUIGO_ACTIVE_AGENT_MESSAGES", false),
            ),
            (
                "repo_status_in_system_prompt",
                ("FUIGO_REPO_STATUS_IN_SYSTEM_PROMPT", true),
            ),
            ("terminal_theme", ("FUIGO_TERMINAL_THEME", false)),
            ("peer_messaging", ("FUIGO_PEER_MESSAGING", true)),
            ("machine_peers", ("FUIGO_MACHINE_PEERS", false)),
            (
                "subagent_model_inheritance",
                ("FUIGO_SUBAGENT_MODEL_INHERITANCE", false),
            ),
            ("dashboard_registry", ("FUIGO_DASHBOARD_REGISTRY", true)),
            (
                "rewind_shell_snapshots",
                ("FUIGO_REWIND_SHELL_SNAPSHOTS", false),
            ),
            ("remote_control", ("FUIGO_REMOTE", false)),
        ]),
    );
}

/// F1 lane A: peer messaging is on by default, and the session registry is its own key, on by default, with no remote tier.
#[test]
fn f1a_peer_messaging_and_dashboard_registry_default_on() {
    let row = |key: &str| FEATURES.iter().find(|spec| spec.key == key);
    let peer = row("peer_messaging").expect("peer_messaging row");
    assert!(peer.default_enabled, "peer_messaging defaults on");
    let registry = row("dashboard_registry").expect("dashboard_registry row");
    assert!(registry.default_enabled, "dashboard_registry defaults on");
    assert_eq!(registry.path, "features.dashboard_registry");
    assert_eq!(registry.env, "FUIGO_DASHBOARD_REGISTRY");
    assert!(registry.remote.is_none(), "local-only: no remote tier");
    // A pin of false beats an env "on", as for every feature.
    let pinned_off = registry.id.resolve(FeatureSources {
        pin: Some(false),
        env: Some(true),
        ..FeatureSources::default()
    });
    assert!(!pinned_off.value);
}

/// R-14: the dashboard key is not the cloud `[cli] session_registry` key: no `session_registry` feature row or env exists,
/// so neither key can read the other.
#[test]
fn r14_dashboard_registry_is_independent_of_the_cloud_session_registry_key() {
    assert!(
        FEATURES
            .iter()
            .all(|spec| spec.key != "session_registry" && spec.env != "FUIGO_SESSION_REGISTRY")
    );
    let row = FEATURES
        .iter()
        .find(|spec| spec.key == "dashboard_registry")
        .expect("row");
    assert_eq!(row.path, "features.dashboard_registry");
    assert_eq!(row.env, "FUIGO_DASHBOARD_REGISTRY");
    assert!(
        Feature::DashboardRegistry
            .resolve(FeatureSources::default())
            .value
    );
}

/// A row wired to a neighbour's field type-checks, so each case sets one field and a wrong projection reads nothing.
#[test]
fn every_registered_feature_reads_its_own_remote_setting() {
    for spec in FEATURES {
        let value = !spec.default_enabled;
        let mut settings = RemoteSettings::default();
        match spec.id {
            Feature::SessionSearch => settings.session_search = Some(value),
            Feature::LspTools => settings.lsp_tools_enabled = Some(value),
            Feature::WebFetch => settings.web_fetch_enabled = Some(value),
            Feature::SessionRecap => settings.session_recap = Some(value),
            Feature::AskUserQuestion => settings.ask_user_question_enabled = Some(value),
            Feature::VoiceMode => settings.voice_mode_enabled = Some(value),
            Feature::WriteFile => settings.write_file_enabled = Some(value),
            Feature::Feedback => settings.feedback_enabled = Some(value),
            Feature::FeedbackTraceCard => settings.feedback_trace_card_enabled = Some(value),
            Feature::TurnSummary => settings.turn_summary = Some(value),
            Feature::CancelRewind => settings.cancel_rewind_enabled = Some(value),
            Feature::CompactionVerbatimInput => settings.compaction_verbatim_input = Some(value),
            Feature::TwoPassCompaction => settings.two_pass_compaction_enabled = Some(value),
            Feature::IdleCompaction => settings.idle_compaction_enabled = Some(value),
            Feature::AutoWake => settings.auto_wake_enabled = Some(value),
            Feature::SubagentWorktreeSnapshot => {
                settings.subagent_worktree_snapshot_enabled = Some(value)
            }
            Feature::ActiveAgentMessages => settings.active_agent_messages_enabled = Some(value),
            Feature::RepoStatusInSystemPrompt => {
                settings.repo_status_in_system_prompt = Some(value)
            }
            // The rows with no remote tier, stated as such rather than as a projection that reads nothing
            Feature::BackendTools
            | Feature::TerminalTheme
            | Feature::PeerMessaging
            | Feature::SubagentModelInheritance
            | Feature::DashboardRegistry
            | Feature::RewindShellSnapshots
            | Feature::MachinePeers
            | Feature::RemoteControl => {
                assert!(spec.remote.is_none(), "{} grew a remote tier", spec.key);
                continue;
            }
        }

        let resolved = spec.id.resolve(FeatureSources {
            remote: spec.id.remote_value(Some(&settings)),
            ..Default::default()
        });
        assert_eq!(
            resolved.source,
            ConfigSource::Remote,
            "{} reads no remote",
            spec.key
        );
        assert_eq!(
            resolved.value, value,
            "{} reads another feature's setting",
            spec.key,
        );
    }
}

#[test]
fn pin_outranks_env_outranks_config_outranks_remote_outranks_default() {
    let pinned = Feature::SessionSearch.resolve(FeatureSources {
        pin: Some(true),
        env: Some(false),
        config: Some(false),
        remote: Some(false),
    });
    assert!(pinned.value);
    assert_eq!(pinned.source, ConfigSource::Requirement);

    let from_env = Feature::SessionSearch.resolve(FeatureSources {
        env: Some(true),
        config: Some(false),
        remote: Some(false),
        ..Default::default()
    });
    assert!(from_env.value);
    assert_eq!(from_env.source, ConfigSource::Env);

    let configured = Feature::SessionSearch.resolve(FeatureSources {
        config: Some(true),
        remote: Some(false),
        ..Default::default()
    });
    assert!(configured.value);
    assert_eq!(configured.source, ConfigSource::Config);

    let remote = Feature::SessionSearch.resolve(FeatureSources {
        remote: Some(false),
        ..Default::default()
    });
    assert!(!remote.value);
    assert_eq!(remote.source, ConfigSource::Remote);

    let fallback = Feature::SessionSearch.resolve(FeatureSources::default());
    assert!(fallback.value);
    assert_eq!(fallback.source, ConfigSource::Default);
}

#[test]
fn off_reason_names_the_setting_that_turned_it_off() {
    let on = Feature::SessionSearch.off_reason(FeatureSources {
        env: Some(true),
        ..Default::default()
    });
    assert_eq!(on, None);

    for (sources, reason) in [
        (
            FeatureSources {
                pin: Some(false),
                ..Default::default()
            },
            "a requirements.toml pin or an MDM policy",
        ),
        (
            FeatureSources {
                env: Some(false),
                ..Default::default()
            },
            "the FUIGO_SESSION_SEARCH environment variable",
        ),
        (
            FeatureSources {
                config: Some(false),
                ..Default::default()
            },
            "the session_search key in config.toml or managed_config.toml",
        ),
        (
            FeatureSources {
                remote: Some(false),
                ..Default::default()
            },
            "a remote setting",
        ),
    ] {
        assert_eq!(
            Feature::SessionSearch.off_reason(sources).as_deref(),
            Some(reason),
        );
    }

    // `lsp_tools` is the default-off row, so nothing has to set it.
    assert_eq!(
        Feature::LspTools
            .off_reason(FeatureSources::default())
            .as_deref(),
        Some("the default"),
    );
}

/// P183 round 5: fuigo-config refuses an admin requirements layer whose registry feature pin is not a bool, from its own list
/// (it cannot depend on this crate). Every registry key must be on that list, or a mistyped pin would be silently ignored.
#[test]
fn every_registry_feature_is_a_requirements_bool_pin_p183r5() {
    for spec in FEATURES {
        assert!(
            fuigo_config::REQUIREMENTS_BOOL_FEATURES.contains(&spec.key),
            "{} missing from fuigo_config::REQUIREMENTS_BOOL_FEATURES",
            spec.key
        );
    }
}

#[test]
fn machine_peers_defaults_off_and_requirements_win() {
    let feature = Feature::MachinePeers;
    assert!(!feature.resolve(FeatureSources::default()).value);
    assert_eq!(feature.path(), "features.machine_peers");
    assert_eq!(feature.env(), "FUIGO_MACHINE_PEERS");
    assert!(
        !feature
            .resolve(FeatureSources {
                pin: Some(false),
                env: Some(true),
                config: Some(true),
                remote: None,
            })
            .value
    );
}
