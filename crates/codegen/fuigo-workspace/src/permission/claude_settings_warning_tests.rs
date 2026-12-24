//! 75.F1: permission rules that do not load warn at session open instead of being skipped silently.
use super::*;

fn project(settings: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    std::fs::create_dir(dir.path().join(".claude")).unwrap();
    std::fs::write(dir.path().join(".claude/settings.json"), settings).unwrap();
    dir
}

/// The warnings that name this project's settings file (the developer's own `~/.claude` may add others).
fn mine(dir: &tempfile::TempDir, trusted: bool) -> Vec<String> {
    let root = dir.path().display().to_string();
    permission_load_warnings(dir.path(), trusted)
        .into_iter()
        .filter(|w| w.contains(&root))
        .collect()
}

#[test]
fn invalid_json_warns_once_naming_the_file_and_the_reason() {
    let dir = project("{ \"permissions\": { \"deny\": [\"Bash(rm *)\"] ");
    let w = mine(&dir, true);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("settings.json"), "{w:?}");
    assert!(w[0].contains("not valid JSON"), "{w:?}");
    assert!(w[0].contains("did not load"), "{w:?}");
}

#[test]
fn a_bad_rule_warns_with_the_rule_and_the_reason_and_good_rules_stay_quiet() {
    let dir =
        project(r#"{"permissions":{"deny":["Bash(rm"],"allow":["Read(src/**)","NotebookEdit"]}}"#);
    let w = mine(&dir, true);
    assert_eq!(w.len(), 1, "one warning per file: {w:?}");
    assert!(w[0].contains("Bash(rm"), "{w:?}");
    assert!(w[0].contains("NotebookEdit"), "{w:?}");
    assert!(
        !w[0].contains("Read(src/**)"),
        "a rule that loaded is not reported: {w:?}"
    );
    assert!(w[0].contains("2 permission rules"), "{w:?}");
}

#[test]
fn a_valid_file_and_an_untrusted_project_file_produce_no_warning() {
    let ok = project(r#"{"permissions":{"allow":["Read(src/**)"]}}"#);
    assert!(mine(&ok, true).is_empty());
    // An untrusted folder's project file is not read at all, so it cannot warn either.
    let bad = project("not json");
    assert!(mine(&bad, false).is_empty());
}

#[test]
fn control_characters_in_a_rule_cannot_forge_terminal_output() {
    let dir = project("{\"permissions\":{\"allow\":[\"Bash(\\u001b[2Jx\"]}}");
    let w = mine(&dir, true);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(!w[0].chars().any(char::is_control), "{w:?}");
}

#[test]
fn a_settings_path_that_is_not_a_regular_file_warns() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    std::fs::create_dir_all(dir.path().join(".claude/settings.json")).unwrap();
    let w = mine(&dir, true);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("settings.json"), "{w:?}");
    assert!(w[0].contains("could not be read"), "{w:?}");
    assert!(w[0].contains("not a regular file"), "{w:?}");
}

#[test]
fn a_settings_file_behind_an_unusable_parent_warns_and_only_a_missing_file_is_absent() {
    // `.claude` is a file, so the settings path fails with NotADirectory, not NotFound: reported, not skipped.
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    std::fs::write(dir.path().join(".claude"), "x").unwrap();
    let w = mine(&dir, true);
    // One note per settings file under it (settings.json and settings.local.json).
    assert!(!w.is_empty(), "{w:?}");
    assert!(w.iter().all(|n| n.contains("could not be read")), "{w:?}");

    // No `.claude` at all is simply absent.
    let none = tempfile::tempdir().unwrap();
    std::fs::create_dir(none.path().join(".git")).unwrap();
    assert!(mine(&none, true).is_empty());
}

#[cfg(unix)]
#[test]
fn a_settings_file_in_a_directory_that_denies_search_warns() {
    use std::os::unix::fs::PermissionsExt;
    let dir = project(r#"{"permissions":{"deny":["Bash(rm *)"]}}"#);
    let claude = dir.path().join(".claude");
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o000)).unwrap();
    let denied = std::fs::metadata(claude.join("settings.json")).is_err();
    let w = mine(&dir, true);
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    if !denied {
        // Running as root: the kernel lets us through, so the denial cannot be produced here. The two tests above
        // drive the same non-NotFound branch with errors root also gets.
        return;
    }
    // The denial hides every file under `.claude`, so `settings.local.json` warns too when it is checked.
    assert!(!w.is_empty(), "{w:?}");
    assert!(w.iter().all(|n| n.contains("could not be read")), "{w:?}");
    assert!(w.iter().any(|n| n.contains("settings.json")), "{w:?}");
}

/// A trusted project whose `.fuigo/config.toml` holds `config` (and no Claude settings).
fn fuigo_project(config: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    std::fs::create_dir(dir.path().join(".fuigo")).unwrap();
    std::fs::write(dir.path().join(".fuigo/config.toml"), config).unwrap();
    dir
}

#[test]
fn a_project_config_that_is_not_valid_toml_warns_that_its_rules_did_not_load() {
    let dir = fuigo_project("[permission\ndeny = [\"Bash(rm:*)\"]\n");
    let w = mine(&dir, true);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("config.toml"), "{w:?}");
    assert!(w[0].contains("could not be loaded"), "{w:?}");
    assert!(w[0].contains("did not load"), "{w:?}");
    assert!(
        !w[0].contains("Bash(rm"),
        "the parser's quoted source line is not repeated: {w:?}"
    );
    // An untrusted project's config is not read, so it cannot warn either.
    assert!(mine(&dir, false).is_empty());
}

