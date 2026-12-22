use super::super::load::load_config_from_toml;
use super::super::mcp::{McpConfig, parse_mcp_config_with_oauth};
use super::*;
use toml::Value as TomlValue;
use toml::map::Map as TomlMap;
/// First-run `ensure` creates a 0-byte `$FUIGO_HOME/config.toml`.
/// Empty and whitespace-only files must parse as an empty table so the first settings write is not "refusing to overwrite unparseable".
/// Non-empty garbage still refuses.
#[test]
fn parse_existing_config_toml_blank_is_empty_table_not_unparseable() {
    for blank in ["", "   ", "\n", "\n\t  \n", " \r\n "] {
        let v = parse_existing_config_toml(blank)
            .unwrap_or_else(|e| panic!("blank {blank:?} must be an empty table, got {e}"));
        assert_eq!(
            v,
            TomlValue::Table(TomlMap::new()),
            "blank {blank:?} must be an empty table"
        );
    }
    let parsed = parse_existing_config_toml("[ui]\nyolo = true\n").unwrap();
    assert_eq!(
        parsed
            .get("ui")
            .and_then(|u| u.get("yolo"))
            .and_then(|v| v.as_bool()),
        Some(true)
    );
    assert!(
        parse_existing_config_toml("this is [not valid toml\n").is_err(),
        "non-empty unparseable TOML must still be refused"
    );
}
/// The `[toolset.ask_user_question]` settings write merges only that sub-table.
/// The toggled field lands, hand-written sibling keys survive, and no other `[toolset]` defaults (bash/web_search) are splatted into the user file.
/// All-None leaves the file untouched.
#[test]
fn ask_user_question_merge_writes_subtable_without_splatting_toolset() {
    let root_val: TomlValue =
        toml::from_str("[toolset.ask_user_question]\ntimeout_secs = 30\n").unwrap();
    let mut root = root_val.as_table().unwrap().clone();
    let ask = crate::tools::config::AskUserQuestionToolConfig {
        timeout_enabled: Some(false),
        ..Default::default()
    };
    merge_ask_user_question_section(&mut root, &ask);
    let toolset = root.get("toolset").and_then(|v| v.as_table()).unwrap();
    assert_eq!(toolset.len(), 1, "only ask_user_question may be written");
    let ask_tbl = toolset
        .get("ask_user_question")
        .and_then(|v| v.as_table())
        .unwrap();
    assert_eq!(
        ask_tbl.get("timeout_enabled").and_then(|v| v.as_bool()),
        Some(false)
    );
    assert_eq!(
        ask_tbl.get("timeout_secs").and_then(|v| v.as_integer()),
        Some(30),
        "hand-written sibling keys must survive the merge"
    );
    let reparsed = load_config_from_toml(&TomlValue::Table(root.clone()));
    assert_eq!(reparsed.ask_user_question.timeout_enabled, Some(false));
    assert_eq!(reparsed.ask_user_question.timeout_secs, Some(30));
    let mut empty_root: TomlMap<String, TomlValue> = TomlMap::new();
    merge_ask_user_question_section(
        &mut empty_root,
        &crate::tools::config::AskUserQuestionToolConfig::default(),
    );
    assert!(
        empty_root.is_empty(),
        "all-None must not create an empty [toolset] header"
    );
    let mut scalar_root: TomlMap<String, TomlValue> = TomlMap::new();
    scalar_root.insert("toolset".into(), TomlValue::String("bogus".into()));
    merge_ask_user_question_section(&mut scalar_root, &ask);
    assert_eq!(
        scalar_root
            .get("toolset")
            .and_then(|v| v.get("ask_user_question"))
            .and_then(|a| a.get("timeout_enabled"))
            .and_then(|v| v.as_bool()),
        Some(false),
        "scalar [toolset] must be replaced so the write lands"
    );
}
/// The `[telemetry]` write merges only `trace_upload`: hand-written sibling telemetry keys survive, and an all-None config leaves the section alone.
#[test]
fn telemetry_merge_writes_trace_upload_without_splatting_section() {
    let root_val: TomlValue =
        toml::from_str("[telemetry]\ncustom_telemetry_flag = true\n").unwrap();
    let mut root = root_val.as_table().unwrap().clone();
    let telemetry = super::super::mcp::TelemetryPersistConfig {
        trace_upload: Some(true),
    };
    merge_section(&mut root, "telemetry", &telemetry);
    let section = root.get("telemetry").and_then(|v| v.as_table()).unwrap();
    assert_eq!(
        section.get("trace_upload").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        section
            .get("custom_telemetry_flag")
            .and_then(|v| v.as_bool()),
        Some(true),
        "hand-written sibling keys must survive the merge"
    );
    let reparsed = load_config_from_toml(&TomlValue::Table(root.clone()));
    assert_eq!(reparsed.telemetry.trace_upload, Some(true));
    let untouched_val: TomlValue = toml::from_str("[telemetry]\nevents_url = \"x\"\n").unwrap();
    let mut untouched = untouched_val.as_table().unwrap().clone();
    merge_section(
        &mut untouched,
        "telemetry",
        &super::super::mcp::TelemetryPersistConfig::default(),
    );
    assert_eq!(
        untouched
            .get("telemetry")
            .and_then(|v| v.get("events_url"))
            .and_then(|v| v.as_str()),
        Some("x"),
        "all-None must leave the existing section untouched"
    );
}
/// The `[features]` write merges only `feedback_trace_card`.
/// Hand-written sibling feature keys survive, and an all-None config leaves the section alone.
#[test]
fn features_merge_writes_feedback_trace_card_without_splatting_section() {
    let root_val: TomlValue = toml::from_str("[features]\nweb_fetch = true\n").unwrap();
    let mut root = root_val.as_table().unwrap().clone();
    let features = super::super::mcp::FeaturesPersistConfig {
        feedback_trace_card: Some(false),
        subagent_model_inheritance: None,
    };
    merge_section(&mut root, "features", &features);
    let section = root.get("features").and_then(|v| v.as_table()).unwrap();
    assert_eq!(
        section.get("feedback_trace_card").and_then(|v| v.as_bool()),
        Some(false)
    );
    assert_eq!(
        section.get("web_fetch").and_then(|v| v.as_bool()),
        Some(true),
        "hand-written sibling keys must survive the merge"
    );
    let reparsed = load_config_from_toml(&TomlValue::Table(root.clone()));
    assert_eq!(reparsed.features.feedback_trace_card, Some(false));
    let untouched_val: TomlValue = toml::from_str("[features]\nvoice_mode = false\n").unwrap();
    let mut untouched = untouched_val.as_table().unwrap().clone();
    merge_section(
        &mut untouched,
        "features",
        &super::super::mcp::FeaturesPersistConfig::default(),
    );
    assert_eq!(
        untouched
            .get("features")
            .and_then(|v| v.get("voice_mode"))
            .and_then(|v| v.as_bool()),
        Some(false),
        "all-None must leave the existing section untouched"
    );
}
#[test]
fn transport_oauth_client_id_takes_priority_over_block() {
    let json = r#"{
            "mcpServers": {
                "svc": {
                    "type": "http",
                    "url": "https://svc.example/mcp",
                    "oauth_client_id": "transport-client",
                    "oauth": { "clientId": "block-client" }
                }
            }
        }"#;
    let config: McpConfig = serde_json::from_str(json).expect("parse .mcp.json");
    let svc = config.mcp_servers.get("svc").unwrap();
    let oauth = svc.oauth_config().expect("oauth_config");
    assert_eq!(oauth.client_id.as_deref(), Some("transport-client"));
}
#[test]
fn parse_mcp_config_with_oauth_extracts_byo_client_id() {
    let json = r#"{
            "mcpServers": {
                "slack": {
                    "type": "http",
                    "url": "https://mcp.slack.example/mcp",
                    "oauth": { "clientId": "slack-byo-client" }
                },
                "plain": {
                    "type": "http",
                    "url": "https://plain.example/mcp"
                }
            }
        }"#;
    let config: McpConfig = serde_json::from_str(json).expect("parse .mcp.json");
    let (servers, oauth) = parse_mcp_config_with_oauth(&config, "test", &|s| s.to_string());
    assert_eq!(servers.len(), 2);
    assert_eq!(oauth.len(), 1);
    assert_eq!(
        oauth.get("slack").unwrap().client_id.as_deref(),
        Some("slack-byo-client")
    );
    assert!(!oauth.contains_key("plain"));
}
/// The merge recurses into nested tables and only ever inserts.
/// A key inside `[ui.status_line]` that this build does not model is therefore not at risk from a settings write.
/// The status-line parser relies on this: it reports an unknown key rather than refusing to persist the section over it.
#[test]
fn merge_section_preserves_unmodeled_fields_inside_a_nested_table() {
    let mut table = TomlMap::new();
    let mut status_line = TomlMap::new();
    status_line.insert("type".into(), TomlValue::String("builtin".into()));
    status_line.insert("colour".into(), TomlValue::String("red".into()));
    let mut ui = TomlMap::new();
    ui.insert("status_line".into(), TomlValue::Table(status_line));
    table.insert("ui".into(), TomlValue::Table(ui));
    let cfg = crate::agent::config::UiConfig {
        status_line: fuigo_status_line::test_support::StatusLineConfigFixture::from_kind(
            fuigo_status_line::StatusLineType::Command,
        )
        .with_command("~/status_line.sh")
        .into_config(),
        ..Default::default()
    };
    merge_section(&mut table, "ui", &cfg);
    let written = table
        .get("ui")
        .and_then(|v| v.as_table())
        .and_then(|t| t.get("status_line"))
        .and_then(|v| v.as_table())
        .expect("the section survives");
    assert_eq!(
        written.get("colour").and_then(|v| v.as_str()),
        Some("red"),
        "a key this build does not model must survive a write of the ones it does"
    );
    assert_eq!(
        written.get("type").and_then(|v| v.as_str()),
        Some("command")
    );
}
#[test]
fn merge_section_preserves_unmodeled_fields() {
    let mut table = TomlMap::new();
    let mut ui = TomlMap::new();
    ui.insert("show_timestamps".into(), TomlValue::Boolean(true));
    ui.insert(
        "auto_dark_theme".into(),
        TomlValue::String("tokyonight".into()),
    );
    ui.insert("custom_user_key".into(), TomlValue::Integer(42));
    table.insert("ui".into(), TomlValue::Table(ui));
    let cfg = crate::agent::config::UiConfig::default();
    merge_section(&mut table, "ui", &cfg);
    let ui = table.get("ui").unwrap().as_table().unwrap();
    assert_eq!(
        ui.get("show_timestamps").and_then(|v| v.as_bool()),
        Some(true),
        "pre-existing show_timestamps should survive merge with default struct"
    );
    assert_eq!(
        ui.get("auto_dark_theme").and_then(|v| v.as_str()),
        Some("tokyonight"),
        "pre-existing auto_dark_theme should survive merge with default struct"
    );
    assert_eq!(
        ui.get("custom_user_key").and_then(|v| v.as_integer()),
        Some(42),
        "truly unmodeled user-added key should survive merge"
    );
}
#[test]
fn merge_section_nested_display_refresh_preserves_future_knob() {
    let mut table = TomlMap::new();
    let mut ui = TomlMap::new();
    let mut dr = TomlMap::new();
    dr.insert("probe_enabled".into(), TomlValue::Boolean(true));
    dr.insert("future_knob".into(), TomlValue::Integer(42));
    ui.insert("display_refresh".into(), TomlValue::Table(dr));
    table.insert("ui".into(), TomlValue::Table(ui));
    let mut cfg = crate::agent::config::UiConfig::default();
    cfg.display_refresh.probe_enabled = Some(false);
    merge_section(&mut table, "ui", &cfg);
    let nested = table
        .get("ui")
        .and_then(|v| v.as_table())
        .and_then(|u| u.get("display_refresh"))
        .and_then(|v| v.as_table())
        .expect("display_refresh table");
    assert_eq!(
        nested.get("probe_enabled").and_then(|v| v.as_bool()),
        Some(false)
    );
    assert_eq!(
        nested.get("future_knob").and_then(|v| v.as_integer()),
        Some(42),
        "unknown nested keys must survive shallow-looking settings writes"
    );
}
#[test]
fn merge_section_updates_modeled_fields_preserving_unmodeled() {
    let mut table = TomlMap::new();
    let mut ui = TomlMap::new();
    ui.insert("yolo".into(), TomlValue::Boolean(false));
    ui.insert("show_timestamps".into(), TomlValue::Boolean(true));
    ui.insert(
        "auto_light_theme".into(),
        TomlValue::String("fuigoday".into()),
    );
    table.insert("ui".into(), TomlValue::Table(ui));
    let cfg = crate::agent::config::UiConfig {
        yolo: true,
        ..Default::default()
    };
    merge_section(&mut table, "ui", &cfg);
    let ui = table.get("ui").unwrap().as_table().unwrap();
    assert_eq!(
        ui.get("yolo").and_then(|v| v.as_bool()),
        Some(true),
        "modeled field yolo should be updated"
    );
    assert_eq!(
        ui.get("show_timestamps").and_then(|v| v.as_bool()),
        Some(true),
        "pre-existing field not in serialized output should be preserved"
    );
    assert_eq!(
        ui.get("auto_light_theme").and_then(|v| v.as_str()),
        Some("fuigoday"),
        "pre-existing field not in serialized output should be preserved"
    );
}
#[test]
fn merge_section_creates_new_section() {
    let mut table = TomlMap::new();
    assert!(table.get("ui").is_none());
    let cfg = crate::agent::config::UiConfig {
        yolo: true,
        ..Default::default()
    };
    merge_section(&mut table, "ui", &cfg);
    let ui = table.get("ui").unwrap().as_table().unwrap();
    assert_eq!(ui.get("yolo").and_then(|v| v.as_bool()), Some(true));
}
/// A default `SessionConfig` save must not write `load_envrc`; a stray `true` would override a managed-config `load_envrc = false`.
/// `load_envrc` is `Option<bool>` with `skip_serializing_if`, so a field the user never set stays off disk.
#[test]
fn merge_section_session_default_does_not_leak_load_envrc() {
    let mut table = TomlMap::new();
    assert!(table.get("session").is_none());
    let cfg = crate::agent::config::SessionConfig::default();
    merge_section(&mut table, "session", &cfg);
    if let Some(session) = table.get("session").and_then(|v| v.as_table()) {
        assert!(
            session.get("load_envrc").is_none(),
            "PR 12 R1 Bug 1: pager-side save with default SessionConfig must \
             NOT serialize load_envrc — that would override managed-config \
             policy. Found: {:?}",
            session.get("load_envrc"),
        );
        assert!(
            session.get("auto_compact_threshold_percent").is_none(),
            "default auto_compact_threshold_percent must not be serialized either"
        );
    }
}
/// Companion to the above: the user explicitly commits a non-default `auto_compact_threshold_percent`.
/// The field is serialized but `load_envrc` (still default None) is NOT.
/// Pins the asymmetry: committing one [session] field does not "claim" the rest.
#[test]
fn merge_section_session_explicit_value_does_not_drag_load_envrc() {
    let mut table = TomlMap::new();
    let mut session = TomlMap::new();
    session.insert("load_envrc".into(), TomlValue::Boolean(false));
    table.insert("session".into(), TomlValue::Table(session));
    let cfg = crate::agent::config::SessionConfig {
        auto_compact_threshold_percent: Some(70),
        load_envrc: None,
        title_policy: None,
        auto_compact_max_tokens: None,
    };
    merge_section(&mut table, "session", &cfg);
    let session = table.get("session").unwrap().as_table().unwrap();
    assert_eq!(
        session
            .get("auto_compact_threshold_percent")
            .and_then(|v| v.as_integer()),
        Some(70),
    );
    assert_eq!(
        session.get("load_envrc").and_then(|v| v.as_bool()),
        Some(false),
        "pre-existing load_envrc must survive a partial settings save"
    );
}
/// Follow-on: the user DOES explicitly set `load_envrc = false` via TOML.
/// The value round-trips correctly through `load_config_from_toml`, a mutation, and `merge_section`.
/// `None` means "absent on disk"; `Some(false)` means "user explicitly disabled".
/// The distinction must survive a save.
#[test]
fn session_load_envrc_explicit_false_round_trips() {
    let raw_config: TomlValue = toml::from_str(
        r#"
            [session]
            load_envrc = false
            "#,
    )
    .unwrap();
    let cfg = load_config_from_toml(&raw_config);
    assert_eq!(
        cfg.session.load_envrc,
        Some(false),
        "explicit load_envrc = false on disk must load as Some(false), not None"
    );
    let mut table = TomlMap::new();
    merge_section(&mut table, "session", &cfg.session);
    let session = table.get("session").unwrap().as_table().unwrap();
    assert_eq!(
        session.get("load_envrc").and_then(|v| v.as_bool()),
        Some(false),
        "explicit load_envrc = false must survive a save"
    );
}
#[test]
fn merge_section_empty_struct_preserves_existing_section() {
    let mut table = TomlMap::new();
    let mut harness = TomlMap::new();
    harness.insert("custom_key".into(), TomlValue::Boolean(true));
    harness.insert("another_key".into(), TomlValue::String("value".into()));
    table.insert("harness".into(), TomlValue::Table(harness));
    let cfg = crate::agent::config::HarnessConfig::default();
    merge_section(&mut table, "harness", &cfg);
    let harness = table.get("harness").unwrap().as_table().unwrap();
    assert_eq!(
        harness.get("custom_key").and_then(|v| v.as_bool()),
        Some(true),
        "existing fields must survive when struct serializes empty"
    );
    assert_eq!(
        harness.get("another_key").and_then(|v| v.as_str()),
        Some("value"),
    );
}
#[test]
fn ui_config_round_trip_preserves_pager_fields() {
    let toml_str = r#"
[ui]
yolo = true
show_timestamps = false
auto_dark_theme = "tokyonight"
auto_light_theme = "fuigoday"
"#;
    let root: TomlValue = toml::from_str(toml_str).unwrap();
    let cfg = load_config_from_toml(&root);
    assert!(cfg.ui.yolo);
    assert_eq!(cfg.ui.show_timestamps, Some(false));
    assert_eq!(cfg.ui.auto_dark_theme.as_deref(), Some("tokyonight"));
    assert_eq!(cfg.ui.auto_light_theme.as_deref(), Some("fuigoday"));
    let mut table = root.as_table().unwrap().clone();
    merge_section(&mut table, "ui", &cfg.ui);
    let ui = table.get("ui").unwrap().as_table().unwrap();
    assert_eq!(
        ui.get("show_timestamps").and_then(|v| v.as_bool()),
        Some(false)
    );
    assert_eq!(
        ui.get("auto_dark_theme").and_then(|v| v.as_str()),
        Some("tokyonight")
    );
    assert_eq!(
        ui.get("auto_light_theme").and_then(|v| v.as_str()),
        Some("fuigoday")
    );
    assert_eq!(ui.get("yolo").and_then(|v| v.as_bool()), Some(true));
}
#[test]
fn ui_config_hunk_tracker_mode_round_trips() {
    let root: TomlValue = toml::from_str("[ui]\nhunk_tracker_mode = \"off\"\n").unwrap();
    let cfg = load_config_from_toml(&root);
    assert_eq!(cfg.ui.hunk_tracker_mode.as_deref(), Some("off"));
    let mut table = root.as_table().unwrap().clone();
    merge_section(&mut table, "ui", &cfg.ui);
    let ui = table.get("ui").unwrap().as_table().unwrap();
    assert_eq!(
        ui.get("hunk_tracker_mode").and_then(|v| v.as_str()),
        Some("off")
    );
    let serialized = TomlValue::try_from(crate::agent::config::UiConfig::default()).unwrap();
    assert!(
        serialized
            .as_table()
            .unwrap()
            .get("hunk_tracker_mode")
            .is_none(),
        "hunk_tracker_mode=None must not appear in serialized output"
    );
}
#[test]
fn ui_config_serialization_behavior() {
    let cfg = crate::agent::config::UiConfig::default();
    let val = TomlValue::try_from(&cfg).unwrap();
    let table = val.as_table().unwrap();
    assert!(
        table.get("yolo").is_some(),
        "yolo must always serialize so revert-to-default persists"
    );
    assert!(
        table.get("compact_mode").is_some(),
        "compact_mode must always serialize so revert-to-default persists"
    );
    assert!(
        table.get("max_thoughts_width").is_some(),
        "max_thoughts_width must always serialize so revert-to-default persists"
    );
    assert!(
        table.get("show_timestamps").is_none(),
        "show_timestamps=None should not appear in serialized output"
    );
    assert!(
        table.get("auto_dark_theme").is_none(),
        "auto_dark_theme=None should not appear in serialized output"
    );
    assert!(
        table.get("theme").is_none(),
        "theme=None should not appear in serialized output"
    );
}
/// The settings-modal helpers in the parent module are 3-line wrappers around `update_config(|cfg| cfg.ui.<field> = ...)`.
/// To guard against future drift between the wrapper and the schema field, this test simulates each helper's closure against an in-memory `Config`.
/// We deliberately avoid disk I/O so the test stays hermetic.
///
/// The pattern mirrors exactly what `update_config` does internally: `let mut cfg = load_config_from_toml(...); f(&mut cfg);`.
#[test]
fn merge_section_full_save_config_simulation() {
    let original = r#"
[ui]
show_timestamps = true
auto_dark_theme = "tokyonight"
auto_light_theme = "fuigoday"

[models]
default = "grok-3"

[cli]
auto_update = true
"#;
    let root: TomlValue = toml::from_str(original).unwrap();
    let mut cfg = load_config_from_toml(&root);
    cfg.models.default = Some("grok-4".to_string());
    let mut table = root.as_table().unwrap().clone();
    merge_section(&mut table, "cli", &cfg.cli);
    merge_section(&mut table, "models", &cfg.models);
    merge_section(&mut table, "ui", &cfg.ui);
    merge_section(&mut table, "harness", &cfg.harness);
    let ui = table.get("ui").unwrap().as_table().unwrap();
    assert_eq!(
        ui.get("show_timestamps").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        ui.get("auto_dark_theme").and_then(|v| v.as_str()),
        Some("tokyonight")
    );
    assert_eq!(
        ui.get("auto_light_theme").and_then(|v| v.as_str()),
        Some("fuigoday")
    );
    let models = table.get("models").unwrap().as_table().unwrap();
    assert_eq!(
        models.get("default").and_then(|v| v.as_str()),
        Some("grok-4")
    );
}
#[test]
fn merge_section_revert_to_default_overwrites_old_value() {
    let mut table = TomlMap::new();
    let mut ui = TomlMap::new();
    ui.insert("yolo".into(), TomlValue::Boolean(true));
    ui.insert("compact_mode".into(), TomlValue::Boolean(true));
    table.insert("ui".into(), TomlValue::Table(ui));
    let cfg = crate::agent::config::UiConfig::default();
    merge_section(&mut table, "ui", &cfg);
    let ui = table.get("ui").unwrap().as_table().unwrap();
    assert_eq!(
        ui.get("yolo").and_then(|v| v.as_bool()),
        Some(false),
        "yolo=false must overwrite the old yolo=true"
    );
    assert_eq!(
        ui.get("compact_mode").and_then(|v| v.as_bool()),
        Some(false),
        "compact_mode=false must overwrite the old compact_mode=true"
    );
}
#[test]
fn merge_section_replaces_non_table_section() {
    let mut table = TomlMap::new();
    table.insert("ui".into(), TomlValue::String("garbage".into()));
    let cfg = crate::agent::config::UiConfig {
        yolo: true,
        ..Default::default()
    };
    merge_section(&mut table, "ui", &cfg);
    let ui = table.get("ui").unwrap().as_table().unwrap();
    assert_eq!(
        ui.get("yolo").and_then(|v| v.as_bool()),
        Some(true),
        "non-table section should be replaced with proper table"
    );
}
#[test]
fn models_config_serializes_only_some_fields() {
    let m = crate::agent::config::ModelsConfig {
        default: Some("grok-3".to_string()),
        ..Default::default()
    };
    let v = TomlValue::try_from(&m).expect("serialize ModelsConfig");
    if let TomlValue::Table(t) = v {
        assert_eq!(t.len(), 1);
        assert!(t.contains_key("default"));
        assert!(!t.contains_key("web_search"));
        assert!(!t.contains_key("session_summary"));
        assert!(!t.contains_key("image_description"));
        assert!(!t.contains_key("hidden_models"));
        assert!(!t.contains_key("disabled_models"));
        assert!(!t.contains_key("allowed_models"));
        assert!(!t.contains_key("agent_type"));
        assert_eq!(t.get("default").and_then(|x| x.as_str()), Some("grok-3"));
    } else {
        panic!("expected table from serialization");
    }
}
/// Canonical list of every `Option<T>` field in [`CliConfig`].
/// Kept in one place so both serialization and merge-section tests automatically cover newly-added fields without copy-pasting assertion lists.
const CLI_CONFIG_OPTION_FIELDS: &[&str] = &[
    "auto_update",
    "dismissed_version",
    "installer",
    "npm_registry",
    "channel",
    "use_leader",
    "show_tips",
    "worktree_type",
    "session_registry",
    "minimum_version",
    "maximum_version",
    "required_minimum_version",
    "required_maximum_version",
];
/// Assert that every `CliConfig` `Option<T>` field NOT in `present` is absent from `table`.
fn assert_cli_option_fields_absent(table: &TomlMap<String, TomlValue>, present: &[&str]) {
    for field in CLI_CONFIG_OPTION_FIELDS {
        if !present.contains(field) {
            assert!(
                !table.contains_key(*field),
                "expected Option field `{field}` to be absent when not set",
            );
        }
    }
}
#[test]
fn cli_config_serializes_only_some_fields() {
    let c = crate::agent::config::CliConfig {
        auto_update: Some(true),
        channel: Some("beta".to_string()),
        ..Default::default()
    };
    let v = TomlValue::try_from(&c).expect("serialize CliConfig");
    if let TomlValue::Table(t) = v {
        assert_eq!(t.len(), 2);
        assert!(t.contains_key("auto_update"));
        assert!(t.contains_key("channel"));
        assert_cli_option_fields_absent(&t, &["auto_update", "channel"]);
        assert_eq!(t.get("auto_update").and_then(|x| x.as_bool()), Some(true));
        assert_eq!(t.get("channel").and_then(|x| x.as_str()), Some("beta"));
    } else {
        panic!("expected table from serialization");
    }
}
#[test]
fn merge_section_cli_only_updates_set_fields_preserves_unmodeled() {
    let mut table = TomlMap::new();
    let mut cli = TomlMap::new();
    cli.insert("use_leader".into(), TomlValue::Boolean(true));
    cli.insert("show_tips".into(), TomlValue::Boolean(false));
    cli.insert(
        "custom_pager_key".into(),
        TomlValue::String("keep-this".into()),
    );
    table.insert("cli".into(), TomlValue::Table(cli));
    let cfg = crate::agent::config::CliConfig {
        auto_update: Some(false),
        dismissed_version: Some("v1.2.3".to_string()),
        ..Default::default()
    };
    merge_section(&mut table, "cli", &cfg);
    let c = table.get("cli").unwrap().as_table().unwrap();
    assert_eq!(c.get("auto_update").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(
        c.get("dismissed_version").and_then(|v| v.as_str()),
        Some("v1.2.3")
    );
    assert_eq!(c.get("use_leader").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(c.get("show_tips").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(
        c.get("custom_pager_key").and_then(|v| v.as_str()),
        Some("keep-this")
    );
    assert_cli_option_fields_absent(
        c,
        &[
            "auto_update",
            "dismissed_version",
            "use_leader",
            "show_tips",
        ],
    );
}
#[test]
fn merge_section_models_only_updates_set_fields_preserves_others() {
    let mut table = TomlMap::new();
    let mut models = TomlMap::new();
    models.insert("web_search".into(), TomlValue::String("old-search".into()));
    models.insert("unmodeled_foo".into(), TomlValue::String("keep-me".into()));
    table.insert("models".into(), TomlValue::Table(models));
    let cfg = crate::agent::config::ModelsConfig {
        default: Some("fuigo-new".to_string()),
        ..Default::default()
    };
    merge_section(&mut table, "models", &cfg);
    let m = table.get("models").unwrap().as_table().unwrap();
    assert_eq!(m.get("default").and_then(|v| v.as_str()), Some("fuigo-new"));
    assert_eq!(
        m.get("web_search").and_then(|v| v.as_str()),
        Some("old-search")
    );
    assert_eq!(
        m.get("unmodeled_foo").and_then(|v| v.as_str()),
        Some("keep-me")
    );
    assert!(!m.contains_key("session_summary"));
}
#[test]
fn persist_preferred_model_flow_roundtrips_via_load_and_new_from_toml_cfg() {
    let original = "[models]\ndefault = \"fuigo-old\"\nweb_search = \"some-search\"\n";
    let root: TomlValue = toml::from_str(original).unwrap();
    let mut cfg = load_config_from_toml(&root);
    cfg.models.default = Some("fuigo-persisted".to_string());
    let mut table = if let TomlValue::Table(t) = root {
        t
    } else {
        TomlMap::new()
    };
    merge_section(&mut table, "models", &cfg.models);
    let reloaded_root = TomlValue::Table(table);
    let reloaded = load_config_from_toml(&reloaded_root);
    assert_eq!(reloaded.models.default.as_deref(), Some("fuigo-persisted"));
    let cfg2 =
        crate::agent::config::Config::new_from_toml_cfg(&reloaded_root).expect("new_from_toml_cfg");
    assert_eq!(cfg2.models.default.as_deref(), Some("fuigo-persisted"));
}
#[test]
fn merge_section_cli_show_tips_writes_under_cli_section() {
    let mut table = TomlMap::new();
    let cfg = crate::agent::config::CliConfig {
        show_tips: Some(false),
        ..Default::default()
    };
    merge_section(&mut table, "cli", &cfg);
    let c = table.get("cli").unwrap().as_table().unwrap();
    assert_eq!(
        c.get("show_tips").and_then(|v| v.as_bool()),
        Some(false),
        "set_show_tips must persist Some(false) at `[cli].show_tips`"
    );
}
#[test]
fn merge_section_cli_show_tips_none_does_not_serialize() {
    let mut table = TomlMap::new();
    let cfg = crate::agent::config::CliConfig::default();
    assert!(cfg.show_tips.is_none());
    merge_section(&mut table, "cli", &cfg);
    if let Some(c) = table.get("cli").and_then(|v| v.as_table()) {
        assert!(
            c.get("show_tips").is_none(),
            "default show_tips: None must not serialize — \
             managed-config layering depends on absent-means-defer"
        );
    }
}
#[test]
fn merge_section_cli_session_picker_grouped_writes_under_cli_section() {
    let mut table = TomlMap::new();
    let cfg = crate::agent::config::CliConfig {
        session_picker_grouped: Some(false),
        ..Default::default()
    };
    merge_section(&mut table, "cli", &cfg);
    let c = table.get("cli").unwrap().as_table().unwrap();
    assert_eq!(
        c.get("session_picker_grouped").and_then(|v| v.as_bool()),
        Some(false),
        "Some(false) must round-trip to `[cli].session_picker_grouped`"
    );
}
#[test]
fn merge_section_cli_auto_update_writes_under_cli_section() {
    let mut table = TomlMap::new();
    let cfg = crate::agent::config::CliConfig {
        auto_update: Some(false),
        ..Default::default()
    };
    merge_section(&mut table, "cli", &cfg);
    let c = table.get("cli").unwrap().as_table().unwrap();
    assert_eq!(
        c.get("auto_update").and_then(|v| v.as_bool()),
        Some(false),
        "set_auto_update must persist Some(false) at `[cli].auto_update`"
    );
}
#[test]
fn merge_section_cli_use_leader_writes_under_cli_section() {
    let mut table = TomlMap::new();
    let cfg = crate::agent::config::CliConfig {
        use_leader: Some(true),
        ..Default::default()
    };
    merge_section(&mut table, "cli", &cfg);
    let c = table.get("cli").unwrap().as_table().unwrap();
    assert_eq!(
        c.get("use_leader").and_then(|v| v.as_bool()),
        Some(true),
        "Some(true) must round-trip to `[cli].use_leader`"
    );
}
/// Verify that `Option<bool>` with `skip_serializing_if` prevents one `[session]` field from dragging unrelated fields.
#[test]
fn merge_section_session_load_envrc_writes_under_session_section() {
    let mut table = TomlMap::new();
    let cfg = crate::agent::config::SessionConfig {
        load_envrc: Some(false),
        ..Default::default()
    };
    merge_section(&mut table, "session", &cfg);
    let s = table.get("session").unwrap().as_table().unwrap();
    assert_eq!(
        s.get("load_envrc").and_then(|v| v.as_bool()),
        Some(false),
        "Some(false) must round-trip to `[session].load_envrc`"
    );
}
#[test]
fn merge_section_session_load_envrc_does_not_drag_auto_compact() {
    let mut table = TomlMap::new();
    let cfg = crate::agent::config::SessionConfig {
        load_envrc: Some(true),
        auto_compact_threshold_percent: None,
        title_policy: None,
        auto_compact_max_tokens: None,
    };
    merge_section(&mut table, "session", &cfg);
    let s = table.get("session").unwrap().as_table().unwrap();
    assert_eq!(s.get("load_envrc").and_then(|v| v.as_bool()), Some(true));
    assert!(
        s.get("auto_compact_threshold_percent").is_none(),
        "default auto_compact_threshold_percent: None must not serialize \
         when only load_envrc is being committed"
    );
}
mod resolve_auto_compact {
    use super::super::super::RemoteSettings;
    use super::super::super::resolve::{
        DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT, ENV_AUTO_COMPACT_THRESHOLD_PERCENT,
        resolve_auto_compact_threshold,
    };
    use crate::agent::config::{Config, ConfigModelOverride, ModelInfo};
    use fuigo_test_support::EnvGuard;
    const TEST_MODEL: &str = "grok-4.5";
    const OTHER_MODEL: &str = "grok-4.3";
    macro_rules! isolated_percent {
        ($guard:expr) => {{
            if fuigo_test_support::env::rerun_in_own_process() {
                return;
            }
            $guard
        }};
    }
    #[test]
    fn explicit_user_percent_disables_default_cap() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        for (session, model, env) in [
            (Some(95), None, ""),
            (None, Some(95), ""),
            (None, None, "95"),
        ] {
            let _g = EnvGuard::set(ENV_AUTO_COMPACT_THRESHOLD_PERCENT, env);
            let mut cfg = make_cfg(session, model, Some(75));
            cfg.remote_settings
                .as_mut()
                .unwrap()
                .auto_compact_max_tokens = Some(250_000);
            let threshold = resolve_auto_compact_threshold(&cfg, TEST_MODEL, None);
            assert_eq!(threshold.effective(1_000_000, false), 95);
        }
    }

    #[test]
    fn explicit_max_tokens_applies_over_user_percent() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let mut cfg = make_cfg(None, Some(95), Some(75));
        cfg.session = toml::from_str("auto_compact_max_tokens = 300000").unwrap();
        cfg.remote_settings
            .as_mut()
            .unwrap()
            .auto_compact_max_tokens = Some(200_000);
        let threshold = resolve_auto_compact_threshold(&cfg, TEST_MODEL, None);
        assert_eq!(threshold.effective(1_000_000, false), 30);
        assert_eq!(threshold.effective(1_000_000, true), 30);
    }

    #[test]
    fn env_max_tokens_wins_over_session_and_remote() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let mut cfg = make_cfg(Some(95), None, Some(75));
        cfg.session.auto_compact_max_tokens = Some(300_000);
        cfg.remote_settings
            .as_mut()
            .unwrap()
            .auto_compact_max_tokens = Some(200_000);
        for (raw, expected) in [("100000", 10), ("0", 95), ("invalid", 30)] {
            let _env = fuigo_test_support::EnvGuard::set("FUIGO_AUTO_COMPACT_MAX_TOKENS", raw);
            assert_eq!(
                resolve_auto_compact_threshold(&cfg, TEST_MODEL, None).effective(1_000_000, true),
                expected
            );
        }
    }

    /// Build a `Config` populated with optional per-source values for the `TEST_MODEL`.
    /// Any `None` argument means "that source is unset".
    fn make_cfg(
        user_session: Option<u8>,
        user_per_model: Option<u8>,
        gb_global: Option<u8>,
    ) -> Config {
        let mut cfg = Config::default();
        cfg.session.auto_compact_threshold_percent = user_session;
        if let Some(v) = user_per_model {
            cfg.config_models.insert(
                TEST_MODEL.to_owned(),
                ConfigModelOverride {
                    auto_compact_threshold_percent: Some(v),
                    ..ConfigModelOverride::default()
                },
            );
        }
        if let Some(v) = gb_global {
            cfg.remote_settings = Some(RemoteSettings {
                auto_compact_threshold_percent: Some(v),
                ..RemoteSettings::default()
            });
        }
        cfg
    }
    /// ModelInfo populated with the GB per-model value (or none).
    fn model_info(gb_per_model: Option<u8>) -> ModelInfo {
        let mut info = ModelInfo::fallback(TEST_MODEL);
        info.auto_compact_threshold_percent = gb_per_model;
        info
    }
    fn resolve_auto_compact_threshold_percent(
        cfg: &Config,
        model: &str,
        info: Option<&ModelInfo>,
    ) -> u8 {
        resolve_auto_compact_threshold(cfg, model, info)
            .effective(info.map_or(0, |info| info.context_window.get()), true)
    }
    fn resolve(cfg: &Config, gb_per_model: Option<u8>) -> u8 {
        let info = model_info(gb_per_model);
        resolve_auto_compact_threshold_percent(cfg, TEST_MODEL, Some(&info))
    }
    #[test]
    fn all_unset_returns_default_85() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let cfg = make_cfg(None, None, None);
        assert_eq!(resolve(&cfg, None), DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT);
    }
    #[test]
    fn all_unset_no_model_info_returns_default_85() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let cfg = make_cfg(None, None, None);
        assert_eq!(
            resolve_auto_compact_threshold_percent(&cfg, TEST_MODEL, None),
            DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT
        );
    }
    fn resolve_with_window(cfg: &Config, window: u64) -> u8 {
        let mut info = model_info(None);
        info.context_window = std::num::NonZeroU64::new(window).unwrap();
        resolve_auto_compact_threshold_percent(cfg, TEST_MODEL, Some(&info))
    }
    #[test]
    fn a_window_of_800k_or_more_defaults_to_40_and_smaller_keeps_85() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let cfg = make_cfg(None, None, None);
        assert_eq!(resolve_with_window(&cfg, 1_000_000), 40);
        assert_eq!(resolve_with_window(&cfg, 800_000), 40);
        assert_eq!(resolve_with_window(&cfg, 272_000), 85);
    }
    #[test]
    fn a_flux_row_reporting_a_million_input_tokens_compacts_at_40() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let row = serde_json::json!({"id": "big-flux", "max_input_tokens": 1_000_000});
        let entry =
            crate::remote::client::parse_remote_model_value(&row, "https://x.test").unwrap();
        let cfg = make_cfg(None, None, None);
        assert_eq!(resolve_with_window(&cfg, entry.context_window.get()), 40);
    }
    #[test]
    fn an_explicit_setting_overrides_the_large_window_default() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        assert_eq!(
            resolve_with_window(&make_cfg(Some(70), None, None), 1_000_000),
            70
        );
        assert_eq!(
            resolve_with_window(&make_cfg(None, Some(60), None), 1_000_000),
            60
        );
        assert_eq!(
            resolve_with_window(&make_cfg(None, None, Some(90)), 1_000_000),
            90
        );
    }
    #[test]
    fn gb_global_only() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let cfg = make_cfg(None, None, Some(40));
        assert_eq!(resolve(&cfg, None), 40);
    }
    #[test]
    fn gb_per_model_beats_gb_global() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let cfg = make_cfg(None, None, Some(40));
        assert_eq!(resolve(&cfg, Some(90)), 90);
    }
    #[test]
    fn user_session_beats_gb_per_model() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let cfg = make_cfg(Some(75), None, None);
        assert_eq!(resolve(&cfg, Some(90)), 75);
    }
    #[test]
    fn user_session_beats_gb_global() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let cfg = make_cfg(Some(75), None, Some(40));
        assert_eq!(resolve(&cfg, None), 75);
    }
    #[test]
    fn user_per_model_beats_user_session() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let cfg = make_cfg(Some(75), Some(70), None);
        assert_eq!(resolve(&cfg, None), 70);
    }
    #[test]
    fn user_per_model_beats_gb_per_model() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let cfg = make_cfg(None, Some(70), None);
        assert_eq!(resolve(&cfg, Some(90)), 70);
    }
    #[test]
    fn user_per_model_beats_gb_global() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let cfg = make_cfg(None, Some(70), Some(40));
        assert_eq!(resolve(&cfg, None), 70);
    }
    #[test]
    fn user_per_model_beats_everything_below_env() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let cfg = make_cfg(Some(75), Some(70), Some(40));
        assert_eq!(resolve(&cfg, Some(90)), 70);
    }
    #[test]
    fn env_beats_user_per_model() {
        let _g = isolated_percent!(EnvGuard::set(ENV_AUTO_COMPACT_THRESHOLD_PERCENT, "50"));
        let cfg = make_cfg(Some(75), Some(70), Some(40));
        assert_eq!(resolve(&cfg, Some(90)), 50);
    }
    #[test]
    fn env_at_lower_bound_is_honored() {
        let _g = isolated_percent!(EnvGuard::set(ENV_AUTO_COMPACT_THRESHOLD_PERCENT, "0"));
        let cfg = make_cfg(Some(75), None, None);
        assert_eq!(resolve(&cfg, None), 0);
    }
    #[test]
    fn env_at_upper_bound_is_honored() {
        let _g = isolated_percent!(EnvGuard::set(ENV_AUTO_COMPACT_THRESHOLD_PERCENT, "100"));
        let cfg = make_cfg(Some(75), None, None);
        assert_eq!(resolve(&cfg, None), 100);
    }
    #[test]
    fn env_out_of_range_high_falls_through() {
        let _g = isolated_percent!(EnvGuard::set(ENV_AUTO_COMPACT_THRESHOLD_PERCENT, "101"));
        let cfg = make_cfg(Some(75), None, None);
        assert_eq!(resolve(&cfg, None), 75);
    }
    #[test]
    fn env_out_of_range_negative_falls_through() {
        let _g = isolated_percent!(EnvGuard::set(ENV_AUTO_COMPACT_THRESHOLD_PERCENT, "-1"));
        let cfg = make_cfg(Some(75), None, None);
        assert_eq!(resolve(&cfg, None), 75);
    }
    #[test]
    fn env_unparseable_falls_through() {
        let _g = isolated_percent!(EnvGuard::set(
            ENV_AUTO_COMPACT_THRESHOLD_PERCENT,
            "not-a-number"
        ));
        let cfg = make_cfg(Some(75), None, None);
        assert_eq!(resolve(&cfg, None), 75);
    }
    #[test]
    fn env_empty_falls_through_to_default() {
        let _g = isolated_percent!(EnvGuard::set(ENV_AUTO_COMPACT_THRESHOLD_PERCENT, ""));
        let cfg = make_cfg(None, None, None);
        assert_eq!(resolve(&cfg, None), DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT);
    }
    #[test]
    fn user_per_model_for_other_model_does_not_match() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let mut cfg = Config::default();
        cfg.session.auto_compact_threshold_percent = None;
        cfg.config_models.insert(
            OTHER_MODEL.to_owned(),
            ConfigModelOverride {
                auto_compact_threshold_percent: Some(70),
                ..ConfigModelOverride::default()
            },
        );
        assert_eq!(resolve(&cfg, None), DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT);
    }
    #[test]
    fn user_per_model_for_other_model_falls_through_to_user_session() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let mut cfg = Config::default();
        cfg.session.auto_compact_threshold_percent = Some(75);
        cfg.config_models.insert(
            OTHER_MODEL.to_owned(),
            ConfigModelOverride {
                auto_compact_threshold_percent: Some(70),
                ..ConfigModelOverride::default()
            },
        );
        assert_eq!(resolve(&cfg, None), 75);
    }
    #[test]
    fn missing_model_info_falls_through_to_gb_global() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let cfg = make_cfg(None, None, Some(40));
        assert_eq!(
            resolve_auto_compact_threshold_percent(&cfg, TEST_MODEL, None),
            40
        );
    }
    #[test]
    fn no_remote_settings_falls_through_to_default() {
        let _g = isolated_percent!(EnvGuard::unset(ENV_AUTO_COMPACT_THRESHOLD_PERCENT));
        let cfg = Config {
            remote_settings: None,
            ..Config::default()
        };
        assert_eq!(resolve(&cfg, None), DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT);
    }
    #[test]
    fn apply_does_not_merge_auto_compact_threshold_percent_into_model_info() {
        use crate::agent::config::{EndpointsConfig, ModelEntry};
        let endpoints = EndpointsConfig::default();
        let base = ModelEntry::fallback(TEST_MODEL, &endpoints);
        let over = ConfigModelOverride {
            auto_compact_threshold_percent: Some(42),
            ..ConfigModelOverride::default()
        };
        let merged = over.apply(TEST_MODEL, Some(base), &endpoints);
        assert_eq!(
            merged.info.auto_compact_threshold_percent, None,
            "ConfigModelOverride::apply must NOT merge `auto_compact_threshold_percent` \
             into ModelInfo — the resolver depends on the field staying empty so \
             user-per-model and GB-per-model remain distinguishable tiers"
        );
    }
}
#[test]
fn settings_helpers_target_correct_ui_fields() {
    fn apply<F: FnOnce(&mut Config)>(f: F) -> Config {
        let mut cfg = load_config_from_toml(&TomlValue::Table(TomlMap::new()));
        f(&mut cfg);
        cfg
    }
    let cfg = apply(|cfg| cfg.ui.compact_mode = true);
    assert!(cfg.ui.compact_mode, "set_compact_mode must set bool field");
    let cfg = apply(|cfg| cfg.ui.compact_mode = false);
    assert!(!cfg.ui.compact_mode);
    let cfg = apply(|cfg| cfg.ui.show_timestamps = Some(true));
    assert_eq!(cfg.ui.show_timestamps, Some(true));
    let cfg = apply(|cfg| cfg.ui.show_timestamps = Some(false));
    assert_eq!(cfg.ui.show_timestamps, Some(false));
    let cfg = apply(|cfg| cfg.ui.simple_mode = Some(true));
    assert_eq!(cfg.ui.simple_mode, Some(true));
    let cfg = apply(|cfg| cfg.ui.simple_mode = Some(false));
    assert_eq!(cfg.ui.simple_mode, Some(false));
    let cfg = apply(|cfg| cfg.ui.theme = Some("tokyonight".to_string()));
    assert_eq!(cfg.ui.theme, Some("tokyonight".to_string()));
    let cfg = apply(|cfg| cfg.ui.theme = Some("auto".to_string()));
    assert_eq!(cfg.ui.theme, Some("auto".to_string()));
    let cfg = apply(|cfg| cfg.ui.auto_dark_theme = Some("tokyonight".to_string()));
    assert_eq!(cfg.ui.auto_dark_theme, Some("tokyonight".to_string()));
    let cfg = apply(|cfg| cfg.ui.auto_light_theme = Some("fuigoday".to_string()));
    assert_eq!(cfg.ui.auto_light_theme, Some("fuigoday".to_string()));
    let cfg = apply(|cfg| cfg.ui.hunk_tracker_mode = Some("off".to_string()));
    assert_eq!(cfg.ui.hunk_tracker_mode, Some("off".to_string()));
    let cfg = apply(|cfg| cfg.ui.screen_mode = Some("minimal".to_string()));
    assert_eq!(cfg.ui.screen_mode, Some("minimal".to_string()));
    let cfg = apply(|cfg| cfg.ui.screen_mode = Some("fullscreen".to_string()));
    assert_eq!(cfg.ui.screen_mode, Some("fullscreen".to_string()));
}
#[test]
fn set_theme_round_trips_through_merge() {
    let original = r#"
[ui]
compact_mode = true
theme = "fuigonight"
auto_dark_theme = "tokyonight"
custom_user_key = "preserve-me"
"#;
    let root: TomlValue = toml::from_str(original).unwrap();
    let mut cfg = load_config_from_toml(&root);
    cfg.ui.theme = Some("tokyonight".to_string());
    let mut table = root.as_table().unwrap().clone();
    merge_section(&mut table, "ui", &cfg.ui);
    let ui = table.get("ui").unwrap().as_table().unwrap();
    assert_eq!(
        ui.get("theme").and_then(|v| v.as_str()),
        Some("tokyonight"),
        "theme must be set"
    );
    assert_eq!(
        ui.get("compact_mode").and_then(|v| v.as_bool()),
        Some(true),
        "unrelated modeled field must survive"
    );
    assert_eq!(
        ui.get("auto_dark_theme").and_then(|v| v.as_str()),
        Some("tokyonight"),
        "auto_dark_theme must survive"
    );
    assert_eq!(
        ui.get("custom_user_key").and_then(|v| v.as_str()),
        Some("preserve-me"),
        "unmodeled field must survive"
    );
}
#[test]
fn set_auto_dark_and_light_theme_round_trip_through_merge() {
    let original = r#"
[ui]
theme = "auto"
auto_dark_theme = "fuigonight"
auto_light_theme = "fuigoday"
custom_unknown_key = 42
"#;
    let root: TomlValue = toml::from_str(original).unwrap();
    let mut cfg = load_config_from_toml(&root);
    cfg.ui.auto_dark_theme = Some("tokyonight".to_string());
    cfg.ui.auto_light_theme = Some("rosepine-moon".to_string());
    let mut table = root.as_table().unwrap().clone();
    merge_section(&mut table, "ui", &cfg.ui);
    let ui = table.get("ui").unwrap().as_table().unwrap();
    assert_eq!(
        ui.get("auto_dark_theme").and_then(|v| v.as_str()),
        Some("tokyonight"),
    );
    assert_eq!(
        ui.get("auto_light_theme").and_then(|v| v.as_str()),
        Some("rosepine-moon"),
    );
    assert_eq!(
        ui.get("theme").and_then(|v| v.as_str()),
        Some("auto"),
        "theme=auto must survive"
    );
    assert_eq!(
        ui.get("custom_unknown_key").and_then(|v| v.as_integer()),
        Some(42),
        "unmodeled field must survive"
    );
}
#[test]
fn set_compact_mode_round_trips_through_merge() {
    let original = r#"
[ui]
compact_mode = false
auto_dark_theme = "tokyonight"
show_timestamps = true
custom_user_key = "preserve-me"
"#;
    let root: TomlValue = toml::from_str(original).unwrap();
    let mut cfg = load_config_from_toml(&root);
    cfg.ui.compact_mode = true;
    let mut table = root.as_table().unwrap().clone();
    merge_section(&mut table, "ui", &cfg.ui);
    let ui = table.get("ui").unwrap().as_table().unwrap();
    assert_eq!(
        ui.get("compact_mode").and_then(|v| v.as_bool()),
        Some(true),
        "compact_mode must be flipped"
    );
    assert_eq!(
        ui.get("auto_dark_theme").and_then(|v| v.as_str()),
        Some("tokyonight"),
        "unrelated UI field must survive"
    );
    assert_eq!(
        ui.get("show_timestamps").and_then(|v| v.as_bool()),
        Some(true),
        "show_timestamps must survive"
    );
    assert_eq!(
        ui.get("custom_user_key").and_then(|v| v.as_str()),
        Some("preserve-me"),
        "unmodeled (unknown to the UiConfig schema) field must survive — \
         this is the merge_section invariant the new helpers depend on"
    );
}
#[test]
fn set_show_timestamps_and_simple_mode_round_trip_through_merge() {
    let original = r#"
[ui]
compact_mode = true
custom_unknown_key = 42
"#;
    let root: TomlValue = toml::from_str(original).unwrap();
    let mut cfg = load_config_from_toml(&root);
    cfg.ui.show_timestamps = Some(false);
    cfg.ui.simple_mode = Some(false);
    let mut table = root.as_table().unwrap().clone();
    merge_section(&mut table, "ui", &cfg.ui);
    let ui = table.get("ui").unwrap().as_table().unwrap();
    assert_eq!(
        ui.get("show_timestamps").and_then(|v| v.as_bool()),
        Some(false),
    );
    assert_eq!(ui.get("simple_mode").and_then(|v| v.as_bool()), Some(false));
    assert_eq!(
        ui.get("compact_mode").and_then(|v| v.as_bool()),
        Some(true),
        "unrelated modeled field must survive"
    );
    assert_eq!(
        ui.get("custom_unknown_key").and_then(|v| v.as_integer()),
        Some(42),
        "unmodeled (unknown to the schema) field must survive"
    );
}

