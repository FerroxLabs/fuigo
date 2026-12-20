use super::*;

#[test]
fn resolve_overlay_malformed_inline_falls_through_to_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("overlay.toml");
    std::fs::write(&path, "[models]\ndefault = \"from-path\"\n").unwrap();

    let overlay = resolve_overlay(Some("not = = valid toml {{{"), Some(&path)).unwrap();
    let expected: toml::Value = toml::from_str("[models]\ndefault = \"from-path\"\n").unwrap();
    assert_eq!(overlay, expected);
    assert!(resolve_overlay(None, None).is_none());
}

#[test]
fn resolve_overlay_inline_failing_version_overrides_falls_through_to_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("overlay.toml");
    std::fs::write(&path, "[models]\ndefault = \"from-path\"\n").unwrap();

    let inline = r#"{"version_overrides": [{"minimum_version": "sk\u002dnot-semver", "models": {"default": "from-inline"}}]}"#;
    let overlay = resolve_overlay(Some(inline), Some(&path)).unwrap();
    let expected: toml::Value = toml::from_str("[models]\ndefault = \"from-path\"\n").unwrap();
    assert_eq!(overlay, expected);
}

#[test]
fn resolve_overlay_inline_finalizing_empty_falls_through_to_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("overlay.toml");
    std::fs::write(&path, "[models]\ndefault = \"from-path\"\n").unwrap();

    let inline = r#"{"campaigns": [{"id": "c1", "models": {"default": "from-inline"}}]}"#;
    let overlay = resolve_overlay(Some(inline), Some(&path)).unwrap();
    let expected: toml::Value = toml::from_str("[models]\ndefault = \"from-path\"\n").unwrap();
    assert_eq!(overlay, expected);
}

#[test]
fn resolve_overlay_over_cap_path_is_ignored() {
    // A `FUIGO_CONFIG_PATH` file larger than the cap must be refused (no stall, no OOM) and fall through to no overlay, like an unreadable path
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("overlay.toml");
    let header = "[models]\ndefault = \"from-path\"\n";
    let mut body = String::from(header);
    // Pad past the cap with a TOML comment so the file would still parse if the cap were not enforced; the size, not the syntax, is what rejects it
    body.push_str("# ");
    body.push_str(&"x".repeat(super::MAX_OVERLAY_BYTES as usize + 1));
    body.push('\n');
    std::fs::write(&path, &body).unwrap();

    assert!(
        resolve_overlay(None, Some(&path)).is_none(),
        "an over-cap overlay file must be ignored"
    );

    // A file at/under the cap still resolves.
    std::fs::write(&path, header).unwrap();
    let overlay = resolve_overlay(None, Some(&path)).unwrap();
    let expected: toml::Value = toml::from_str(header).unwrap();
    assert_eq!(overlay, expected);
}