#[test]
fn a_project_config_rule_that_does_not_parse_or_never_matches_warns() {
    let dir = fuigo_project(
        "[permission]\ndeny = [\"Bogus(x)\", \"Read([bad)\", \"Bash(rm:*)\", \"Read(src/**)\"]\n",
    );
    let w = mine(&dir, true);
    assert_eq!(w.len(), 2, "{w:?}");
    assert!(
        w.iter()
            .any(|n| n.contains("1 permission rule in") && n.contains("`Bogus(x)`")),
        "{w:?}"
    );
    assert!(
        w.iter().any(|n| n.contains("deny rule Read([bad)")
            && n.contains("invalid path pattern")
            && n.contains("matches nothing")),
        "{w:?}"
    );
    assert!(
        !w.iter()
            .any(|n| n.contains("Bash(rm:*)") || n.contains("src/**")),
        "{w:?}"
    );
}

#[test]
fn a_claude_settings_path_rule_with_an_invalid_pattern_warns_and_others_stay_quiet() {
    let dir = project(
        r#"{"permissions":{"deny":["Edit([x)","Grep(**/*.rs)","Bash(echo [)"],"allow":["Read(src/**)"]}}"#,
    );
    let w = mine(&dir, true);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("deny rule Edit([x)"), "{w:?}");
    assert!(w[0].contains("settings.json"), "{w:?}");
}

#[test]
fn command_line_rules_that_are_skipped_or_never_match_are_noted() {
    let deny = [
        "Bogus(rm)".to_string(),
        "Read([x)".to_string(),
        "Bash(rm:*)".to_string(),
    ];
    let notes = crate::permission::resolution::cli_rule_notes(&["NotebookEdit".to_string()], &deny);
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(
        notes[0].starts_with("2 permission rules on the command line did not load"),
        "{notes:?}"
    );
    assert!(notes[0].contains("--deny `Bogus(rm)`"), "{notes:?}");
    assert!(notes[0].contains("--allow `NotebookEdit`"), "{notes:?}");
    assert!(
        notes[1].contains("deny rule Read([x) on the command line"),
        "{notes:?}"
    );
    assert!(
        crate::permission::resolution::cli_rule_notes(&[], &["Bash(rm:*)".to_string()]).is_empty()
    );
}

/// The managed config and requirements layers' `[permission]` rules warn like a config file's: a rule that does not
/// parse, a path rule that never matches, a section that is not valid, each naming its file; good rules stay quiet.
#[test]
fn managed_and_requirements_layers_warn_like_config_files() {
    let toml = |text: &str| -> toml::Value { toml::from_str(text).unwrap() };
    let managed = [fuigo_config::ManagedConfigLayer {
        value: toml("[permission]\ndeny = [\"Bogus(x)\", \"Bash(rm:*)\"]\n"),
        path: "/etc/fuigo/managed_config.toml".into(),
        is_system: true,
    }];
    let requirements = [
        fuigo_config::RequirementsLayer {
            value: toml("[permission]\ndeny = [\"Edit([bad)\", \"Read(src/**)\"]\n"),
            source: fuigo_config::RequirementsSource::File("/h/.fuigo/requirements.toml".into()),
            is_system: false,
        },
        fuigo_config::RequirementsLayer {
            value: toml("[permission]\nrules = 3\n"),
            source: fuigo_config::RequirementsSource::Mdm,
            is_system: true,
        },
    ];
    let w = crate::permission::resolution::admin_permission_warnings(&managed, &requirements);
    assert_eq!(w.len(), 3, "{w:?}");
    assert!(
        w[0].starts_with(
            "1 permission rule in /etc/fuigo/managed_config.toml did not load: `Bogus(x)`"
        ),
        "{w:?}"
    );
    assert!(
        w[1].contains(
            "deny rule Edit([bad) in /h/.fuigo/requirements.toml has an invalid path pattern"
        ),
        "{w:?}"
    );
    assert!(
        w[2].contains(fuigo_config::MDM_REQUIREMENTS_SOURCE),
        "{w:?}"
    );
    assert!(
        crate::permission::resolution::admin_permission_warnings(&managed[..0], &requirements[..0])
            .is_empty()
    );
}

/// A user-tier managed config or requirements file that does not load is dropped by the loader: say so, naming it.
#[test]
fn a_user_managed_or_requirements_file_that_does_not_load_warns() {
    let home = tempfile::tempdir().unwrap();
    assert!(crate::permission::resolution::user_admin_file_warnings(home.path()).is_empty());
    std::fs::write(home.path().join("managed_config.toml"), "[permission\n").unwrap();
    std::fs::write(home.path().join("requirements.toml"), "deny = [\n").unwrap();
    let w = crate::permission::resolution::user_admin_file_warnings(home.path());
    assert_eq!(w.len(), 2, "{w:?}");
    assert!(
        w[0].contains("managed_config.toml could not be loaded"),
        "{w:?}"
    );
    assert!(
        w[1].contains("requirements.toml could not be loaded"),
        "{w:?}"
    );
    assert!(
        w.iter()
            .all(|n| n.ends_with("so its permission rules did not load.")),
        "{w:?}"
    );
}