/// The user's own writer records the hash of the exact bytes it wrote; the plain writer records nothing.
#[tokio::test]
#[serial_test::serial]
#[serial_test::serial(FUIGO_HOME)]
async fn update_config_as_user_records_the_written_hash_and_update_config_does_not() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = tempfile::tempdir().expect("home");
    let _guard = fuigo_test_support::env::EnvGuard::set("FUIGO_HOME", home.path());
    let seq0 = super::super::current_seq();
    update_config(|c| c.ui.permission_mode = Some("auto".into()))
        .await
        .expect("plain write");
    assert_eq!(
        super::super::current_seq(),
        seq0,
        "a plain write is not a user write"
    );
    update_config_as_user(|c| c.ui.permission_mode = Some("always-approve".into()))
        .await
        .expect("user write");
    let on_disk = std::fs::read(home.path().join("config.toml")).expect("config.toml");
    let h = super::super::sha256_hex(&on_disk);
    assert!(
        super::super::newest_matching_since(seq0, &h).is_some(),
        "the ledger holds the hash of the file on disk"
    );
}

/// The `[features]` write also carries `subagent_model_inheritance`, next to hand-written siblings and without touching them.
#[test]
fn features_merge_writes_subagent_model_inheritance_without_splatting_section() {
    let root_val: TomlValue =
        toml::from_str("[features]\nweb_fetch = true\nfeedback_trace_card = false\n").unwrap();
    let mut root = root_val.as_table().unwrap().clone();
    let features = super::super::mcp::FeaturesPersistConfig {
        feedback_trace_card: None,
        subagent_model_inheritance: Some(true),
    };
    merge_section(&mut root, "features", &features);
    let section = root.get("features").and_then(|v| v.as_table()).unwrap();
    assert_eq!(
        section
            .get("subagent_model_inheritance")
            .and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        section.get("web_fetch").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        section.get("feedback_trace_card").and_then(|v| v.as_bool()),
        Some(false),
        "a key the write leaves unset keeps its on-disk value"
    );
    let reparsed = load_config_from_toml(&TomlValue::Table(root.clone()));
    assert_eq!(reparsed.features.subagent_model_inheritance, Some(true));
}