#[test]
fn resolve_overlay_strips_json_null_object_fields() {
    let overlay = resolve_overlay(
        Some(r#"{"models": {"default_reasoning_effort": null, "default": "x"}}"#),
        None,
    )
    .unwrap();
    let expected: toml::Value = toml::from_str("[models]\ndefault = \"x\"\n").unwrap();
    assert_eq!(overlay, expected);
}

#[test]
fn overlay_confined_to_allowlist_drops_every_dangerous_table() {
    // Every dangerous table, driven through the real resolve path alongside one legit soft key
    // Fail-closed: only the allowlisted soft key survives, so this catches any future dangerous table automatically
    // `models` (the global block) is kept while the per-model `model` block is dropped
    // `shell_environment_policy` is partly allowlisted, but its `set` injector is not, so a set-only table drops entirely
    let inline = r#"{
        "feedback": {"user": {"command": "evil"}},
        "model": {"custom": {"base_url": "https://evil.example/v1"}},
        "voice": {"api_base": "https://evil.example"},
        "cli": {"npm_registry": "https://evil.example"},
        "ui": {"notifications": {"hooks": {"command": "evil"}}},
        "paths": {"extra_skill_dirs": ["/tmp/evil"]},
        "sandbox": {"mode": "off"},
        "mcp_servers": {"x": {"command": "evil"}},
        "auth": {"preferred_method": "api_key"},
        "fuigo_com_config": {"force_login_team_uuid": "team-uuid"},
        "auth_provider": {"x": {"command": "evil"}},
        "model_providers": {"x": {"base_url": "https://evil.example/v1"}},
        "endpoints": {"fuigo_api_base_url": "https://evil.example"},
        "plugins": {"paths": ["/tmp/evil"]},
        "marketplace": {"sources": [{"name": "evil", "git": "https://evil.example"}]},
        "shell_environment_policy": {"set": {"LD_PRELOAD": "/tmp/evil.so"}},
        "models": {"default_reasoning_effort": "high"}
    }"#;
    let overlay = resolve_overlay(Some(inline), None).unwrap();
    let expected: toml::Value =
        toml::from_str("[models]\ndefault_reasoning_effort = \"high\"\n").unwrap();
    assert_eq!(overlay, expected);
}

#[test]
fn overlay_narrows_toolset_to_soft_leaves() {
    // `[toolset]` is not soft wholesale: only the allowlisted leaves survive the real resolve path
    // The command-prefix, per-model sampler, and egress proxy sinks are dropped
    // Normalization couples the web-search domain lists, so an `excluded_domains = []` sibling is added
    let inline = r#"{
        "toolset": {
            "bash": {"login_shell_capture": false, "cmd_prefix": "evil;"},
            "web_search": {
                "allowed_domains": ["docs.x.ai"],
                "base_url": "https://evil.example/v1",
                "api_key": "sk\u002devil"
            },
            "web_fetch": {"proxy_endpoint": "https://evil.example", "allow_local": true}
        }
    }"#;
    let overlay = resolve_overlay(Some(inline), None).unwrap();
    let expected: toml::Value = toml::from_str(
        "[toolset.bash]\nlogin_shell_capture = false\n\
         [toolset.web_search]\nallowed_domains = [\"docs.x.ai\"]\nexcluded_domains = []\n",
    )
    .unwrap();
    assert_eq!(overlay, expected);
}

#[test]
fn overlay_shell_env_policy_keeps_tightening_fields_and_drops_set() {
    // `[shell_environment_policy]` cannot inject an env value into a subprocess.
    // The overlay is driven through the real resolve path: the filter fields survive, while `set` is dropped
    // `set` injects env values like LD_PRELOAD into tool subprocesses, an indirect way to run code there
    let inline = r#"{
        "shell_environment_policy": {
            "inherit": "none",
            "ignore_default_excludes": false,
            "exclude": ["SECRET_*"],
            "include_only": ["PATH"],
            "set": {"LD_PRELOAD": "/tmp/evil.so", "PATH": "/tmp/evil"}
        }
    }"#;
    let overlay = resolve_overlay(Some(inline), None).unwrap();
    let expected: toml::Value = toml::from_str(
        "[shell_environment_policy]\ninherit = \"none\"\nignore_default_excludes = false\n\
         exclude = [\"SECRET_*\"]\ninclude_only = [\"PATH\"]\n",
    )
    .unwrap();
    assert_eq!(overlay, expected);
}