/// W-CLI-08 (lane G): run the real `update_config(f)` once per change in
/// `changes` against a `config.toml` holding `before` in a private
/// `FUIGO_HOME`, and return the file after each save. `None` in the parent of
/// the own-process rerun (the child does the work).
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures write a test-owned config.toml in a temp FUIGO_HOME"
)]
fn saved_over(before: &str, changes: &[fn(&mut Config)]) -> Option<Vec<String>> {
    if fuigo_test_support::env::rerun_in_own_process() {
        return None;
    }
    let home = tempfile::tempdir().unwrap();
    let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
    let path = home.path().join("config.toml");
    std::fs::write(&path, before).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut out = Vec::new();
    for change in changes {
        rt.block_on(update_config(*change)).unwrap();
        out.push(std::fs::read_to_string(&path).unwrap());
    }
    Some(out)
}

#[test]
#[serial_test::serial]
fn update_config_writes_only_changed_key() {
    let before = "[ui]\ncompact_mode = false\nmax_thoughts_width = 100\n";
    let Some(out) = saved_over(before, &[|c| c.ui.compact_mode = true]) else {
        return;
    };
    assert_eq!(
        out[0], "[ui]\ncompact_mode = true\nmax_thoughts_width = 100\n",
        "only the changed key is written; unchanged defaults stay off disk"
    );
}

#[test]
#[serial_test::serial]
fn clearing_a_setting_removes_its_key() {
    let before = "[cli]\nshow_tips = false\nfuture_cli_knob = 1\n\n[ui]\ncompact_mode = false\n";
    let Some(out) = saved_over(before, &[|c| c.cli.show_tips = None]) else {
        return;
    };
    assert_eq!(
        out[0], "[cli]\nfuture_cli_knob = 1\n\n[ui]\ncompact_mode = false\n",
        "a setting the save cleared loses its key; the section's unmodeled key stays"
    );
}

#[test]
#[serial_test::serial]
fn unknown_keys_and_comments_survive() {
    let before = "# my settings\n\
                  [ui]\n\
                  # why: small screen\n\
                  compact_mode = false   # off for now\n\
                  future_knob = \"x\"\n\
                  \n\
                  [some_future_section]\n\
                  keep = 1 # still here\n";
    let Some(out) = saved_over(before, &[|c| c.ui.compact_mode = true]) else {
        return;
    };
    assert_eq!(
        out[0],
        before.replace("compact_mode = false", "compact_mode = true"),
        "comments, ordering and unknown keys are left alone"
    );
}

#[test]
#[serial_test::serial]
fn deny_rules_round_trip_untouched_by_unrelated_save() {
    let before = "[permission]\n\
                  # reviewed by security\n\
                  deny = [\"Bash(rm -rf *)\", \"Write(/etc/**)\"] # never loosen\n\
                  \n\
                  [ui]\n\
                  compact_mode = false\n";
    let Some(out) = saved_over(
        before,
        &[|c| c.ui.compact_mode = true, |c| c.ui.compact_mode = false],
    ) else {
        return;
    };
    let deny_block = "[permission]\n\
                      # reviewed by security\n\
                      deny = [\"Bash(rm -rf *)\", \"Write(/etc/**)\"] # never loosen\n";
    assert!(
        out[0].starts_with(deny_block),
        "an unrelated save keeps [permission] deny byte for byte:\n{}",
        out[0]
    );
    assert_eq!(out[1], before, "toggling back restores the file exactly");
}