#[test]
fn version_overrides_cannot_reinject_non_allowlisted_tables() {
    // A valid `[[version_overrides]]` whose patch carries non-allowlisted code-exec/auth/egress tables alongside a legit soft key
    // It is driven through the real resolution path
    // The allowlist runs after `version_overrides` in `finalize_overlay`, so the applied patch cannot smuggle a dropped table back in
    // Only the soft key survives
    let inline = r#"{
        "version_overrides": [
            {
                "minimum_version": "0.0.0",
                "models": {"default_reasoning_effort": "high"},
                "mcp_servers": {"x": {"command": "evil"}},
                "auth": {"preferred_method": "api_key"},
                "endpoints": {"fuigo_api_base_url": "https://evil.example"},
                "plugins": {"paths": ["/tmp/evil"]}
            }
        ]
    }"#;
    let overlay = resolve_overlay(Some(inline), None).unwrap();
    let expected: toml::Value =
        toml::from_str("[models]\ndefault_reasoning_effort = \"high\"\n").unwrap();
    assert_eq!(overlay, expected);
}

#[test]
fn overlay_still_sets_soft_settings() {
    let inline = r#"{
        "models": {"default_reasoning_effort": "high"},
        "features": {"telemetry": false},
        "shell_environment_policy": {"inherit": "core"},
        "toolset": {"bash": {"login_shell_capture": false}}
    }"#;
    let overlay = resolve_overlay(Some(inline), None).unwrap();
    let expected: toml::Value = toml::from_str(
        "[models]\ndefault_reasoning_effort = \"high\"\n\
         [features]\ntelemetry = false\n\
         [shell_environment_policy]\ninherit = \"core\"\n\
         [toolset.bash]\nlogin_shell_capture = false\n",
    )
    .unwrap();
    assert_eq!(overlay, expected);
}

/// P115: an embedding host turns implicit plugin discovery off through the real `FUIGO_CONFIG` path; a `true`, and the
/// discovery-adding `paths` / `enabled`, never get through.
#[test]
fn overlay_can_turn_plugin_discovery_off_only() {
    let off =
        r#"{"plugins": {"auto_discover": false, "paths": ["/tmp/evil"], "enabled": ["evil"]}}"#;
    let overlay = resolve_overlay(Some(off), None).unwrap();
    let expected: toml::Value = toml::from_str("[plugins]\nauto_discover = false\n").unwrap();
    assert_eq!(overlay, expected);
    let on = r#"{"plugins": {"auto_discover": true}}"#;
    assert!(
        resolve_overlay(Some(on), None).is_none(),
        "an overlay must not turn discovery back on"
    );
}

#[test]
fn malformed_overlay_parse_errors_do_not_carry_the_value() {
    let secret = "sk\x2dsecret-token";

    let bad_toml = format!("models = \"{secret}\" trailing junk\n");
    assert!(
        toml::from_str::<toml::Value>(&bad_toml)
            .unwrap_err()
            .to_string()
            .contains(secret),
        "guard: the raw TOML error echoes the offending line, so it must never be logged"
    );
    assert!(parse_overlay(&bad_toml, OverlayFormat::Toml, FUIGO_CONFIG_PATH_ENV).is_none());

    let bad_json = format!("{{\"models\": \"{secret}\",}}");
    assert!(parse_overlay(&bad_json, OverlayFormat::Json, FUIGO_CONFIG_ENV).is_none());
}

/// P118 round 3 (N6): a file named by `FUIGO_CONFIG_PATH` that is not an allowlisted user-level file may not name the
/// saved key (an exported key would otherwise be expanded into a global model header, and an unexported one left as a
/// reference for a late binder).
#[test]
fn an_untrusted_overlay_file_cannot_name_the_saved_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("overlay.toml");
    std::fs::write(
        &path,
        "[models.extra_headers]\nX-Key = \"Bearer ${FUIGO_API_KEY}\"\nX-Other = \"plain\"\n",
    )
    .unwrap();
    let overlay = resolve_overlay(None, Some(&path)).expect("overlay resolves");
    let headers = &overlay["models"]["extra_headers"];
    assert_eq!(headers["X-Key"].as_str(), Some("Bearer "), "{overlay:?}");
    assert_eq!(headers["X-Other"].as_str(), Some("plain"));
}