#[test]
#[serial_test::serial]
fn sandbox_profile_round_trips_untouched_by_unrelated_save() {
    let before = "[sandbox]\n\
                  profile = \"strict\" # pinned by IT\n\
                  \n\
                  [ui]\n\
                  compact_mode = false\n";
    let Some(out) = saved_over(
        before,
        &[|c| c.ui.compact_mode = true, |c| c.ui.compact_mode = false],
    ) else {
        return;
    };
    assert!(
        out[0].starts_with("[sandbox]\nprofile = \"strict\" # pinned by IT\n"),
        "an unrelated save keeps sandbox.profile byte for byte:\n{}",
        out[0]
    );
    assert_eq!(out[1], before, "toggling back restores the file exactly");
}

/// A file that only the loader's TOML 1.1 parser reads (a trailing comma in an
/// inline table) still saves, through the whole-section render it always had.
#[test]
#[serial_test::serial]
fn toml_1_1_only_file_still_saves() {
    let before = "[ui]\ncompact_mode = false\n\n[some_future_section]\nx = { a = 1, }\n";
    assert!(
        before.parse::<toml_edit::DocumentMut>().is_err(),
        "precondition: toml_edit rejects this 1.1-only file"
    );
    let Some(out) = saved_over(before, &[|c| c.ui.compact_mode = true]) else {
        return;
    };
    let saved: TomlValue = toml::from_str(&out[0]).unwrap();
    assert_eq!(saved["ui"]["compact_mode"].as_bool(), Some(true));
    assert_eq!(saved["some_future_section"]["x"]["a"].as_integer(), Some(1));
}

/// The edit path writes strings that need escaping, arrays, new nested
/// sections (no empty `[toolset]` header) and keys inside an inline table, and
/// what it writes loads back to the same settings.
#[test]
#[serial_test::serial]
fn edit_path_writes_escaped_values_new_sections_and_inline_tables() {
    let before = "ui = { compact_mode = false }\n";
    let tricky = "a \"q\" \\ b\nc\u{1}";
    let Some(out) = saved_over(
        before,
        &[|c| {
            c.ui.compact_mode = true;
            c.ui.theme = Some("a \"q\" \\ b\nc\u{1}".to_owned());
            c.skills.disabled = vec!["x\"y".to_owned(), "z\\w".to_owned()];
            c.ask_user_question.timeout_secs = Some(30);
        }],
    ) else {
        return;
    };
    assert!(
        out[0].starts_with("ui = { compact_mode = true") && !out[0].contains("[ui]"),
        "keys land inside the inline table:\n{}",
        out[0]
    );
    assert!(
        !out[0].lines().any(|l| l.trim() == "[toolset]"),
        "no empty [toolset] header:\n{}",
        out[0]
    );
    let loaded = load_config_from_toml(&fuigo_config::parse_user_config_layer(&out[0]).unwrap());
    assert!(loaded.ui.compact_mode);
    assert_eq!(loaded.ui.theme.as_deref(), Some(tricky));
    assert_eq!(loaded.skills.disabled, ["x\"y", "z\\w"]);
    assert_eq!(loaded.ask_user_question.timeout_secs, Some(30));
}