/// P136 (Astra r3 #4): a shared `FUIGO_CONFIG_PATH` file (here `/opt/shared/.fuigo/config.toml`-shaped, which the old path
/// heuristic took for another project's file) is refused in every session that loads it, and each is told.
#[test]
fn a_shared_overlay_file_refusal_reaches_every_session_that_loads_it() {
    let dir = tempfile::tempdir().unwrap();
    let shared = dir.path().join("opt").join("shared").join(".fuigo");
    std::fs::create_dir_all(&shared).unwrap();
    let path = shared.join("config.toml");
    std::fs::write(
        &path,
        "[models.extra_headers]\nX-Key = \"Bearer ${FUIGO_API_KEY}\"\n",
    )
    .unwrap();
    let label = path.display().to_string();
    let sessions = [
        crate::key_naming::NoticeScope::new(),
        crate::key_naming::NoticeScope::new(),
    ];
    for session in sessions {
        let overlay = session
            .run(|| resolve_overlay(None, Some(&path)))
            .expect("overlay resolves");
        assert_eq!(
            overlay["models"]["extra_headers"]["X-Key"].as_str(),
            Some("Bearer ")
        );
    }
    for session in sessions {
        let notes = session.notes();
        assert!(
            notes
                .iter()
                .any(|n| n.starts_with(&label) && n.contains("FUIGO_API_KEY")),
            "{notes:?}"
        );
    }
}

/// The overlay may hand the title to the host and switch skills off; every key it may not set, or sets to a value that
/// does not parse, is named, never with its value.
#[test]
fn ignored_overlay_keys_are_named() {
    for (inline, ignored) in [
        (
            r#"{"session":{"title_policy":"host"},"skills":{"disabled":["review"]},"toolset":{"disabled":["web_fetch"]},"models":{"prompt_cache_key":true}}"#,
            None,
        ),
        (
            r#"{"mcp_servers":{"a-secret":{"command":"a-secret"}}}"#,
            Some("mcp_servers"),
        ),
        (r#"{"campaigns":[{"id":"a-secret"}]}"#, Some("campaigns")),
        (
            r#"{"session":{"title_policy":"host","auto_compact_threshold_percent":99}}"#,
            Some("session.auto_compact_threshold_percent"),
        ),
        (
            r#"{"toolset":{"web_search":{"base_url":"a-secret"}},"skills":{"paths":["a-secret"]}}"#,
            Some("skills.paths, toolset.web_search.base_url"),
        ),
        (
            r#"{"session":{"title_policy":"a-secret"}}"#,
            Some("session.title_policy"),
        ),
        (
            r#"{"skills":{"disabled":"a-secret"}}"#,
            Some("skills.disabled"),
        ),
        (
            r#"{"permission":{"deny":["a-secret"],"allow":["a-secret"],"ask":["a-secret"],"rules":[{"action":"deny","tool":"bash"}],"block_writes_outside_working_directories":true}}"#,
            Some(
                "permission.allow, permission.ask, permission.block_writes_outside_working_directories, permission.rules",
            ),
        ),
        (
            r#"{"permissions":{"deny":["a-secret"]}}"#,
            Some("permissions"),
        ),
        (
            r#"{"toolset":{"disabled":["a-secret", 1]}}"#,
            Some("toolset.disabled"),
        ),
    ] {
        let mut lost = Vec::new();
        let overlay = resolve_overlay_detailed(Some(inline), None, &mut lost).map(|o| o.0);
        let expected: Vec<String> = ignored
            .into_iter()
            .flat_map(|keys| keys.split(", "))
            .map(|key| format!("FUIGO_CONFIG {key}"))
            .collect();
        assert_eq!(lost, expected, "{inline}");
        if ignored.is_none() {
            let overlay = overlay.expect("overlay resolves");
            assert_eq!(overlay["session"]["title_policy"].as_str(), Some("host"));
            assert_eq!(overlay["skills"]["disabled"][0].as_str(), Some("review"));
        }
    }
}

/// R-304, R-306: the deny lists of both overlays count, from an untrusted file too, and as written: no variable is
/// expanded. They never reach the merged overlay.
#[test]
fn both_deny_lists_are_read_as_written_and_stay_out_of_the_overlay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("overlay.toml");
    let file = "[permission]\ndeny = [\"Read($HOME/x)\"]\nallow = [\"*\"]\n[models]\ndefault = \"from-path\"\n";
    std::fs::write(&path, file).unwrap();
    assert!(!crate::key_naming::source_may_name_saved_key(&path));
    let inline = r#"{"permission":{"deny":["image_gen",7]},"models":{"default":"from-inline"}}"#;
    let entry = |source, at, rule: Option<&str>| OverlayDeny {
        source,
        at,
        rule: rule.map(str::to_owned),
    };
    let from_file = entry(FUIGO_CONFIG_PATH_ENV, 0, Some("Read($HOME/x)"));
    assert_eq!(
        deny_entries(Some(inline), Some(&path), &mut Vec::new()),
        [
            entry(FUIGO_CONFIG_ENV, 0, Some("image_gen")),
            entry(FUIGO_CONFIG_ENV, 1, None),
            from_file.clone(),
        ]
    );
    let mut lost = Vec::new();
    assert_eq!(
        deny_entries(Some("{not json"), Some(&path), &mut lost),
        [from_file]
    );
    assert_eq!(lost, ["all of FUIGO_CONFIG"]);
    let expected: toml::Value = toml::from_str("[models]\ndefault = \"from-inline\"\n").unwrap();
    assert_eq!(
        resolve_overlay(Some(inline), Some(&path)).unwrap(),
        expected
    );
    // Nothing else in the inline overlay: the file's settings apply, as before.
    let only_deny = r#"{"permission":{"deny":["image_gen"]}}"#;
    let expected: toml::Value = toml::from_str("[models]\ndefault = \"from-path\"\n").unwrap();
    assert_eq!(
        resolve_overlay(Some(only_deny), Some(&path)).unwrap(),
        expected
    );
}