/// A user's explicit choice that equals the code default is still written when
/// a managed tier sets a different value, so it keeps winning over that tier.
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures write test-owned files in a temp FUIGO_HOME"
)]
#[test]
#[serial_test::serial]
fn default_equal_choice_is_written_over_a_managed_value() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
    std::fs::write(
        home.path().join("managed_config.toml"),
        "[ui]\ncompact_mode = true\n",
    )
    .unwrap();
    let path = home.path().join("config.toml");
    std::fs::write(&path, "[ui]\nfuture_knob = 1\n").unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(crate::util::config::set_compact_mode(false))
        .unwrap();
    let saved: TomlValue = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["ui"]["compact_mode"].as_bool(), Some(false));
}

/// Saving an unrelated setting writes no default for a key a managed tier sets, so the managed value stays in force.
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures write test-owned files in a temp FUIGO_HOME"
)]
#[test]
#[serial_test::serial]
fn an_unrelated_save_leaves_managed_ui_choices_alone() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
    std::fs::write(
        home.path().join("managed_config.toml"),
        "[ui]\ncompact_mode = true\nfork_secondary_model = \"corp-model\"\n",
    )
    .unwrap();
    let path = home.path().join("config.toml");
    std::fs::write(&path, "[ui]\nfuture_knob = 1\n").unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(crate::util::config::set_show_timestamps(true))
        .unwrap();
    let saved: TomlValue = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["ui"]["show_timestamps"].as_bool(), Some(true));
    assert!(saved["ui"].get("compact_mode").is_none(), "{saved}");
    assert!(saved["ui"].get("fork_secondary_model").is_none(), "{saved}");
}

/// The 1.1 fallback applies the diff: a cleared key goes, unknown keys and a
/// default `[skills]` / `[privacy]` / `[consent]` section with unknown keys
/// stay, and deny, permission rules and sandbox.profile survive.
#[test]
#[serial_test::serial]
fn toml_1_1_fallback_applies_the_diff() {
    let before = "[cli]\nshow_tips = false\nfuture_cli_knob = 1\n\n\
                  [skills]\nfuture_skill_knob = 2\n\n\
                  [privacy]\nfuture_privacy_knob = 3\n\n\
                  [consent]\nfuture_consent_knob = 4\n\n\
                  [permission]\ndeny = [\"Bash(rm -rf *)\"]\n\n\
                  [[permission.rules]]\ntool = \"Bash\"\n\n\
                  [sandbox]\nprofile = \"strict\"\n\n\
                  [some_future_section]\nx = { a = 1, }\n";
    assert!(before.parse::<toml_edit::DocumentMut>().is_err());
    let Some(out) = saved_over(before, &[|c| c.cli.show_tips = None]) else {
        return;
    };
    let saved: TomlValue = toml::from_str(&out[0]).unwrap();
    assert!(
        saved["cli"].get("show_tips").is_none(),
        "cleared key removed"
    );
    assert_eq!(saved["cli"]["future_cli_knob"].as_integer(), Some(1));
    assert_eq!(saved["skills"]["future_skill_knob"].as_integer(), Some(2));
    assert_eq!(
        saved["privacy"]["future_privacy_knob"].as_integer(),
        Some(3)
    );
    assert_eq!(
        saved["consent"]["future_consent_knob"].as_integer(),
        Some(4)
    );
    assert_eq!(
        saved["permission"]["deny"][0].as_str(),
        Some("Bash(rm -rf *)")
    );
    assert_eq!(
        saved["permission"]["rules"][0]["tool"].as_str(),
        Some("Bash")
    );
    assert_eq!(saved["sandbox"]["profile"].as_str(), Some("strict"));
    assert_eq!(saved["some_future_section"]["x"]["a"].as_integer(), Some(1));
}

#[allow(
    clippy::disallowed_methods,
    reason = "test-owned config in a temporary FUIGO_HOME"
)]
#[tokio::test]
async fn r340_restore_preserves_comments_and_order() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
    let path = home.path().join("config.toml");
    let before = "# preferences\n[ui]\nvim_mode = true\npermission_mode = \"auto\" # default\ncompact_mode = false\n";
    std::fs::write(&path, before).unwrap();
    restore_ui_permission_mode("auto", "ask").await.unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        before.replace("auto", "ask")
    );

    let fallback = "x = { a = 1, }\n[ui]\npermission_mode = 'auto'\n";
    std::fs::write(&path, fallback).unwrap();
    restore_ui_permission_mode("auto", "ask").await.unwrap();
    let saved = std::fs::read_to_string(path).unwrap();
    assert_eq!(
        parse_existing_config_toml(&saved).unwrap(),
        parse_existing_config_toml(&fallback.replace("auto", "ask")).unwrap()
    );
}