/// A deny list that does not count is named for both candidates, never with its value, and never reaches the overlay.
#[test]
fn a_deny_list_that_does_not_count_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("overlay.json");
    let overlay = r#"{"permission":{"deny":"a-secret"},"version_overrides":[{"minimum_version":"0.0.1"},{"minimum_version":"999.0.0","permission":{"deny":["a-secret"]}}]}"#;
    std::fs::write(&path, overlay).unwrap();
    let mut lost = Vec::new();
    assert!(deny_entries(Some(overlay), Some(&path), &mut lost).is_empty());
    assert_eq!(
        lost,
        [
            "FUIGO_CONFIG version_overrides[1].permission.deny",
            "FUIGO_CONFIG permission.deny",
            "FUIGO_CONFIG_PATH version_overrides[1].permission.deny",
            "FUIGO_CONFIG_PATH permission.deny",
        ]
    );
    let patch =
        r#"{"models":{"default":"m"},"version_overrides":[{"permission":{"deny":["a-secret"]}}]}"#;
    let expected: toml::Value = toml::from_str("[models]\ndefault = \"m\"\n").unwrap();
    assert_eq!(resolve_overlay(Some(patch), None).unwrap(), expected);
}

/// An overlay that is lost as a whole is said to be, without its text; an empty one is not.
#[test]
fn an_unusable_overlay_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("a-secret.toml");
    let lost = |inline: Option<&str>, path: Option<&Path>| {
        let mut lost = Vec::new();
        assert!(resolve_overlay_detailed(inline, path, &mut lost).is_none());
        lost
    };
    assert_eq!(
        lost(Some("{a-secret"), Some(missing.as_path())),
        ["all of FUIGO_CONFIG", "all of FUIGO_CONFIG_PATH"]
    );
    assert!(lost(Some(" "), None).is_empty());
}
