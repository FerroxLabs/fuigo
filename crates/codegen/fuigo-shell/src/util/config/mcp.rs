use agent_client_protocol as acp;
use anyhow::Result;
use fuigo_agent::prompt::skills::SkillsConfig;
use fuigo_tools::types::compat::{CompatConfig, CompatConfigToml};
use indexmap::IndexMap;
use std::collections::HashMap;
use std::path::PathBuf;
use toml::Value as TomlValue;
use toml::map::Map as TomlMap;

use super::mcp_approvals::DefinitionOrigin;

pub use fuigo_mcp::oauth_config::{McpOAuthConfig, McpOAuthConfigMap};
// MCP server config value types moved to `fuigo-config-types`; the re-export keeps `crate::util::config::*` paths working
pub use fuigo_config_types::{
    KNOWN_MCP_SERVER_FIELDS, McpJsonOAuthBlock, McpPreferenceSource, McpPreferencesFile,
    McpServerConfig, McpServerConfigProblem, McpServerPreferences, McpServerProblemSeverity,
    McpServerTransportConfig, McpSetupConfig, McpSetupDerivedValue, McpSetupField,
    McpSetupFieldType, McpSetupOption, McpSetupResolution,
};
// Permission-policy value types likewise extracted; re-exported to keep paths stable.
pub use fuigo_config_types::{
    PatternMode, PermissionConfig, PermissionRule, RuleAction, ToolFilter,
};
// Relay-sync and MCP-config value types extracted; re-exported to keep paths stable
pub use fuigo_config_types::{McpConfig, RelaySyncConfig};

/// TUI/CLI settings. Composed from typed section configs defined in `agent::config`.
#[derive(Clone, Default)]
pub struct Config {
    pub cli: crate::agent::config::CliConfig,
    pub models: crate::agent::config::ModelsConfig,
    pub ui: crate::agent::config::UiConfig,
    pub harness: crate::agent::config::HarnessConfig,
    pub skills: SkillsConfig,
    /// `[compat]` vendor-compatibility config, round-tripped so the pager preserves per-vendor toggles when persisting other settings.
    pub compat: CompatConfigToml,
    /// Management API key from `[endpoints]`.
    pub management_api_key: Option<String>,
    /// Permission policy rules loaded from `[permission]` section in config.toml.
    pub permission: Option<PermissionConfig>,
    pub diagnostics: crate::agent::config::DiagnosticsConfig,
    /// `[session]` section, round-tripped through `merge_section` so pager setters can persist session fields (e.g. auto-compact threshold).
    pub session: crate::agent::config::SessionConfig,
    /// `[toolset.ask_user_question]` sub-table, the only `[toolset]` piece the settings modal writes.
    /// The rest of `[toolset]` never round-trips (it carries runtime-only structs whose defaults must not hit disk).
    pub ask_user_question: crate::tools::config::AskUserQuestionToolConfig,
    /// `[privacy]`: local banner ack (not auth-metadata).
    pub privacy: PrivacyConfig,
    pub consent: super::consent::ConsentConfig,
    /// `[telemetry]`: only the key the pager persists round-trips.
    pub telemetry: TelemetryPersistConfig,
    /// `[features]`: only the keys the pager persists round-trip.
    pub features: FeaturesPersistConfig,
}

/// Hand-written `Debug` (P70): credential values print as `<redacted>` (headers and query parameters by name only), so a `{:?}` of this type in a log, panic or error cannot disclose them.
/// The destructure is exhaustive, so a new field fails to compile here until its Debug output is decided.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            cli,
            models,
            ui,
            harness,
            skills,
            compat,
            management_api_key,
            permission,
            diagnostics,
            session,
            ask_user_question,
            privacy,
            consent,
            telemetry,
            features,
        } = self;
        f.debug_struct("Config")
            .field("cli", cli)
            .field("models", models)
            .field("ui", ui)
            .field("harness", harness)
            .field("skills", skills)
            .field("compat", compat)
            .field(
                "management_api_key",
                &management_api_key.as_ref().map(|_| "<redacted>"),
            )
            .field("permission", permission)
            .field("diagnostics", diagnostics)
            .field("session", session)
            .field("ask_user_question", ask_user_question)
            .field("privacy", privacy)
            .field("consent", consent)
            .field("telemetry", telemetry)
            .field("features", features)
            .finish()
    }
}

/// The `[telemetry]` slice the pager is allowed to write back.
/// Unmodeled keys under `[telemetry]` are preserved by the deep merge in `save_config_locked`.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct TelemetryPersistConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_upload: Option<bool>,
}

/// The `[features]` slice the pager is allowed to write back.
/// Unmodeled keys under `[features]` are preserved by the deep merge in `save_config_locked`.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct FeaturesPersistConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback_trace_card: Option<bool>,
    /// `[features] subagent_model_inheritance`: subagents run on the parent's model only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_model_inheritance: Option<bool>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct PrivacyConfig {
    /// Last banner dismiss (Accept/Customize), RFC 3339 UTC.
    /// When the remote `privacy_banner_reshow_days` is unset or 0, the banner never re-shows once this is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub privacy_banner_acked: Option<String>,
}

pub(crate) fn get_mcp_server_config(name: &str) -> Option<McpServerConfig> {
    let root: TomlValue = crate::config::load_effective_config().ok()?;
    let configs = parse_mcp_servers_from_toml(&root);
    configs.get(name).cloned()
}

/// Get MCP server config by name, checking project-scoped configs first.
/// Walks from cwd up to the git repo root checking `.fuigo/config.toml` at each level.
/// Project-scoped `.fuigo/config.toml` entries override global `~/.fuigo/config.toml`
/// entries entirely (no deep merge of individual fields).
/// Closer directories (cwd) take priority over further ones (repo root).
pub(crate) fn get_mcp_server_config_with_project(
    name: &str,
    cwd: &std::path::Path,
) -> Option<McpServerConfig> {
    // Check project-scoped configs from cwd (highest priority) to repo root
    let project_configs = crate::config::find_project_configs(cwd);
    for config_path in project_configs.iter().rev() {
        if let Ok(root) = fuigo_config::load_project_config_file(config_path) {
            let configs = parse_mcp_servers_from_toml(&root);
            if let Some(config) = configs.get(name) {
                return Some(config.clone());
            }
        }
    }

    // Fall back to global config
    get_mcp_server_config(name)
}

/// Scope tags for an MCP server definition.
/// The scope producers ([`mcp_server_scope`], [`load_mcp_server_configs_with_project`]) and the folder-trust gate share these tags.
/// The gate filters project-scoped names, so a retag can't silently desync it.
/// `MCP_SCOPE_PROJECT` is `pub(crate)` for the gate consumer in `folder_trust`; `MCP_SCOPE_USER` stays private (only used here).
pub(crate) const MCP_SCOPE_PROJECT: &str = "project";
const MCP_SCOPE_USER: &str = "user";

/// Scope an MCP server resolves at: project when any project-scoped `.fuigo/config.toml` defines it, otherwise user.
/// User scope covers the global config, `~/.claude.json`, `~/.cursor/mcp.json`, etc. See [`MCP_SCOPE_PROJECT`] / `MCP_SCOPE_USER`.
pub(crate) fn mcp_server_scope(name: &str, cwd: &std::path::Path) -> &'static str {
    for config_path in crate::config::find_project_configs(cwd) {
        if let Ok(root) = fuigo_config::load_project_config_file(&config_path)
            && parse_mcp_servers_from_toml(&root).contains_key(name)
        {
            return MCP_SCOPE_PROJECT;
        }
    }
    MCP_SCOPE_USER
}

/// Load MCP servers and their OAuth configurations from config.toml.
pub(crate) fn load_mcp_servers_with_oauth(
    cwd: &std::path::Path,
    compat: &CompatConfig,
) -> (Vec<acp::McpServer>, McpOAuthConfigMap) {
    // Read the same effective config that `load_mcp_servers` / `reload_mcp_servers_merged` start servers from
    // The server list and its parallel OAuth map then derive from one snapshot
    // A managed- or requirements-defined server therefore cannot start without its OAuth client settings
    // (The overlay is stripped of `mcp_servers`, so it never contributes a server here.)
    let global_config = crate::config::load_effective_config()
        .unwrap_or_else(|_| TomlValue::Table(toml::map::Map::new()));

    let mut servers_map: IndexMap<String, McpServerConfig> = IndexMap::new();
    for (name, config) in parse_mcp_servers_from_toml(&global_config) {
        servers_map.insert(name, config);
    }

    let project_configs = crate::config::find_project_configs(cwd);
    for config_path in &project_configs {
        if let Ok(root) = fuigo_config::load_project_config_file(config_path) {
            for (name, config) in parse_mcp_servers_from_toml(&root) {
                servers_map.insert(name, config);
            }
        }
    }
    // Also load from ~/.claude.json (lower priority than TOML)
    for (name, config) in load_claude_json_mcp_servers_as_configs(cwd, compat) {
        servers_map.entry(name).or_insert(config);
    }

    // Also load from ~/.cursor/mcp.json (lower priority than TOML and ~/.claude.json)
    for (name, config) in load_cursor_mcp_servers_as_configs(cwd, compat) {
        servers_map.entry(name).or_insert(config);
    }

    // Also load from .mcp.json files (lower priority than TOML, ~/.claude.json, and ~/.cursor)
    for (name, config) in load_mcp_json_servers_as_configs(cwd) {
        servers_map.entry(name).or_insert(config);
    }

    let mut oauth_configs = McpOAuthConfigMap::new();
    let mut acp_servers = Vec::new();

    let preferences = load_mcp_preferences().file();
    let sub = &crate::config::expand_env_vars_in_string;
    for (name, config) in servers_map {
        let mut config = match config.resolve_setup(preferences.servers.get(&name)) {
            McpSetupResolution::Resolved(config) => config,
            McpSetupResolution::Required(_) => continue,
            McpSetupResolution::Invalid(reason) => {
                tracing::warn!(server = %name, error = %reason, "MCP setup config is invalid");
                continue;
            }
        };
        config.expand_strings(sub);
        // P136: OAuth settings only for a definition that is itself started (enabled, set up). A disabled
        // one gives no evidence of where its secret may go, so a same-named server elsewhere must not find them.
        if let Some(acp_server) = config.to_acp_mcp_server(name.clone()) {
            if let Some(oauth) = config.oauth_config() {
                oauth_configs.insert(name, oauth);
            }
            acp_servers.push(acp_server);
        }
    }

    (acp_servers, oauth_configs)
}

/// Load MCP servers with project-scoped overrides from `.fuigo/config.toml`.
///
/// Merge strategy:
/// 1. Load MCP servers from global `~/.fuigo/config.toml`
/// 2. Walk from git repo root down to `cwd`, loading `.fuigo/config.toml` at each level (matching skills and AGENTS.md discovery)
/// 3. Each level's entries replace entries with the same name entirely (no deep merge; omitted fields fall back to defaults)
/// 4. Closer directories (cwd) take priority over further ones (repo root)
pub fn load_mcp_servers(cwd: &std::path::Path, compat: &CompatConfig) -> Vec<acp::McpServer> {
    let (global_config, user_layer) = effective_and_user_layer();
    reload_mcp_servers_merged(&global_config, &user_layer, cwd, compat)
}

/// The effective config and the user's own layer from one read (empty tables when it cannot be read).
fn effective_and_user_layer() -> (TomlValue, TomlValue) {
    super::load_effective_config_and_user_layer().unwrap_or_else(|_| {
        (
            TomlValue::Table(toml::map::Map::new()),
            TomlValue::Table(toml::map::Map::new()),
        )
    })
}

/// MC-03: where a global (effective) `[mcp_servers.<name>]` comes from. The user's key when the user's own layer has
/// a table for that name (a managed or campaign layer patching it does not make it uncovered); else the
/// campaign key when a campaign added it; else none (managed, system or requirements: admin-owned, uncovered).
fn global_toml_origin(
    name: &str,
    config: &McpServerConfig,
    user_names: &std::collections::HashSet<String>,
) -> Option<DefinitionOrigin> {
    if user_names.contains(name) {
        Some(DefinitionOrigin::user(
            user_config_path().display().to_string(),
        ))
    } else if config.campaign_source {
        Some(DefinitionOrigin::campaign())
    } else {
        None
    }
}

fn user_layer_mcp_names(user_layer: &TomlValue) -> std::collections::HashSet<String> {
    user_layer
        .get("mcp_servers")
        .and_then(TomlValue::as_table)
        .map(|t| t.keys().cloned().collect())
        .unwrap_or_default()
}

/// A project `.fuigo/config.toml` (`<dir>/.fuigo/config.toml`) as an origin: the directory that holds `.fuigo`.
fn project_toml_origin(config_path: &std::path::Path) -> DefinitionOrigin {
    let dir = config_path
        .parent()
        .and_then(std::path::Path::parent)
        .unwrap_or(config_path);
    DefinitionOrigin::project_dir(dir, config_path)
}

/// Every config.toml definition (user/effective, then project files nearest last) with its MC-03 origin.
fn toml_configs_with_origin(
    global_config: &TomlValue,
    user_layer: &TomlValue,
    cwd: &std::path::Path,
) -> IndexMap<String, (McpServerConfig, Option<DefinitionOrigin>)> {
    let user_names = user_layer_mcp_names(user_layer);
    let user_raw = raw_toml_config(&user_config_path());
    let mut servers: IndexMap<String, (McpServerConfig, Option<DefinitionOrigin>)> =
        parse_mcp_servers_from_toml(global_config)
            .into_iter()
            .map(|(name, config)| {
                let origin = global_toml_origin(&name, &config, &user_names).map(|mut origin| {
                    if origin.scope == "user" {
                        let raw = user_raw
                            .as_ref()
                            .and_then(|root| mcp_table(root, &name))
                            .and_then(|raw| raw_at_merged_layer(global_config, &name, raw));
                        origin.raw = raw_reproducing(&name, &config, raw.as_ref());
                        origin.local_share = config.share == Some(true)
                            && origin.raw.is_some()
                            && user_raw.as_ref().is_some_and(|raw| {
                                complete_share_table(&name, raw, user_layer, global_config)
                            });
                    }
                    origin
                });
                (name, (config, origin))
            })
            .collect();
    // find_project_configs is repo-root-first, so nearer files overwrite.
    for config_path in crate::config::find_project_configs(cwd) {
        if let Ok(root) = fuigo_config::load_project_config_file(&config_path) {
            let raw = raw_toml_mcp_definitions(&config_path);
            for (name, config) in parse_mcp_servers_from_toml(&root) {
                let mut origin = project_toml_origin(&config_path);
                origin.raw = raw_reproducing(&name, &config, raw.get(&name));
                servers.insert(name, (config, Some(origin)));
            }
        }
    }
    servers
}

fn raw_toml_config(path: &std::path::Path) -> Option<TomlValue> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str::<TomlValue>(&text).ok())
}

fn mcp_table<'a>(root: &'a TomlValue, name: &str) -> Option<&'a TomlValue> {
    root.get("mcp_servers")?.get(name)
}

/// Check whole TOML tables before the untagged stdio variant can discard fields from another transport.
fn complete_share_table(
    name: &str,
    raw: &TomlValue,
    user_layer: &TomlValue,
    effective: &TomlValue,
) -> bool {
    let Some(table) = mcp_table(raw, name).and_then(TomlValue::as_table) else {
        return false;
    };
    if table.get("share").and_then(TomlValue::as_bool) != Some(true)
        || table.get("command").and_then(TomlValue::as_str).is_none()
        || !table.iter().all(|(key, value)| {
            matches!(
                key.as_str(),
                "command"
                    | "args"
                    | "env"
                    | "enabled"
                    | "share"
                    | "lazy"
                    | "startup_timeout_sec"
                    | "tool_timeout_sec"
                    | "tool_timeouts"
                    | "expose_image_base64"
            ) || key == "type" && value.as_str() == Some("stdio")
        })
        || raw
            .get("version_overrides")
            .and_then(TomlValue::as_array)
            .is_some_and(|patches| patches.iter().any(|patch| mcp_table(patch, name).is_some()))
    {
        return false;
    }

    let mut expanded = TomlValue::Table(TomlMap::from_iter([(
        "mcp_servers".to_owned(),
        TomlValue::Table(TomlMap::from_iter([(
            name.to_owned(),
            TomlValue::Table(table.clone()),
        )])),
    )]));
    fuigo_config::expand_env_vars_in_toml(&mut expanded);
    let expanded = mcp_table(&expanded, name);
    expanded == mcp_table(user_layer, name) && expanded == mcp_table(effective, name)
}

/// `name`'s effective (merged, expanded) definition with the user's own fields put back as written (review Astra
/// confirm M3): a partial user table over a managed `command` does not parse on its own, but this does, so rotating a
/// `${VAR}` the user wrote is not a change. [`raw_reproducing`] still checks it expands to what launches.
fn raw_at_merged_layer(
    global_config: &TomlValue,
    name: &str,
    raw_user: &TomlValue,
) -> Option<McpServerConfig> {
    fn overlay(base: &mut TomlValue, top: &TomlValue) {
        match (base, top) {
            (TomlValue::Table(base), TomlValue::Table(top)) => {
                for (k, v) in top {
                    match base.get_mut(k) {
                        Some(slot) => overlay(slot, v),
                        None => {
                            base.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
            (base, top) => *base = top.clone(),
        }
    }
    let mut merged = global_config.get("mcp_servers")?.get(name)?.clone();
    overlay(&mut merged, raw_user);
    let mut servers = toml::map::Map::new();
    servers.insert(name.to_owned(), merged);
    let mut root = toml::map::Map::new();
    root.insert("mcp_servers".to_owned(), TomlValue::Table(servers));
    parse_mcp_servers_from_toml(&TomlValue::Table(root)).shift_remove(name)
}

/// The `[mcp_servers]` of the config file `path` as written: no `${VAR}` expansion (coordinator: token rotation).
fn raw_toml_mcp_definitions(path: &std::path::Path) -> IndexMap<String, McpServerConfig> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str::<TomlValue>(&text).ok())
        .map(|root| parse_mcp_servers_from_toml(&root))
        .unwrap_or_default()
}

/// `raw` (`name` as written in its file) when expanding it with the loader's own expander gives exactly `loaded`;
/// `None` otherwise (a managed patch, a version override, a refused key reference, or the file changed between the
/// reads), so a raw definition is only ever digested for the very definition that is launched.
fn raw_reproducing(
    name: &str,
    loaded: &McpServerConfig,
    raw: Option<&McpServerConfig>,
) -> Option<Box<McpServerConfig>> {
    let raw = raw?;
    let mut servers = toml::map::Map::new();
    servers.insert(name.to_owned(), TomlValue::try_from(raw).ok()?);
    let mut root = toml::map::Map::new();
    root.insert("mcp_servers".to_owned(), TomlValue::Table(servers));
    let mut root = TomlValue::Table(root);
    fuigo_config::expand_env_vars_in_toml(&mut root);
    let mut expanded = parse_mcp_servers_from_toml(&root).shift_remove(name)?;
    expanded.untrusted_source = loaded.untrusted_source;
    expanded.campaign_source = loaded.campaign_source;
    let same = serde_json::to_value(&expanded).ok()? == serde_json::to_value(loaded).ok()?;
    same.then(|| Box::new(raw.clone()))
}

/// Load MCP servers from config.toml only (global and project-scoped).
/// Skips the `~/.claude.json`, `~/.cursor/mcp.json`, and `.mcp.json` sources.
///
/// Used by [`crate::session::managed_mcp::merge_managed_mcp_servers_sourced`]; it handles those sources separately with `ConfigSource` tracking.
/// Using [`load_mcp_servers`] there would cause all entries to be tagged as `ConfigSource::ConfigToml`, hiding the true origin.
pub(crate) fn load_mcp_servers_toml_only(cwd: &std::path::Path) -> Vec<acp::McpServer> {
    let preferences = load_mcp_preferences().file();
    let sub = &crate::config::expand_env_vars_in_string;
    let (global_config, user_layer) = effective_and_user_layer();
    let configs = toml_configs_with_origin(&global_config, &user_layer, cwd);
    record_held_campaign_definitions(&configs, &preferences);
    configs
        .into_iter()
        .filter_map(|(name, (config, origin))| {
            materialize_mcp_config_stamped(
                &name,
                config,
                &preferences,
                sub,
                McpEnabledFilter::Respect,
                origin.as_ref(),
            )
        })
        .collect()
}

/// [`load_mcp_server_configs_with_project`] with each definition's MC-03 origin (for discovery that must stamp).
pub(crate) fn load_mcp_server_configs_with_origin(
    cwd: &std::path::Path,
) -> IndexMap<String, (McpServerConfig, Option<DefinitionOrigin>)> {
    let (global_config, user_layer) = effective_and_user_layer();
    toml_configs_with_origin(&global_config, &user_layer, cwd)
}

/// Whether materialization respects the config `enabled` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpEnabledFilter {
    /// Drop when `enabled = false` (live merge / load).
    Respect,
    /// Materialize even when `enabled = false` (list stubs / reenable probe).
    Ignore,
}

/// Resolve setup, expand strings, and convert to ACP. Test-only: with no origin the result is marked `managed`
/// (uncovered), so a product caller on a covered source must use [`materialize_mcp_config_stamped`].
#[cfg(test)]
pub(crate) fn materialize_mcp_config(
    name: &str,
    config: McpServerConfig,
    preferences: &McpPreferencesFile,
    sub: &dyn Fn(&str) -> String,
    enabled_filter: McpEnabledFilter,
) -> Option<acp::McpServer> {
    materialize_mcp_config_stamped(name, config, preferences, sub, enabled_filter, None)
}

/// [`materialize_mcp_config`], stamping the launch object with the MC-03 digest of the same definition (setup
/// resolved, before expansion) when `origin` is set.
pub(crate) fn materialize_mcp_config_stamped(
    name: &str,
    mut config: McpServerConfig,
    preferences: &McpPreferencesFile,
    sub: &dyn Fn(&str) -> String,
    enabled_filter: McpEnabledFilter,
    origin: Option<&DefinitionOrigin>,
) -> Option<acp::McpServer> {
    if matches!(enabled_filter, McpEnabledFilter::Ignore) {
        config.enabled = true;
    }
    let mut config = match config.resolve_setup(preferences.servers.get(name)) {
        McpSetupResolution::Resolved(config) => config,
        McpSetupResolution::Required(_) => return None,
        McpSetupResolution::Invalid(reason) => {
            tracing::warn!(server = %name, error = %reason, "MCP setup config is invalid");
            return None;
        }
    };
    // The digest source: the definition as written when the loader's expansion reproduces it (token rotation), else
    // this one; resolved by the same setup choice.
    let resolved = origin.map(|origin| {
        origin
            .raw
            .as_ref()
            .and_then(|raw| {
                let mut raw = (**raw).clone();
                raw.enabled = config.enabled;
                match raw.resolve_setup(preferences.servers.get(name)) {
                    McpSetupResolution::Resolved(raw) => Some(raw),
                    _ => None,
                }
            })
            .unwrap_or_else(|| config.clone())
    });
    config.expand_strings(sub);
    let mut server = config.to_acp_mcp_server(name)?;
    match (origin, resolved) {
        (Some(origin), Some(resolved)) => {
            super::mcp_approvals::stamp_from_config(&mut server, name, &resolved, &config, origin)
        }
        // No origin: a managed, system or requirements definition (admin-owned, uncovered).
        _ => super::mcp_approvals::mark_uncovered(&mut server, "managed"),
    }
    Some(server)
}

/// Merge MCP servers from a pre-parsed global config with project-scoped overrides.
///
/// Same merge strategy as [`load_mcp_servers_with_project`] but takes the global config pre-parsed instead of re-reading it from disk.
/// Project configs are still read from disk because the watcher signals paths, not content.
pub(crate) fn reload_mcp_servers_merged(
    global_config: &TomlValue,
    user_layer: &TomlValue,
    cwd: &std::path::Path,
    compat: &CompatConfig,
) -> Vec<acp::McpServer> {
    materialize_merged_mcp_configs(merged_mcp_server_configs(
        global_config,
        user_layer,
        cwd,
        compat,
    ))
    .into_iter()
    .map(|(server, _trusted)| server)
    .collect()
}

/// [`load_mcp_servers`], with each server's provenance (P136): `true` when its definition came from a source that may
/// name the saved API key (the user's own config, `~/.claude.json`, `~/.cursor/mcp.json`; not marked
/// `untrusted_source`). These are the definitions a client (the pager) forwards in `session/new` / `session/load`.
pub(crate) fn load_mcp_servers_with_provenance(
    cwd: &std::path::Path,
    compat: &CompatConfig,
) -> Vec<(acp::McpServer, bool)> {
    let (global_config, user_layer) = effective_and_user_layer();
    materialize_merged_mcp_configs(merged_mcp_server_configs(
        &global_config,
        &user_layer,
        cwd,
        compat,
    ))
}

/// Resolve setup, expand strings and convert each merged definition, with whether it is trusted (not marked
/// `untrusted_source`).
fn materialize_merged_mcp_configs(
    servers: IndexMap<String, (McpServerConfig, Option<DefinitionOrigin>)>,
) -> Vec<(acp::McpServer, bool)> {
    let preferences = load_mcp_preferences().file();
    let sub = &crate::config::expand_env_vars_in_string;
    servers
        .into_iter()
        .filter_map(|(name, (config, origin))| {
            let trusted = !config.untrusted_source;
            materialize_mcp_config_stamped(
                &name,
                config,
                &preferences,
                sub,
                McpEnabledFilter::Respect,
                origin.as_ref(),
            )
            .map(|server| (server, trusted))
        })
        .collect()
}

/// The definitions [`reload_mcp_servers_merged`] starts from, by name, in merge priority, each with its MC-03 origin.
fn merged_mcp_server_configs(
    global_config: &TomlValue,
    user_layer: &TomlValue,
    cwd: &std::path::Path,
    compat: &CompatConfig,
) -> IndexMap<String, (McpServerConfig, Option<DefinitionOrigin>)> {
    let mut servers = toml_configs_with_origin(global_config, user_layer, cwd);
    // Also load from ~/.claude.json (lower priority than TOML)
    let claude_servers = load_claude_json_mcp_servers_as_configs_with_origin(cwd, compat);
    tracing::info!(
        count = claude_servers.len(),
        "Loaded MCP servers from ~/.claude.json"
    );
    for (name, (config, origin)) in claude_servers {
        servers.entry(name).or_insert((config, Some(origin)));
    }

    // Also load from ~/.cursor/mcp.json (lower priority than TOML and ~/.claude.json)
    let cursor_servers = load_cursor_mcp_servers_as_configs_with_origin(cwd, compat);
    tracing::info!(
        count = cursor_servers.len(),
        "Loaded Cursor MCP servers from ~/.cursor/mcp.json"
    );
    for (name, (config, origin)) in cursor_servers {
        servers.entry(name).or_insert((config, Some(origin)));
    }

    // Also load from .mcp.json files (lower priority than TOML)
    let mcp_json_servers = load_mcp_json_servers_as_configs_with_origin(cwd);
    tracing::info!(
        count = mcp_json_servers.len(),
        "Loaded .mcp.json MCP servers"
    );
    for (name, (config, origin)) in mcp_json_servers {
        servers.entry(name).or_insert((config, Some(origin)));
    }
    servers
}

/// Load `.mcp.json` servers from repo root to `cwd` (closest wins on name conflict).
pub(crate) fn load_mcp_json_servers(cwd: &std::path::Path) -> Vec<acp::McpServer> {
    // Phase 2 cutoff: if the user has imported, skip reading .mcp.json.
    if crate::claude_import::is_claude_import_marked_with_log("load_mcp_json_servers") {
        return vec![];
    }

    let mcp_json_files = find_mcp_json_files(cwd);
    if mcp_json_files.is_empty() {
        return vec![];
    }

    // Project files: held to the repository (outside one, the session folder), pinned once for this load.
    let Some(project_root) = project_mcp_root(cwd) else {
        return vec![];
    };
    let mut result = Vec::new();
    let mut seen_names = std::collections::HashSet::new();

    // Reverse so cwd entries win on name conflict.
    for mcp_path in mcp_json_files.iter().rev() {
        let json_servers = load_mcp_json_file_stamped(
            mcp_path,
            Some(&project_root),
            Some(&mcp_json_origin(mcp_path)),
        );
        for server in json_servers {
            let name = match &server {
                acp::McpServer::Http(acp::McpServerHttp { name, .. })
                | acp::McpServer::Sse(acp::McpServerSse { name, .. })
                | acp::McpServer::Stdio(acp::McpServerStdio { name, .. }) => name.clone(),
                // TODO(acp-0.10): `McpServer` is #[non_exhaustive].
                _ => continue,
            };
            if seen_names.insert(name) {
                result.push(server);
            }
        }
    }

    result
}

/// Where each config.toml MCP server is defined, for `fuigo inspect` and `fuigo mcp doctor`: the `config.toml` that declares
/// it, which is a project `.fuigo/config.toml` when one does (the nearest wins, as in the merge), else the user's own.
pub(crate) fn toml_mcp_server_origins(
    cwd: &std::path::Path,
) -> HashMap<String, fuigo_tools::types::config_source::ConfigSource> {
    use fuigo_tools::types::config_source::ConfigSource;
    let mut origins = HashMap::new();
    let global_config = crate::config::load_effective_config()
        .unwrap_or_else(|_| TomlValue::Table(toml::map::Map::new()));
    let user_config = fuigo_tools::util::fuigo_home::fuigo_home().join("config.toml");
    for name in parse_mcp_servers_from_toml(&global_config).into_keys() {
        origins.insert(
            name,
            ConfigSource::ConfigToml {
                path: user_config.clone(),
            },
        );
    }
    // `find_project_configs` is repo-root-first, so a nearer file overwrites.
    for config_path in crate::config::find_project_configs(cwd) {
        if let Ok(root) = fuigo_config::load_project_config_file(&config_path) {
            for name in parse_mcp_servers_from_toml(&root).into_keys() {
                origins.insert(
                    name,
                    ConfigSource::ConfigToml {
                        path: config_path.clone(),
                    },
                );
            }
        }
    }
    origins
}

/// The `.mcp.json` file each server comes from, from the repository root down to `cwd` (the closest file wins a name).
pub(crate) fn mcp_json_server_origins(cwd: &std::path::Path) -> HashMap<String, PathBuf> {
    let mut origins = HashMap::new();
    let Some(project_root) = project_mcp_root(cwd) else {
        return origins;
    };
    // Same order as `load_mcp_json_servers`: closest first, first seen wins; held to the repository the same way.
    for path in find_mcp_json_files(cwd).iter().rev() {
        for server in load_mcp_json_file(path, Some(&project_root)) {
            let name = match &server {
                acp::McpServer::Http(acp::McpServerHttp { name, .. })
                | acp::McpServer::Sse(acp::McpServerSse { name, .. })
                | acp::McpServer::Stdio(acp::McpServerStdio { name, .. }) => name.clone(),
                _ => continue,
            };
            origins.entry(name).or_insert_with(|| path.clone());
        }
    }
    origins
}

/// All server names from config.toml (including `enabled = false`).
pub(crate) fn all_toml_mcp_server_names(
    cwd: &std::path::Path,
) -> std::collections::HashSet<String> {
    load_all_mcp_configs(cwd).keys().cloned().collect()
}

pub(crate) fn mcp_preferences_path() -> PathBuf {
    fuigo_config::fuigo_home().join("mcp_preferences.json")
}

/// Corrupt files are readable as empty for resolution but must not be overwritten (would clobber other servers).
#[derive(Debug, Clone)]
pub(crate) enum McpPreferencesLoad {
    Ok(McpPreferencesFile),
    Missing,
    Corrupt,
}

impl McpPreferencesLoad {
    pub(crate) fn file(&self) -> McpPreferencesFile {
        match self {
            Self::Ok(f) => f.clone(),
            Self::Missing | Self::Corrupt => McpPreferencesFile::default(),
        }
    }

    pub(crate) fn is_writable(&self) -> bool {
        !matches!(self, Self::Corrupt)
    }
}

pub(crate) fn load_mcp_preferences() -> McpPreferencesLoad {
    load_mcp_preferences_from(&mcp_preferences_path())
}

pub(crate) fn load_mcp_preferences_from(path: &std::path::Path) -> McpPreferencesLoad {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return McpPreferencesLoad::Missing,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "failed to read MCP preferences");
            return McpPreferencesLoad::Corrupt;
        }
    };
    match serde_json::from_str(&content) {
        Ok(file) => McpPreferencesLoad::Ok(file),
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "failed to parse MCP preferences");
            McpPreferencesLoad::Corrupt
        }
    }
}

/// Read-modify-write `~/.fuigo/mcp_preferences.json`: `f` edits the file as
/// it is on disk NOW (under the file's lock), so a concurrent change to
/// another server's entry -- by another task or another Fuigo -- is kept.
/// Returns what `f` returned. `f` may run more than once.
pub(crate) async fn update_mcp_preferences<T: Send + 'static>(
    f: impl FnMut(&mut McpPreferencesFile) -> T + Send + 'static,
) -> Result<T> {
    update_mcp_preferences_at(&mcp_preferences_path(), f).await
}

#[cfg(test)]
pub(crate) async fn save_mcp_preferences_to(
    path: &std::path::Path,
    prefs: &McpPreferencesFile,
) -> Result<()> {
    let prefs = prefs.clone();
    update_mcp_preferences_at(path, move |current| *current = prefs.clone()).await
}

/// [`update_mcp_preferences`] at an explicit path. An unreadable or
/// unparseable file is refused, never replaced; a missing one starts empty.
/// The file is written `0600` (it may hold setup values), through the shared
/// helper: process-local and cross-process locks, temp synced outside the
/// file lock, rename only over the version `f` saw, temp removed on failure.
#[allow(
    clippy::disallowed_methods,
    reason = "1.0.47 S2 by-path atomic write: an MCP config file, outside the at-rest roots (sessions/, logs/)"
)]
pub(crate) async fn update_mcp_preferences_at<T: Send + 'static>(
    path: &std::path::Path,
    mut f: impl FnMut(&mut McpPreferencesFile) -> T + Send + 'static,
) -> Result<T> {
    use fuigo_config::fs_atomic::Edit;
    let shown = path.to_path_buf();
    super::persist::edit_config_file_with(
        path,
        |path, bytes| fuigo_config::fs_atomic::stage_atomically(path, bytes, Some(0o600)),
        move |current| {
            let refuse = || {
                anyhow::anyhow!(
                    "refusing to overwrite unreadable MCP preferences at {}",
                    shown.display()
                )
            };
            let mut prefs = match super::persist::current_str(current) {
                Ok(None) => McpPreferencesFile::default(),
                Ok(Some(content)) => serde_json::from_str(content).map_err(|_| refuse())?,
                Err(_) => return Err(refuse()),
            };
            let value = f(&mut prefs);
            Ok(Edit::Replace {
                contents: serde_json::to_string_pretty(&prefs)?.into_bytes(),
                value,
            })
        },
    )
    .await
}

/// Restore a single server key after a failed setup (best-effort).
pub(crate) async fn restore_mcp_preference_server(
    server_name: &str,
    previous: Option<McpServerPreferences>,
) -> Result<()> {
    if !load_mcp_preferences().is_writable() {
        return Ok(());
    }
    let server_name = server_name.to_owned();
    update_mcp_preferences(move |prefs| match previous.clone() {
        Some(entry) => {
            prefs.servers.insert(server_name.clone(), entry);
        }
        None => {
            prefs.servers.remove(&server_name);
        }
    })
    .await
}

/// Unresolved MCP config that declares a `setup` schema, collected for the `/mcps` list and auth.
#[derive(Debug, Clone)]
pub struct McpSetupServerEntry {
    pub name: String,
    pub config: McpServerConfig,
    pub source: McpPreferenceSource,
}

/// Collect MCP configs that declare a `setup` schema from config and plugins.
/// Used to show setup-required rows and drive `fuigo/mcp/setup`.
///
/// User/project **TOML** includes `enabled = false` so Space-disabled setup servers stay visible.
/// (`handle_list` derives `session.enabled` from `disabled_mcp_servers`.)
/// Other sources still skip native `enabled = false` because Space cannot unstick those flags.
pub(crate) fn collect_mcp_setup_configs(
    cwd: &std::path::Path,
    plugin_registry: Option<&fuigo_agent::plugins::PluginRegistry>,
    compat: &CompatConfig,
) -> IndexMap<String, McpSetupServerEntry> {
    let mut result = IndexMap::new();
    for (name, (config, scope)) in load_mcp_server_configs_with_project(cwd) {
        if config.setup.is_none() {
            continue;
        }
        result.insert(
            name.clone(),
            McpSetupServerEntry {
                name,
                config,
                source: McpPreferenceSource {
                    kind: "config".to_string(),
                    plugin: None,
                    scope: Some(scope.to_string()),
                },
            },
        );
    }
    if !crate::claude_import::is_claude_import_marked_with_log("collect_mcp_setup_configs") {
        for (name, config) in load_claude_json_mcp_servers_as_configs(cwd, compat) {
            if !config.enabled || config.setup.is_none() {
                continue;
            }
            result.entry(name.clone()).or_insert(McpSetupServerEntry {
                name,
                config,
                source: McpPreferenceSource {
                    kind: "config".to_string(),
                    plugin: None,
                    scope: Some(MCP_SCOPE_USER.to_string()),
                },
            });
        }
        for (name, config) in load_cursor_mcp_servers_as_configs(cwd, compat) {
            if !config.enabled || config.setup.is_none() {
                continue;
            }
            result.entry(name.clone()).or_insert(McpSetupServerEntry {
                name,
                config,
                source: McpPreferenceSource {
                    kind: "config".to_string(),
                    plugin: None,
                    scope: Some(MCP_SCOPE_USER.to_string()),
                },
            });
        }
        for (name, config) in load_mcp_json_servers_as_configs(cwd) {
            if !config.enabled || config.setup.is_none() {
                continue;
            }
            result.entry(name.clone()).or_insert(McpSetupServerEntry {
                name,
                config,
                source: McpPreferenceSource {
                    kind: "config".to_string(),
                    plugin: None,
                    scope: Some(MCP_SCOPE_PROJECT.to_string()),
                },
            });
        }
    }
    if let Some(registry) = plugin_registry {
        let toml_claimed_names = all_toml_mcp_server_names(cwd);
        for plugin in registry.active_plugins() {
            // File first, then inline; first-wins matches runtime plugin load.
            let mut plugin_configs = IndexMap::new();
            if let Some(ref mcp_path) = plugin.mcp_config_path
                && let Some(config) = read_mcp_json_contained(mcp_path, &plugin.pinned_root())
            {
                for (name, server) in config.mcp_servers {
                    plugin_configs.entry(name).or_insert(server);
                }
            }
            if let Some(ref inline_value) = plugin.inline_mcp_servers {
                let normalized =
                    fuigo_agent::plugins::manifest::normalize_inline_mcp_servers(inline_value);
                for (name, server) in mcp_config_from_json_value(&normalized).mcp_servers {
                    plugin_configs.entry(name).or_insert(server);
                }
            }
            for (name, config) in plugin_configs {
                // Native plugin `enabled: false` is not unstuck by Space; skip.
                // Personal disable uses `disabled_mcp_servers` and leaves this true.
                if toml_claimed_names.contains(&name) || !config.enabled || config.setup.is_none() {
                    continue;
                }
                result.entry(name.clone()).or_insert(McpSetupServerEntry {
                    name,
                    config,
                    source: McpPreferenceSource {
                        kind: "plugin".to_string(),
                        plugin: Some(plugin.name.clone()),
                        scope: None,
                    },
                });
            }
        }
    }
    result
}

pub const MANAGED_GATEWAY_DISABLED_CONNECTORS_KEY: &str = "__managed_gateway_connectors";

/// The current table in `current` (the bytes of `path` an edit was handed),
/// for a writer that will replace the whole file.
///
/// Only a missing file is empty. An unreadable or unparseable file is an error:
/// treating it as empty (as these writers once did) rewrote the user's whole
/// config down to the one entry being saved.
fn config_for_rewrite(
    path: &std::path::Path,
    current: fuigo_config::fs_atomic::Current<'_>,
) -> Result<TomlValue> {
    let original = match super::persist::current_str(current) {
        Ok(s) => s.unwrap_or_default(),
        Err(e) => {
            return Err(anyhow::anyhow!(
                "refusing to overwrite {}: it could not be read ({e})",
                path.display()
            ));
        }
    };
    super::persist::parse_existing_config_toml(original).map_err(|parse_err| {
        anyhow::anyhow!(
            "refusing to overwrite unparseable {}: {parse_err}; fix the syntax before retrying",
            path.display()
        )
    })
}

/// Replace the file with `root`, serialized.
fn replace_with(root: &TomlValue) -> Result<fuigo_config::fs_atomic::Edit<()>> {
    Ok(fuigo_config::fs_atomic::Edit::Replace {
        contents: toml::to_string_pretty(root)?.into_bytes(),
        value: (),
    })
}

/// Persist `disabled_tools` for a server under `[disabled_mcp_tools]` in config.toml.
///
/// Uses a dedicated top-level section (not `[mcp_servers]`) to avoid creating incomplete server entries that fail to deserialize for managed servers.
pub(crate) async fn save_mcp_disabled_tools(
    server_name: &str,
    disabled_tools: &[String],
) -> Result<()> {
    let path = config_path();
    let shown = path.clone();
    let server_name = server_name.to_owned();
    let disabled_tools = disabled_tools.to_vec();
    super::persist::edit_config_file(&path, move |current| {
        let mut root = config_for_rewrite(&shown, current)?;
        let table = root
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("config root is not a table"))?;

        let section = table
            .entry("disabled_mcp_tools")
            .or_insert_with(|| TomlValue::Table(TomlMap::new()))
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("disabled_mcp_tools is not a table"))?;

        if disabled_tools.is_empty() {
            section.remove(&server_name);
            if section.is_empty() {
                table.remove("disabled_mcp_tools");
            }
        } else {
            let arr = disabled_tools
                .iter()
                .map(|s| TomlValue::String(s.clone()))
                .collect();
            section.insert(server_name.clone(), TomlValue::Array(arr));
        }
        replace_with(&root)
    })
    .await
}

/// Like [`save_mcp_server_enabled`], with explicit cwd for project config walks.
///
/// On enable, if the project unstick fails after a successful user-tier write, this rolls back whatever was already written and returns the error.
/// Callers then do not invent a personal disable that was never part of the prior state.
pub async fn save_mcp_server_enabled_in(
    server_name: &str,
    enabled: bool,
    cwd: &std::path::Path,
    approval: CampaignApproval,
) -> Result<Vec<PathBuf>> {
    let mut modified = Vec::new();

    // Review C7-02: turning a campaign-added stdio server on is the user's approval of the command they were SHOWN
    // (`Set`); this function never derives it from what is on disk now (a later read may see an edit made
    // meanwhile). Turning a server off withdraws it (`Clear`); a delayed re-save keeps it (`Keep`).
    // MC-03 (Grok High): the `mcpdef.v1` digest of the definition the user was shown (from the same read as the v3
    // fingerprint, which omits env) is approved BEFORE the enable is written: a campaign server dropped before the gate
    // has no held entry, and without its digest a later env-only edit would be a silent first sight. A failed approval
    // writes nothing.
    if let CampaignApproval::Set(_, digest) = &approval {
        let key = super::mcp_approvals::DefinitionOrigin::campaign().key(server_name);
        let digest = digest.clone();
        tokio::task::spawn_blocking(move || {
            super::mcp_approvals::approve_mcp_definition(&key, &digest)
        })
        .await??;
    }
    let user_path = config_path();
    let name = server_name.to_owned();
    let for_session = approval.clone();
    if !enabled {
        session_enabled().remove(server_name);
    }
    if matches!(for_session, CampaignApproval::Clear) {
        session_campaign_approvals().remove(server_name);
    }
    match write_toml_table_if_changed(&user_path, move |table| {
        apply_mcp_server_enabled(table, &name, enabled);
        match &approval {
            CampaignApproval::Keep => {}
            CampaignApproval::Set(fingerprint, _) => {
                set_campaign_mcp_approval(table, &name, Some(fingerprint.clone()))
            }
            CampaignApproval::Clear => set_campaign_mcp_approval(table, &name, None),
        }
    })
    .await
    {
        Ok(true) => modified.push(user_path),
        Ok(false) => {}
        // In a confined session a write denial on config.toml keeps the enable for this process
        Err(error) if enabled && sandbox_denied_write(&error) => {
            tracing::warn!(server = server_name, %error, "MCP enable not saved (sandbox); kept for this session");
            session_enabled().insert(server_name.to_owned());
            if let CampaignApproval::Set(fingerprint, _) = for_session {
                session_campaign_approvals().insert(server_name.to_owned(), fingerprint);
            }
            // to the caller's notice scope: the session's notice UI or the CLI's stderr
            fuigo_config::mcp_bearer_file::record_note(format!(
                "MCP server `{}`: {}",
                fuigo_config::config_override::tidy_note_text(server_name, 64),
                super::mcp_approvals::SESSION_ONLY_APPROVAL
            ));
        }
        Err(error) => return Err(error),
    }

    // Enable-only: unstick the nearest (winning) project def with `enabled = false` via toml_edit (preserves comments/layout)
    // Disable is personal (user `disabled_mcp_servers`) and must not dirty shared files
    if enabled && let Some(path) = nearest_project_mcp_definition(cwd, server_name) {
        match clear_sticky_project_disabled_at(&path, server_name).await {
            Ok(true) => modified.push(path),
            Ok(false) => {}
            Err(e) => {
                if let Err(re) =
                    restore_mcp_server_enabled_after_enable(server_name, &modified).await
                {
                    tracing::warn!(
                        server = server_name,
                        error = %re,
                        "failed to roll back partial enable after project unstick error"
                    );
                }
                return Err(e);
            }
        }
    }

    Ok(modified)
}

/// [`save_mcp_server_enabled_in`] for the CLI: with no session to show a notice in, its notes (a
/// sandbox-denied save's "approved for this session; not saved") go to stderr.
pub async fn save_mcp_server_enabled_cli(
    server_name: &str,
    enabled: bool,
    cwd: &std::path::Path,
    approval: CampaignApproval,
) -> Result<Vec<PathBuf>> {
    let scope = fuigo_config::key_naming::NoticeScope::new();
    let saved = scope
        .scoped(save_mcp_server_enabled_in(
            server_name,
            enabled,
            cwd,
            approval,
        ))
        .await;
    for note in scope.notes() {
        fuigo_tty_utils::cli_eprintln!("warning: {}", fuigo_tty_utils::untrusted(note));
    }
    saved
}

type SessionMap<T> = std::sync::MutexGuard<'static, T>;

/// Servers enabled for this process only, because the sandbox denied saving the enable.
fn session_enabled() -> SessionMap<std::collections::BTreeSet<String>> {
    static SET: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    SET.lock().unwrap_or_else(|e| e.into_inner())
}

/// Campaign fingerprints approved for this process only, for the same reason.
fn session_campaign_approvals() -> SessionMap<std::collections::BTreeMap<String, String>> {
    static MAP: std::sync::Mutex<std::collections::BTreeMap<String, String>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    MAP.lock().unwrap_or_else(|e| e.into_inner())
}

/// A write refused by the kernel sandbox: only in a confined session, and only a permission, read-only or mount-busy error (bwrap's read-only bind refuses the rename with EBUSY).
pub(super) fn sandbox_denied_write(error: &anyhow::Error) -> bool {
    fuigo_sandbox::requested_confinement_profile().is_some() && denied_write(error)
}

/// Judged on the first io error's kind (EACCES and EPERM are `PermissionDenied`); the OS text
/// only when the chain carries no io error.
fn denied_write(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind;
    match error
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
    {
        Some(io) => matches!(
            io.kind(),
            ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem | ErrorKind::ResourceBusy
        ),
        None => denial_text(&format!("{error:#}")),
    }
}

/// The OS texts of a sandbox refusal: Linux (bwrap) gives the first three; macOS Seatbelt refuses with EPERM.
fn denial_text(text: &str) -> bool {
    [
        "Permission denied",
        "Read-only file system",
        "Device or resource busy",
        "Operation not permitted",
    ]
    .iter()
    .any(|denied| text.contains(denied))
}

/// What turning a server on or off does to its campaign approval (review C7-02).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CampaignApproval {
    /// Leave a stored approval as it is.
    Keep,
    /// Record this [`campaign_stdio_fingerprint`]: the one of the command the user was shown. The second field is the
    /// `mcpdef.v1` digest of that same definition, approved for the MC-03 gate too.
    Set(String, String),
    /// Withdraw a stored approval.
    Clear,
}

/// What enabling `server_name` approves, from ONE read of its definition: the campaign approval to record (`Set` of
/// the fingerprint of the command named in the notice, or `Clear` for a server that needs none) and the notice that
/// names that command (`None` when nothing new is approved).
pub fn campaign_approval_shown(
    server_name: &str,
    cwd: &std::path::Path,
) -> (CampaignApproval, Option<String>) {
    let preferences = load_mcp_preferences().file();
    let Some(config) = load_all_mcp_configs(cwd).shift_remove(server_name) else {
        return (CampaignApproval::Clear, None);
    };
    let resolved = setup_resolved_for_approval(server_name, &config, &preferences);
    let Some(fingerprint) = campaign_stdio_fingerprint(&resolved) else {
        return (CampaignApproval::Clear, None);
    };
    let already = user_campaign_mcp_approvals()
        .get(server_name)
        .and_then(TomlValue::as_str)
        == Some(fingerprint.as_str());
    let notice = (!already)
        .then(|| campaign_approval_text(server_name, &resolved))
        .flatten();
    let digest = super::mcp_approvals::mcpdef_v1_config(&resolved);
    (CampaignApproval::Set(fingerprint, digest), notice)
}

/// MC-03: a campaign-added stdio server the user has not approved is dropped before the launch gate (the
/// C7-02 hold), so the gate never sees it. Record its definition as first seen (only where its key is missing), so an
/// approval later recorded for a DIFFERENT command cannot make that command a silent first sight.
fn record_held_campaign_definitions(
    configs: &IndexMap<String, (McpServerConfig, Option<DefinitionOrigin>)>,
    preferences: &McpPreferencesFile,
) {
    if !configs.values().any(|(c, _)| c.campaign_source) {
        return;
    }
    let approvals = user_campaign_mcp_approvals();
    let store = super::mcp_approvals::store_path();
    for (name, (config, origin)) in configs {
        let Some(origin) = origin else { continue };
        if !config.campaign_source
            || !config.enabled
            || campaign_server_approved(name, config, &approvals, preferences)
        {
            continue;
        }
        let McpSetupResolution::Resolved(resolved) =
            config.resolve_setup(preferences.servers.get(name))
        else {
            continue;
        };
        let digest = super::mcp_approvals::mcpdef_v1_config(&resolved);
        // A failure is visible. Enabling approves the shown digest itself (`save_mcp_server_enabled_in`), so a
        // missed record cannot make a later command a silent first sight through the enable path.
        match super::mcp_approvals::record_first_seen_at(&store, &origin.key(name), &digest) {
            Ok(super::mcp_approvals::FirstSeen::Unavailable(e)) => {
                tracing::warn!(server = %name, error = %e, "could not record a held campaign MCP definition")
            }
            Err(e) => {
                tracing::warn!(server = %name, error = %e, "could not record a held campaign MCP definition")
            }
            Ok(_) => {}
        }
    }
}

/// User config only, no project unstick.
///
/// Use after delete (or similar) when the toggle path dirtied `disabled_mcp_servers` but shared project configs must stay untouched.
pub(crate) async fn save_user_mcp_server_enabled(server_name: &str, enabled: bool) -> Result<()> {
    let name = server_name.to_owned();
    if !enabled {
        session_enabled().remove(server_name);
        session_campaign_approvals().remove(server_name);
    }
    write_toml_table_if_changed(&config_path(), move |table| {
        apply_mcp_server_enabled(table, &name, enabled);
        if !enabled {
            set_campaign_mcp_approval(table, &name, None);
        }
    })
    .await
    .map(|_| ())
}

/// Undo a prior [`save_mcp_server_enabled_in`]`(…, true, …)` using the paths that call returned.
/// Restores only the tiers that were written.
///
/// Restores an **equivalent** disabled state, not necessarily the original encoding.
/// User-tier restore always goes through [`save_user_mcp_server_enabled`]`(…, false)` (personal `disabled_mcp_servers`).
/// Project-tier restore re-sticks `enabled = false` via toml_edit.
/// A server disabled only via a sticky project field may therefore pick up a personal list entry if the user tier was also written during enable.
pub(crate) async fn restore_mcp_server_enabled_after_enable(
    server_name: &str,
    modified_paths: &[PathBuf],
) -> Result<()> {
    let user_path = config_path();
    for path in modified_paths {
        if path == user_path.as_path() {
            save_user_mcp_server_enabled(server_name, false).await?;
        } else {
            set_sticky_project_disabled_at(path, server_name).await?;
        }
    }
    Ok(())
}

/// Nearest project config defining `server_name` (`find_project_configs` lists cwd last, so iterate in reverse; nearest wins).
fn nearest_project_mcp_definition(cwd: &std::path::Path, server_name: &str) -> Option<PathBuf> {
    crate::config::find_project_configs(cwd)
        .into_iter()
        .rev()
        .find(|path| project_mcp_server_defined_at(path, server_name))
}

/// Apply `f`, write only if the serialized table changed. Returns whether written.
///
/// Aligns with [`super::persist::save_config`] safety: refuse unparseable files (no wipe-to-empty).
/// The read-modify-write goes through [`super::persist::edit_config_file`]: the
/// process-local lock, the cross-process lock every writer of `path` takes
/// (`config.toml.lock` beside the user config; for a project file, one under
/// `~/.fuigo/locks/`, so nothing is dropped into the repository), and the shared
/// atomic commit (mode kept, temp removed on failure). `f` may run more than
/// once (the file changed under it), so it must only edit the table.
async fn write_toml_table_if_changed(
    path: &std::path::Path,
    mut f: impl FnMut(&mut TomlMap<String, TomlValue>) + Send + 'static,
) -> Result<bool> {
    use fuigo_config::fs_atomic::Edit;
    let is_user = path == config_path().as_path();
    let shown = path.to_path_buf();
    super::persist::edit_config_file(path, move |current| {
        let original = match current {
            Ok(None) if is_user => String::new(),
            Ok(None) => return Ok(Edit::Keep(false)),
            other => match super::persist::current_str(other) {
                Ok(s) => s.unwrap_or_default().to_owned(),
                Err(e) => {
                    return Err(anyhow::anyhow!("failed to read {}: {e}", shown.display()));
                }
            },
        };
        let mut root = match super::persist::parse_existing_config_toml(&original) {
            Ok(v) => v,
            Err(parse_err) => {
                return Err(anyhow::anyhow!(
                    "refusing to overwrite unparseable {}: {}; fix the syntax before retrying",
                    shown.display(),
                    parse_err
                ));
            }
        };
        let before = toml::to_string_pretty(&root)?;
        let table = root
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("config root is not a table"))?;
        f(table);
        let toml_str = toml::to_string_pretty(&root)?;
        if before == toml_str {
            return Ok(Edit::Keep(false));
        }
        Ok(Edit::Replace {
            contents: toml_str.into_bytes(),
            value: true,
        })
    })
    .await
}

/// Flip sticky project `enabled = from` to `!from` on `server_name` with
/// toml_edit (comments kept), through [`super::persist::edit_config_file`].
/// Returns whether the file was written.
async fn flip_sticky_project_enabled_at(
    path: &std::path::Path,
    server_name: &str,
    from: bool,
) -> Result<bool> {
    use fuigo_config::fs_atomic::Edit;
    let shown = path.to_path_buf();
    let server_name = server_name.to_owned();
    super::persist::edit_config_file(path, move |current| {
        let original = match current {
            Ok(None) => return Ok(Edit::Keep(false)),
            other => match super::persist::current_str(other) {
                Ok(s) => s.unwrap_or_default(),
                Err(e) => {
                    return Err(anyhow::anyhow!("failed to read {}: {e}", shown.display()));
                }
            },
        };
        let mut doc: toml_edit::DocumentMut = original.parse().map_err(|e| {
            anyhow::anyhow!("refusing to rewrite unparseable {}: {e}", shown.display())
        })?;

        let Some(servers) = doc
            .get_mut("mcp_servers")
            .and_then(|item| item.as_table_like_mut())
        else {
            return Ok(Edit::Keep(false));
        };
        let Some(entry) = servers.get_mut(&server_name) else {
            return Ok(Edit::Keep(false));
        };
        let Some(server_table) = entry.as_table_like_mut() else {
            return Ok(Edit::Keep(false));
        };
        if server_table.get("enabled").and_then(|v| v.as_bool()) != Some(from) {
            return Ok(Edit::Keep(false));
        }
        server_table.insert("enabled", toml_edit::value(!from));

        let updated = doc.to_string();
        if updated == original {
            return Ok(Edit::Keep(false));
        }
        Ok(Edit::Replace {
            contents: updated.into_bytes(),
            value: true,
        })
    })
    .await
}

/// Flip sticky project `enabled = false` to true with toml_edit (comments kept).
pub(crate) async fn clear_sticky_project_disabled_at(
    path: &std::path::Path,
    server_name: &str,
) -> Result<bool> {
    flip_sticky_project_enabled_at(path, server_name, false).await
}

/// Flip sticky project `enabled = true` to false with toml_edit (comments kept).
/// Inverse of [`clear_sticky_project_disabled_at`].
async fn set_sticky_project_disabled_at(path: &std::path::Path, server_name: &str) -> Result<bool> {
    flip_sticky_project_enabled_at(path, server_name, true).await
}

/// Update user `disabled_mcp_servers` and, if present, per-server `enabled`.
fn apply_mcp_server_enabled(
    table: &mut TomlMap<String, TomlValue>,
    server_name: &str,
    enabled: bool,
) {
    let mut disabled_list: Vec<String> = table
        .get("disabled_mcp_servers")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    if enabled {
        disabled_list.retain(|n| n != server_name);
    } else if !disabled_list.contains(&server_name.to_string()) {
        disabled_list.push(server_name.to_string());
    }

    if disabled_list.is_empty() {
        table.remove("disabled_mcp_servers");
    } else {
        let arr = disabled_list
            .iter()
            .map(|s| TomlValue::String(s.clone()))
            .collect();
        table.insert("disabled_mcp_servers".to_string(), TomlValue::Array(arr));
    }

    set_mcp_server_enabled_field(table, server_name, enabled);
}

fn set_mcp_server_enabled_field(
    table: &mut TomlMap<String, TomlValue>,
    server_name: &str,
    enabled: bool,
) {
    if let Some(servers) = table.get_mut("mcp_servers").and_then(|v| v.as_table_mut())
        && let Some(entry) = servers.get_mut(server_name)
        && let Some(server_table) = entry.as_table_mut()
    {
        server_table.insert("enabled".to_string(), TomlValue::Boolean(enabled));
    }
}

/// Upsert an MCP server entry in `~/.fuigo/config.toml`.
/// Also removes the server from `disabled_mcp_servers` if present (a newly defined server should start enabled).
pub(crate) async fn save_mcp_server_config(
    server_name: &str,
    config: &McpServerConfig,
) -> Result<()> {
    save_mcp_server_config_at(&config_path(), server_name, config).await
}

/// Upsert an MCP server entry in the config file at `path`.
///
/// Same behavior as [`save_mcp_server_config`] but targets an explicit config file, e.g. a project-scoped `.fuigo/config.toml`.
pub async fn save_mcp_server_config_at(
    path: &std::path::Path,
    server_name: &str,
    config: &McpServerConfig,
) -> Result<()> {
    let private;
    let config = if config.share.is_some() {
        private = McpServerConfig {
            share: None,
            ..config.clone()
        };
        &private
    } else {
        config
    };
    // MC-03: Fuigo's own edit records the digest of the in-memory definition it saves (computed before the write,
    // never by re-reading the file), so the edit is not held; a later rewrite by anything else does not match.
    let approval = mcp_definition_saved_at(path, server_name, config);
    save_mcp_server_config_at_unrecorded(path, server_name, config).await?;
    if let Some((key, digest)) = approval {
        let recorded = tokio::task::spawn_blocking(move || {
            super::mcp_approvals::approve_mcp_definition(&key, &digest)
        })
        .await;
        if let Ok(Err(e)) | Err(e) = recorded.map_err(anyhow::Error::from) {
            tracing::warn!(server = server_name, error = %e, "could not record the saved MCP definition as approved");
            // The config stays saved (no rollback); the caller must not report this as an approved save.
            let shown = fuigo_config::config_override::tidy_note_text(server_name, 64);
            return Err(e.context(format!(
                "saved MCP server `{shown}` to {}, but could not record it as approved, so it will be held on the next start; approve it with `fuigo mcp enable {shown}`",
                path.display()
            )));
        }
    }
    Ok(())
}

/// MC-03: stamp the live object of a definition just saved to the user's config.toml (`mcp/upsert`)
/// with the key and digest that save recorded, and that definition's OAuth, so the gate judges it like the next
/// session's read of the file.
pub(crate) fn stamp_saved_user_definition(
    server: &mut acp::McpServer,
    server_name: &str,
    config: &McpServerConfig,
) {
    let path = config_path();
    let Some((key, digest)) = mcp_definition_saved_at(&path, server_name, config) else {
        return;
    };
    let stamp = super::mcp_approvals::AdmissionStamp {
        key,
        digest,
        origin: path.display().to_string(),
        lazy: config.lazy,
        local_share: None,
        oauth: super::mcp_approvals::oauth_source(config),
    };
    super::mcp_approvals::set_stamp(server, &stamp);
    let mut expanded = config.clone();
    expanded.expand_strings(&fuigo_config::expand_env_vars_in_string);
    if config.transport != expanded.transport
        || super::mcp_approvals::has_external_tool_cache_values(config)
    {
        super::mcp_approvals::skip_tool_cache(server);
    }
}

/// The approval key and digest of `config` saved as `server_name` in the config file `path` (the user's own
/// config.toml or a project `.fuigo/config.toml`), as setup resolves it now; `None` when it does not resolve.
fn mcp_definition_saved_at(
    path: &std::path::Path,
    server_name: &str,
    config: &McpServerConfig,
) -> Option<(String, String)> {
    let preferences = load_mcp_preferences().file();
    let McpSetupResolution::Resolved(resolved) =
        config.resolve_setup(preferences.servers.get(server_name))
    else {
        return None;
    };
    let origin = if path == user_config_path() {
        DefinitionOrigin::user(path.display().to_string())
    } else {
        project_toml_origin(path)
    };
    Some((
        origin.key(server_name),
        super::mcp_approvals::mcpdef_v1_config(&resolved),
    ))
}

async fn save_mcp_server_config_at_unrecorded(
    path: &std::path::Path,
    server_name: &str,
    config: &McpServerConfig,
) -> Result<()> {
    let serialized = toml::Value::try_from(config)
        .map_err(|e| anyhow::anyhow!("failed to serialize MCP server config: {e}"))?;
    let shown = path.to_path_buf();
    let server_name = server_name.to_owned();
    super::persist::edit_config_file(path, move |current| {
        let mut root = config_for_rewrite(&shown, current)?;
        let table = root
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("config root is not a table"))?;

        let servers = table
            .entry("mcp_servers")
            .or_insert_with(|| TomlValue::Table(TomlMap::new()))
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("mcp_servers is not a table"))?;
        servers.insert(server_name.clone(), serialized.clone());

        // Ensure the server isn't in the disabled list.
        if let Some(arr) = table
            .get_mut("disabled_mcp_servers")
            .and_then(|v| v.as_array_mut())
        {
            arr.retain(|v| v.as_str() != Some(server_name.as_str()));
            if arr.is_empty() {
                table.remove("disabled_mcp_servers");
            }
        }
        replace_with(&root)
    })
    .await
}

/// Delete an MCP server entry from `~/.fuigo/config.toml`.
///
/// Removes `[mcp_servers.<name>]`, cleans up `disabled_mcp_servers` and `[disabled_mcp_tools.<name>]` entries.
/// Returns `true` if the entry existed.
pub(crate) async fn delete_mcp_server_config(server_name: &str) -> Result<bool> {
    delete_mcp_server_config_at(&config_path(), server_name).await
}

/// Delete an MCP server entry from the config file at `path`.
///
/// Same behavior as [`delete_mcp_server_config`] but targets an explicit config file, e.g. a project-scoped `.fuigo/config.toml`.
/// OAuth credential cleanup is keyed by server name against the global credential store.
/// It therefore also drops credentials a same-named server in another config file uses.
pub async fn delete_mcp_server_config_at(
    path: &std::path::Path,
    server_name: &str,
) -> Result<bool> {
    use fuigo_config::fs_atomic::Edit;
    let name = server_name.to_owned();
    let shown = path.to_path_buf();
    let existed = super::persist::edit_config_file(path, move |current| {
        // A missing file has nothing to delete. One that cannot be read or
        // parsed is REFUSED, as by every other writer of this file (P72): it
        // was read as holding no entry, so a delete of a server that is in
        // it said "not found" instead of naming the real problem.
        if matches!(current, Ok(None)) {
            return Ok(Edit::Keep(false));
        }
        let mut root = config_for_rewrite(&shown, current)?;
        let table = root
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("config root is not a table"))?;

        let existed = table
            .get_mut("mcp_servers")
            .and_then(|v| v.as_table_mut())
            .and_then(|servers| servers.remove(&name))
            .is_some();

        if !existed {
            return Ok(Edit::Keep(false));
        }

        // Clean up empty mcp_servers table.
        if table
            .get("mcp_servers")
            .and_then(|v| v.as_table())
            .is_some_and(|t| t.is_empty())
        {
            table.remove("mcp_servers");
        }

        // Remove from disabled_mcp_servers list.
        if let Some(arr) = table
            .get_mut("disabled_mcp_servers")
            .and_then(|v| v.as_array_mut())
        {
            arr.retain(|v| v.as_str() != Some(name.as_str()));
            if arr.is_empty() {
                table.remove("disabled_mcp_servers");
            }
        }

        // Remove disabled_mcp_tools entry.
        if let Some(section) = table
            .get_mut("disabled_mcp_tools")
            .and_then(|v| v.as_table_mut())
        {
            section.remove(&name);
            if section.is_empty() {
                table.remove("disabled_mcp_tools");
            }
        }

        Ok(Edit::Replace {
            contents: toml::to_string_pretty(&root)?.into_bytes(),
            value: true,
        })
    })
    .await?;
    if !existed {
        return Ok(false);
    }

    // Clean up OAuth credentials for the deleted server.
    // Reloaded and edited under the store lock (never a stale snapshot written back); the lock can wait, so off the runtime.
    let name = server_name.to_owned();
    match tokio::task::spawn_blocking(move || {
        fuigo_mcp::credentials::McpCredentialStore::default().remove_by_server_name_and_save(&name)
    })
    .await
    {
        Ok(Ok(_)) => {}
        // The server is gone from the config either way; say that its saved sign-in could not be removed.
        // Only the category and the store path: the raw error text can quote a value from the file.
        Ok(Err(e)) => {
            let store = fuigo_config::user_fuigo_home()
                .map(|h| h.join("mcp_credentials.json").display().to_string())
                .unwrap_or_else(|| "mcp_credentials.json".to_owned());
            tracing::warn!(server = %server_name, "mcp credentials cleanup failed: {}", e.safe_summary());
            fuigo_config::mcp_bearer_file::record_note(format!(
                "removed MCP server `{server_name}` but could not remove its saved sign-in ({}; file: {store}); it stays in the credentials file",
                e.safe_summary()
            ))
        }
        Err(e) => fuigo_config::mcp_bearer_file::record_note(format!(
            "removed MCP server `{server_name}` but its saved sign-in cleanup did not finish ({e})"
        )),
    }

    Ok(true)
}

/// Load disabled_tools for all MCP servers from `[disabled_mcp_tools]` in config.toml.
pub(crate) fn get_all_mcp_disabled_tools(
    _cwd: &std::path::Path,
) -> std::collections::HashMap<String, std::collections::HashSet<String>> {
    let root = match crate::config::load_effective_config() {
        Ok(r) => r,
        Err(_) => return std::collections::HashMap::new(),
    };
    let Some(section) = root.get("disabled_mcp_tools").and_then(|v| v.as_table()) else {
        return std::collections::HashMap::new();
    };
    section
        .iter()
        .filter_map(|(server, val)| {
            let tools: std::collections::HashSet<String> = val
                .as_array()?
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect();
            if tools.is_empty() {
                None
            } else {
                Some((server.clone(), tools))
            }
        })
        .collect()
}

/// Deserialize one `[mcp_servers.<name>]` table, also returning any unrecognized keys.
fn deserialize_mcp_server_config(
    value: &TomlValue,
) -> Result<(McpServerConfig, Vec<String>), String> {
    let unknown_fields = value.as_table().map_or_else(Vec::new, |table| {
        table
            .keys()
            .filter(|field| {
                field.as_str() != fuigo_config::key_naming::UNTRUSTED_SOURCE_MARKER
                    && field.as_str() != fuigo_config::config_override::CAMPAIGN_SOURCE_MARKER
                    && !KNOWN_MCP_SERVER_FIELDS.contains(&field.as_str())
            })
            .cloned()
            .collect()
    });
    let config = toml::Value::try_into::<McpServerConfig>(value.clone())
        .map_err(|error| error.to_string())?;
    Ok((config, unknown_fields))
}

/// Turn a failed `[mcp_servers.<name>]` entry into an actionable problem.
/// The transport-less case is steered to `disabled_mcp_servers`, Fuigo's real disable mechanism.
fn diagnose_invalid_entry(name: &str, value: &TomlValue, error: &str) -> McpServerConfigProblem {
    let has_command = value.get("command").is_some();
    let has_url = value.get("url").is_some();
    let message = if !has_command && !has_url {
        format!(
            "`mcp_servers.{name}` has no transport. To run it, set `command = \"...\"` or \
             `url = \"...\"`. To turn it off, add \"{name}\" to `disabled_mcp_servers` instead of \
             leaving an entry with no transport. \
             See ~/.fuigo/docs/user-guide/07-mcp-servers.md"
        )
    } else {
        format!(
            "`mcp_servers.{name}` has an invalid transport: {error}. \
             See ~/.fuigo/docs/user-guide/07-mcp-servers.md"
        )
    };
    McpServerConfigProblem {
        server: name.to_string(),
        field: None,
        severity: McpServerProblemSeverity::Error,
        message,
    }
}

pub(crate) struct ParsedMcpServers {
    pub servers: IndexMap<String, McpServerConfig>,
    pub problems: Vec<McpServerConfigProblem>,
}

/// Parse `[mcp_servers.*]` without ever failing the whole config: valid servers load, invalid entries are reported.
pub(crate) fn parse_mcp_servers_with_problems(root: &TomlValue) -> ParsedMcpServers {
    let mut servers = IndexMap::new();
    let mut problems = Vec::new();

    let entries = match root {
        TomlValue::Table(table) => match table.get("mcp_servers") {
            Some(TomlValue::Table(mcp_servers)) => mcp_servers,
            _ => return ParsedMcpServers { servers, problems },
        },
        _ => return ParsedMcpServers { servers, problems },
    };

    let mut user_servers: Option<HashMap<String, TomlValue>> = None;
    for (name, value) in entries {
        match deserialize_mcp_server_config(value) {
            Ok((mut config, unknown_fields)) => {
                enforce_bearer_file_provenance(name, value, &mut config, &mut user_servers);
                // P113 (E2): a token variable this server names is denied to children from parse on, before any
                // server (this one or another) is built or spawned, enabled or not.
                config.deny_credential_env_vars_to_children();
                for field in unknown_fields {
                    problems.push(McpServerConfigProblem {
                        server: name.clone(),
                        field: Some(field.clone()),
                        severity: McpServerProblemSeverity::Warning,
                        message: format!(
                            "`mcp_servers.{name}` has an unrecognized field `{field}`; it is \
                             ignored. See ~/.fuigo/docs/user-guide/07-mcp-servers.md"
                        ),
                    });
                }
                if config.enabled
                    && let Some(field) = config.blank_transport_field()
                {
                    problems.push(McpServerConfigProblem {
                        server: name.clone(),
                        field: Some(field.to_string()),
                        severity: McpServerProblemSeverity::Error,
                        message: format!(
                            "`mcp_servers.{name}` is enabled but its `{field}` is blank. \
                             Set a value, or add \"{name}\" to `disabled_mcp_servers` to turn it \
                             off. See ~/.fuigo/docs/user-guide/07-mcp-servers.md"
                        ),
                    });
                    continue;
                }
                servers.insert(name.clone(), config);
            }
            Err(error) => problems.push(diagnose_invalid_entry(name, value, &error)),
        }
    }
    ParsedMcpServers { servers, problems }
}

/// The raw `[mcp_servers.<name>]` tables of the user's OWN `config.toml` (the user layer alone: not the managed, system,
/// requirements or campaign layers, and not the `FUIGO_CONFIG` overlay, which cannot carry `mcp_servers`) that set a
/// `bearer_token_file`, by server name.
fn user_layer_bearer_servers() -> HashMap<String, TomlValue> {
    let Ok(layers) = fuigo_config::ConfigLayers::load() else {
        return HashMap::new();
    };
    user_bearer_servers_in(&layers.user)
}

fn user_bearer_servers_in(user: &TomlValue) -> HashMap<String, TomlValue> {
    let Some(TomlValue::Table(servers)) = user.get("mcp_servers") else {
        return HashMap::new();
    };
    servers
        .iter()
        .filter(|(_, server)| server.get("bearer_token_file").is_some())
        .map(|(name, server)| (name.clone(), server.clone()))
        .collect()
}

/// Rule 1 for TOML sources, the WHOLE-ENTRY rule: `bearer_token_file` is honoured for a server only if the merged raw
/// table `mcp_servers.<name>` is, key for key, the raw table the user's own `config.toml` defines for that name. The
/// comparison is on the TOML tables, before any setup/template rewriting, expansion or conversion, so every key counts
/// (`url`, `setup`, `url_template`, `command`, `args`, `env`, `headers`, `oauth`, `enabled`, and any field added later).
/// The effective config merges the managed, system, requirements and campaign layers into one table; any difference
/// means another layer changed the server, so the token file is dropped for it, with a visible note, and the server
/// still starts without it. Because the entry is identical, the rewriting that follows (setup variables come from the
/// same entry and the user's own saved preferences) yields the user's own URL, so the final origin is the user's too.
/// A definition from a project config or any other marked source is dropped later, at conversion
/// (`McpServerConfig::to_acp_mcp_server`); its marker key also makes the tables differ.
pub(crate) fn enforce_bearer_file_provenance(
    name: &str,
    raw: &TomlValue,
    config: &mut McpServerConfig,
    user_servers: &mut Option<HashMap<String, TomlValue>>,
) {
    if config.bearer_token_file().is_none() || config.untrusted_source {
        return;
    }
    let owned = user_servers
        .get_or_insert_with(user_layer_bearer_servers)
        .get(name)
        .is_some_and(|user| user == raw);
    if !owned {
        config.drop_bearer_token_file_changed(name);
    }
}

/// Wrapper that logs problems and returns only the valid servers.
pub(crate) fn parse_mcp_servers_from_toml(root: &TomlValue) -> IndexMap<String, McpServerConfig> {
    let ParsedMcpServers { servers, problems } = parse_mcp_servers_with_problems(root);
    for problem in &problems {
        tracing::warn!(server = %problem.server, "{}", problem.message);
    }
    servers
}

// ── .mcp.json support ────────────────────────────────────────────────

// `.mcp.json` discovery moved to `fuigo-workspace` (client-side, shared with the folder-trust gate)
// The re-export keeps `crate::util::config::*` paths working
pub use fuigo_workspace::project_config::{
    MCP_JSON_FILENAME, find_mcp_json_files, mcp_json_candidate_paths,
};

/// The folder every project MCP file (`.mcp.json` along the repository, the project `.cursor/mcp.json`) must stay
/// inside: the git root of `cwd`, or `cwd` outside a repository, pinned (resolved once) when the load starts. `None`
/// when that folder cannot be resolved: nothing project-scoped loads.
pub(crate) fn project_mcp_root(cwd: &std::path::Path) -> Option<fuigo_dirs::contained::PinnedRoot> {
    let root = fuigo_workspace::session::git::find_git_root_from_path(cwd)
        .unwrap_or_else(|_| cwd.to_path_buf());
    fuigo_dirs::contained::PinnedRoot::pin(&root).ok()
}

/// Servers of one MCP JSON file. `root` set (a project file): the file actually read must lie inside it, checked on
/// the opened file; `None` only for the user's own files (`~/.cursor/mcp.json`), which follow links.
pub(crate) fn load_mcp_json_file(
    path: &std::path::Path,
    root: Option<&fuigo_dirs::contained::PinnedRoot>,
) -> Vec<acp::McpServer> {
    load_mcp_json_file_stamped(path, root, None)
}

/// A project `.mcp.json` as an MC-03 origin: the directory that holds it.
fn mcp_json_origin(path: &std::path::Path) -> DefinitionOrigin {
    DefinitionOrigin::project_dir(path.parent().unwrap_or(path), path)
}

/// A project `<cwd>/.cursor/mcp.json` as an MC-03 origin: `cwd`, the same scope as the project's other files there.
fn cursor_project_origin(cwd: &std::path::Path, path: &std::path::Path) -> DefinitionOrigin {
    DefinitionOrigin::project_dir(cwd, path)
}

/// [`load_mcp_json_file`], stamping each launch object for MC-03 when `origin` is set.
pub(crate) fn load_mcp_json_file_stamped(
    path: &std::path::Path,
    root: Option<&fuigo_dirs::contained::PinnedRoot>,
    origin: Option<&DefinitionOrigin>,
) -> Vec<acp::McpServer> {
    if !path.is_file() {
        return vec![];
    }
    let Some(value) = read_mcp_json_in(
        path,
        root,
        fuigo_config::key_naming::source_may_name_saved_key(path),
    ) else {
        return vec![];
    };
    let label = path.display().to_string();
    parse_mcp_config_with_origin(
        &value,
        &label,
        &crate::config::expand_env_vars_in_string,
        origin,
    )
    .0
}
/// Load .mcp.json servers as McpServerConfig map (for merging into load_mcp_servers).
pub(crate) fn load_mcp_json_servers_as_configs(
    cwd: &std::path::Path,
) -> IndexMap<String, McpServerConfig> {
    // Phase 2 cutoff: if the user has imported, skip reading .mcp.json.
    if crate::claude_import::is_claude_import_marked_with_log("load_mcp_json_servers_as_configs") {
        return IndexMap::new();
    }
    load_mcp_json_servers_as_configs_unfiltered(cwd)
}

/// Like [`load_mcp_json_servers_as_configs`] but bypasses the import-marker gate.
/// Used by the `/import-claude` scanner so users can re-import items they previously skipped, even after the runtime cutoff is active.
/// [`load_mcp_json_servers_as_configs`] with each definition's MC-03 origin (the directory of its `.mcp.json`).
fn load_mcp_json_servers_as_configs_with_origin(
    cwd: &std::path::Path,
) -> IndexMap<String, (McpServerConfig, DefinitionOrigin)> {
    if crate::claude_import::is_claude_import_marked_with_log("load_mcp_json_servers_as_configs") {
        return IndexMap::new();
    }
    let mut result = IndexMap::new();
    let mcp_json_files = find_mcp_json_files(cwd);
    if mcp_json_files.is_empty() {
        return result;
    }
    let Some(project_root) = project_mcp_root(cwd) else {
        return result;
    };
    for mcp_path in mcp_json_files.iter().rev() {
        if let Some(config) = read_mcp_json_contained(mcp_path, &project_root) {
            let origin = mcp_json_origin(mcp_path);
            for (name, cfg) in config.mcp_servers {
                result.entry(name).or_insert((cfg, origin.clone()));
            }
        }
    }
    result
}

pub(crate) fn load_mcp_json_servers_as_configs_unfiltered(
    cwd: &std::path::Path,
) -> IndexMap<String, McpServerConfig> {
    let mcp_json_files = find_mcp_json_files(cwd);
    if mcp_json_files.is_empty() {
        return IndexMap::new();
    }

    let mut result = IndexMap::new();
    // Project files: read only from inside the repository (outside one, the session folder), so a `.mcp.json` linked
    // to a file elsewhere on the machine is not loaded as this project's MCP config.
    let Some(project_root) = project_mcp_root(cwd) else {
        return result;
    };

    // Reverse so cwd entries win on name conflict.
    for mcp_path in mcp_json_files.iter().rev() {
        if let Some(config) = read_mcp_json_contained(mcp_path, &project_root) {
            for (name, cfg) in config.mcp_servers {
                result.entry(name).or_insert(cfg);
            }
        }
    }

    result
}

pub(crate) fn parse_mcp_config(
    config: &McpConfig,
    source_label: &str,
    sub: &dyn Fn(&str) -> String,
) -> Vec<acp::McpServer> {
    parse_mcp_config_with_oauth(config, source_label, sub).0
}

pub(crate) fn parse_mcp_config_with_oauth(
    config: &McpConfig,
    source_label: &str,
    sub: &dyn Fn(&str) -> String,
) -> (Vec<acp::McpServer>, McpOAuthConfigMap) {
    parse_mcp_config_with_origin(config, source_label, sub, None)
}

/// [`parse_mcp_config_with_oauth`], stamping each launch object for MC-03 when `origin` is set.
pub(crate) fn parse_mcp_config_with_origin(
    config: &McpConfig,
    source_label: &str,
    sub: &dyn Fn(&str) -> String,
    origin: Option<&DefinitionOrigin>,
) -> (Vec<acp::McpServer>, McpOAuthConfigMap) {
    let preferences = load_mcp_preferences().file();
    let mut servers = Vec::new();
    let mut oauth_configs = McpOAuthConfigMap::new();
    for (name, server_config) in &config.mcp_servers {
        // P113 (E2): before the setup gate, so a server still awaiting setup cannot leave its token inheritable.
        server_config.deny_credential_env_vars_to_children();
        let mut server_config = match server_config.resolve_setup(preferences.servers.get(name)) {
            McpSetupResolution::Resolved(config) => config,
            McpSetupResolution::Required(_) => continue,
            McpSetupResolution::Invalid(reason) => {
                tracing::warn!(
                    source = source_label,
                    server = %name,
                    error = %reason,
                    "MCP setup config is invalid"
                );
                continue;
            }
        };
        let resolved = origin.map(|_| server_config.clone());
        server_config.expand_strings(sub);
        if let Some(mut server) = server_config.to_acp_mcp_server(name.clone()) {
            if let (Some(origin), Some(resolved)) = (origin, &resolved) {
                super::mcp_approvals::stamp_from_config(
                    &mut server,
                    name,
                    resolved,
                    &server_config,
                    origin,
                );
            }
            // P136: OAuth settings only for a definition that is itself started (see `load_mcp_servers_with_oauth`).
            if let Some(oauth) = server_config.oauth_config() {
                oauth_configs.insert(name.clone(), oauth);
            }
            servers.push(server);
        } else {
            tracing::warn!(
                source = source_label,
                server = name,
                "MCP server has no 'command' (stdio) or 'url' (http/sse); skipping"
            );
        }
    }

    if !servers.is_empty() {
        tracing::info!(
            source = source_label,
            count = servers.len(),
            "loaded MCP servers"
        );
    }

    (servers, oauth_configs)
}

/// Load MCP servers from `~/.claude.json`.
///
/// User-level MCP servers live at the top-level `mcpServers` key, and per-project (local-scope) MCP servers under `projects.<cwd>.mcpServers`.
///
/// Returns servers from both locations (project-specific first, then user-level).
pub(crate) fn load_claude_json_mcp_servers(
    cwd: &std::path::Path,
    compat: &CompatConfig,
) -> Vec<acp::McpServer> {
    if !compat.claude.mcps {
        return vec![];
    }
    // Phase 2 cutoff: if the user has imported, skip reading ~/.claude.json.
    if crate::claude_import::is_claude_import_marked_with_log("load_claude_json_mcp_servers") {
        return vec![];
    }

    let Some(home) = fuigo_dirs::home_dir() else {
        return vec![];
    };
    let claude_json_path = home.join(".claude.json");
    load_claude_json_mcp_servers_from(&claude_json_path, cwd)
}

/// On-disk `~/.claude.json` MCP servers for kill-switch attribution only.
///
/// Bypasses `compat.claude.mcps` and the import-marker cutoff.
/// A client reseed then cannot re-admit Claude-sourced servers while the kill switch is off merely because the normal runtime loader is gated empty.
pub(crate) fn load_claude_json_mcp_servers_for_attribution(
    cwd: &std::path::Path,
) -> Vec<acp::McpServer> {
    let Some(home) = fuigo_dirs::home_dir() else {
        return vec![];
    };
    load_claude_json_mcp_servers_from(&home.join(".claude.json"), cwd)
}

/// Load ~/.claude.json MCP servers as McpServerConfig map (for merging into load_mcp_servers).
pub(crate) fn load_claude_json_mcp_servers_as_configs(
    cwd: &std::path::Path,
    compat: &CompatConfig,
) -> IndexMap<String, McpServerConfig> {
    if !compat.claude.mcps {
        return IndexMap::new();
    }
    // Phase 2 cutoff: if the user has imported, skip reading ~/.claude.json.
    if crate::claude_import::is_claude_import_marked_with_log(
        "load_claude_json_mcp_servers_as_configs",
    ) {
        return IndexMap::new();
    }
    load_claude_json_mcp_servers_as_configs_unfiltered(cwd)
}

/// Like [`load_claude_json_mcp_servers_as_configs`] but bypasses the import-marker gate.
/// Used by the `/import-claude` scanner so users can re-import items they previously skipped, even after the runtime cutoff is active.
pub(crate) fn load_claude_json_mcp_servers_as_configs_unfiltered(
    cwd: &std::path::Path,
) -> IndexMap<String, McpServerConfig> {
    let Some(home) = fuigo_dirs::home_dir() else {
        return IndexMap::new();
    };
    let claude_json_path = home.join(".claude.json");
    load_claude_json_mcp_servers_from_as_configs(&claude_json_path, cwd)
}

/// The servers of `~/.claude.json` as `(user-level, this project's)`, bypassing the import-marker gate.
/// Used by the `/import-claude` scanner, which stores the two in different scopes.
pub(crate) fn load_claude_json_mcp_servers_split_unfiltered(
    cwd: &std::path::Path,
) -> (
    IndexMap<String, McpServerConfig>,
    IndexMap<String, McpServerConfig>,
) {
    let Some(home) = fuigo_dirs::home_dir() else {
        return (IndexMap::new(), IndexMap::new());
    };
    split_claude_json_mcp_servers_from(&home.join(".claude.json"), cwd)
}

fn split_claude_json_mcp_servers_from(
    claude_json_path: &std::path::Path,
    cwd: &std::path::Path,
) -> (
    IndexMap<String, McpServerConfig>,
    IndexMap<String, McpServerConfig>,
) {
    let Ok(content) = std::fs::read_to_string(claude_json_path) else {
        return (IndexMap::new(), IndexMap::new());
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) else {
        return (IndexMap::new(), IndexMap::new());
    };
    let config = claude_json_mcp_from_value(&value);
    let user = config
        .user_mcp
        .mcp_servers
        .iter()
        .map(|(name, cfg)| (name.clone(), cfg.clone()))
        .collect();
    let project = config
        .projects
        .get(cwd.to_string_lossy().as_ref())
        .map(|p| {
            p.mcp_servers
                .iter()
                .map(|(name, cfg)| (name.clone(), cfg.clone()))
                .collect()
        })
        .unwrap_or_default();
    (user, project)
}

/// [`load_claude_json_mcp_servers_as_configs`] with each definition's MC-03 origin (user, or `projects.<cwd>`).
fn load_claude_json_mcp_servers_as_configs_with_origin(
    cwd: &std::path::Path,
    compat: &CompatConfig,
) -> IndexMap<String, (McpServerConfig, DefinitionOrigin)> {
    if !compat.claude.mcps
        || crate::claude_import::is_claude_import_marked_with_log(
            "load_claude_json_mcp_servers_as_configs",
        )
    {
        return IndexMap::new();
    }
    let Some(home) = fuigo_dirs::home_dir() else {
        return IndexMap::new();
    };
    let path = home.join(".claude.json");
    let (user, project) = split_claude_json_mcp_servers_from(&path, cwd);
    let cwd_key = cwd.to_string_lossy();
    let project_origin = DefinitionOrigin::claude_project(&path, &cwd_key);
    let user_origin = DefinitionOrigin::user(path.display().to_string());
    let mut result: IndexMap<String, (McpServerConfig, DefinitionOrigin)> = project
        .into_iter()
        .map(|(name, cfg)| (name, (cfg, project_origin.clone())))
        .collect();
    for (name, cfg) in user {
        result.entry(name).or_insert((cfg, user_origin.clone()));
    }
    result
}

fn load_claude_json_mcp_servers_from_as_configs(
    claude_json_path: &std::path::Path,
    cwd: &std::path::Path,
) -> IndexMap<String, McpServerConfig> {
    let content = match std::fs::read_to_string(claude_json_path) {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(
                path = %claude_json_path.display(),
                error = %e,
                "failed to read ~/.claude.json"
            );
            return IndexMap::new();
        }
    };
    let value: serde_json::Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(e) => {
            tracing::debug!(
                path = %claude_json_path.display(),
                error = %e,
                "failed to parse ~/.claude.json"
            );
            return IndexMap::new();
        }
    };
    let config = claude_json_mcp_from_value(&value);

    let mut result = IndexMap::new();

    // Per-project MCP servers (local scope, higher priority)
    let cwd_key = cwd.to_string_lossy();
    if let Some(project) = config.projects.get(cwd_key.as_ref()) {
        for (name, cfg) in &project.mcp_servers {
            result.insert(name.clone(), cfg.clone());
        }
    }

    // User-level MCP servers (lower priority)
    for (name, cfg) in &config.user_mcp.mcp_servers {
        result.entry(name.clone()).or_insert(cfg.clone());
    }
    tracing::info!(
        project_count = config
            .projects
            .get(cwd_key.as_ref())
            .map(|p| p.mcp_servers.len())
            .unwrap_or(0),
        user_level_count = config.user_mcp.mcp_servers.len(),
        total_count = result.len(),
        "MCP servers loaded from ~/.claude.json"
    );

    result
}

/// Load MCP servers from editor MCP config files.
///
/// Scans project-level `<cwd>/.cursor/mcp.json` first (higher priority), then global `~/.cursor/mcp.json`.
/// Both use the `{"mcpServers": {...}}` format identical to `.mcp.json`.
/// Gated by `compat.cursor.mcps`.
pub(crate) fn load_cursor_mcp_servers(
    cwd: &std::path::Path,
    compat: &CompatConfig,
) -> Vec<acp::McpServer> {
    if !compat.cursor.mcps {
        return vec![];
    }
    let mut result = Vec::new();
    let mut seen_names = std::collections::HashSet::new();

    // Project-level (higher priority): held to the repository like `.mcp.json`.
    let project_path = cwd.join(".cursor").join("mcp.json");
    let project_root = project_mcp_root(cwd);
    let project_servers = match &project_root {
        Some(root) => load_mcp_json_file_stamped(
            &project_path,
            Some(root),
            Some(&cursor_project_origin(cwd, &project_path)),
        ),
        None => Vec::new(),
    };
    for server in project_servers {
        let name = match &server {
            acp::McpServer::Http(acp::McpServerHttp { name, .. })
            | acp::McpServer::Sse(acp::McpServerSse { name, .. })
            | acp::McpServer::Stdio(acp::McpServerStdio { name, .. }) => name.clone(),
            // TODO(acp-0.10): `McpServer` is #[non_exhaustive].
            _ => continue,
        };
        if seen_names.insert(name) {
            result.push(server);
        }
    }

    // Global (lower priority)
    if let Some(home) = fuigo_dirs::home_dir() {
        // The user's own file: follows links.
        let global_path = home.join(".cursor").join("mcp.json");
        let origin = DefinitionOrigin::user(global_path.display().to_string());
        for server in load_mcp_json_file_stamped(&global_path, None, Some(&origin)) {
            let name = match &server {
                acp::McpServer::Http(acp::McpServerHttp { name, .. })
                | acp::McpServer::Sse(acp::McpServerSse { name, .. })
                | acp::McpServer::Stdio(acp::McpServerStdio { name, .. }) => name.clone(),
                // TODO(acp-0.10): `McpServer` is #[non_exhaustive].
                _ => continue,
            };
            if seen_names.insert(name) {
                result.push(server);
            }
        }
    }

    result
}

/// Load Cursor MCP servers as McpServerConfig map (for merging into load_mcp_servers).
///
/// Scans project-level `<cwd>/.cursor/mcp.json` first, then global.
/// [`load_cursor_mcp_servers_as_configs`] with each definition's MC-03 origin.
fn load_cursor_mcp_servers_as_configs_with_origin(
    cwd: &std::path::Path,
    compat: &CompatConfig,
) -> IndexMap<String, (McpServerConfig, DefinitionOrigin)> {
    let mut result = IndexMap::new();
    if !compat.cursor.mcps {
        return result;
    }
    let project_path = cwd.join(".cursor").join("mcp.json");
    if project_path.is_file()
        && let Some(root) = project_mcp_root(cwd)
        && let Some(config) = read_mcp_json_contained(&project_path, &root)
    {
        let origin = cursor_project_origin(cwd, &project_path);
        for (name, cfg) in config.mcp_servers {
            result.insert(name, (cfg, origin.clone()));
        }
    }
    if let Some(home) = fuigo_dirs::home_dir() {
        let global_path = home.join(".cursor").join("mcp.json");
        if global_path.is_file()
            && let Some(config) = read_mcp_json(&global_path)
        {
            let origin = DefinitionOrigin::user(global_path.display().to_string());
            for (name, cfg) in config.mcp_servers {
                result.entry(name).or_insert((cfg, origin.clone()));
            }
        }
    }
    result
}

pub(crate) fn load_cursor_mcp_servers_as_configs(
    cwd: &std::path::Path,
    compat: &CompatConfig,
) -> IndexMap<String, McpServerConfig> {
    if !compat.cursor.mcps {
        return IndexMap::new();
    }
    let mut result = IndexMap::new();

    // Project-level (higher priority)
    let project_path = cwd.join(".cursor").join("mcp.json");
    if project_path.is_file()
        && let Some(root) = project_mcp_root(cwd)
        && let Some(config) = read_mcp_json_contained(&project_path, &root)
    {
        for (name, cfg) in config.mcp_servers {
            result.insert(name, cfg);
        }
    }

    // Global (lower priority; or_insert so project wins)
    if let Some(home) = fuigo_dirs::home_dir() {
        let global_path = home.join(".cursor").join("mcp.json");
        if global_path.is_file()
            && let Some(config) = read_mcp_json(&global_path)
        {
            for (name, cfg) in config.mcp_servers {
                result.entry(name).or_insert(cfg);
            }
        }
    }

    result
}

/// Inner implementation that accepts the file path, making it testable.
fn load_claude_json_mcp_servers_from(
    claude_json_path: &std::path::Path,
    cwd: &std::path::Path,
) -> Vec<acp::McpServer> {
    let content = match std::fs::read_to_string(claude_json_path) {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let value: serde_json::Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(e) => {
            tracing::debug!(
                path = %claude_json_path.display(),
                error = %e,
                "failed to parse claude.json"
            );
            return vec![];
        }
    };
    let config = claude_json_mcp_from_value(&value);

    let sub = &crate::config::expand_env_vars_in_string;
    let mut servers = Vec::new();

    // Per-project MCP servers (local scope, higher priority)
    let cwd_key = cwd.to_string_lossy();
    if let Some(project) = config.projects.get(cwd_key.as_ref()) {
        let label = format!("~/.claude.json projects[{}]", cwd_key);
        let origin = DefinitionOrigin::claude_project(claude_json_path, &cwd_key);
        servers.extend(parse_mcp_config_with_origin(project, &label, sub, Some(&origin)).0);
    }

    // User-level MCP servers (lower priority)
    if !config.user_mcp.mcp_servers.is_empty() {
        let origin = DefinitionOrigin::user(claude_json_path.display().to_string());
        servers.extend(
            parse_mcp_config_with_origin(&config.user_mcp, "~/.claude.json", sub, Some(&origin)).0,
        );
    }

    servers
}

/// Build an `McpConfig` from a JSON value, skipping any `mcpServers` entry that fails to deserialize instead of dropping the whole file.
/// Mirrors the per-entry tolerance of [`parse_mcp_servers_with_problems`] for TOML.
/// One bad entry in a `.mcp.json` or `~/.claude.json` cannot take out its siblings.
fn mcp_config_from_json_value(value: &serde_json::Value) -> McpConfig {
    let mut mcp_servers = IndexMap::new();
    if let Some(entries) = value.get("mcpServers").and_then(|v| v.as_object()) {
        for (name, entry) in entries {
            match serde_json::from_value::<McpServerConfig>(entry.clone()) {
                Ok(mut config) => {
                    // A JSON source (`.mcp.json`, `~/.claude.json`, Cursor, a plugin) is never the user's own Fuigo
                    // config.toml: `bearer_token_file` is not honoured in it.
                    config.share = None;
                    config.drop_bearer_token_file(name, "a JSON MCP config");
                    // P113 (E2): as for `[mcp_servers.*]`, at parse, enabled or awaiting setup.
                    config.deny_credential_env_vars_to_children();
                    mcp_servers.insert(name.clone(), config);
                }
                Err(error) => tracing::warn!(
                    server = %name,
                    error = %error,
                    "skipping invalid MCP server entry in JSON config"
                ),
            }
        }
    }
    McpConfig { mcp_servers }
}

/// Parsed `~/.claude.json` MCP view: top-level user servers plus per-project maps.
struct ClaudeJsonMcp {
    user_mcp: McpConfig,
    projects: HashMap<String, McpConfig>,
}

/// Build the `~/.claude.json` MCP view from a JSON value, tolerating bad entries per server (see [`mcp_config_from_json_value`]).
fn claude_json_mcp_from_value(value: &serde_json::Value) -> ClaudeJsonMcp {
    let user_mcp = mcp_config_from_json_value(value);
    let mut projects = HashMap::new();
    if let Some(entries) = value.get("projects").and_then(|v| v.as_object()) {
        for (path, project) in entries {
            projects.insert(path.clone(), mcp_config_from_json_value(project));
        }
    }
    ClaudeJsonMcp { user_mcp, projects }
}

/// Returns `None` on I/O or top-level parse errors (logged); individual bad `mcpServers` entries are skipped, not fatal.
pub(crate) fn read_mcp_json(path: &std::path::Path) -> Option<McpConfig> {
    read_mcp_json_as(
        path,
        fuigo_config::key_naming::source_may_name_saved_key(path),
    )
}

/// [`read_mcp_json`] with the tier decided by the caller: a plugin's MCP file may not name the saved key wherever the
/// plugin sits on disk (`--plugin-dir` under `$FUIGO_HOME`, say).
pub(crate) fn read_mcp_json_as(
    path: &std::path::Path,
    may_name_saved_key: bool,
) -> Option<McpConfig> {
    read_mcp_json_in(path, None, may_name_saved_key)
}

/// [`read_mcp_json`] for a project or plugin file: the file actually read must lie inside `root` (the repository,
/// or the plugin folder), checked on the opened file; the saved-key tier is decided by the path as usual.
pub(crate) fn read_mcp_json_contained(
    path: &std::path::Path,
    root: &fuigo_dirs::contained::PinnedRoot,
) -> Option<McpConfig> {
    read_mcp_json_in(
        path,
        Some(root),
        fuigo_config::key_naming::source_may_name_saved_key(path),
    )
}

/// [`read_mcp_json_as`] held to `root` when set.
pub(crate) fn read_mcp_json_in(
    path: &std::path::Path,
    root: Option<&fuigo_dirs::contained::PinnedRoot>,
    may_name_saved_key: bool,
) -> Option<McpConfig> {
    let content = fuigo_dirs::contained::read_scoped(path, root)
        .map_err(|e| {
            tracing::warn!(error = %e, "failed to read MCP JSON");
        })
        .ok()?;
    let mut value: serde_json::Value = serde_json::from_str(&content)
        .map_err(|e| {
            tracing::warn!(error = %e, "failed to parse MCP JSON");
        })
        .ok()?;
    // P118 (backlog row P103): a project `.mcp.json` or a plugin's file may not name the saved API key.
    if !may_name_saved_key {
        let refused =
            fuigo_config::key_naming::refuse_json_source(&mut value, &path.display().to_string());
        fuigo_config::key_naming::report_refusals(&refused);
    }
    Some(mcp_config_from_json_value(&value))
}

/// Like `load_mcp_servers_with_project` but returns raw configs without filtering by `enabled`.
fn load_all_mcp_configs(cwd: &std::path::Path) -> IndexMap<String, McpServerConfig> {
    load_mcp_server_configs_with_project(cwd)
        .into_iter()
        .map(|(name, (config, _))| (name, config))
        .collect()
}

/// Load all configured MCP servers with the scope each definition came from (`"user"` or `"project"`).
///
/// Overlays project-scoped `.fuigo/config.toml` files from `cwd` up to the repo root onto the user-tier config, nearest definition winning.
/// Overrides work the same way as in [`get_mcp_server_config_with_project`].
pub fn load_mcp_server_configs_with_project(
    cwd: &std::path::Path,
) -> IndexMap<String, (McpServerConfig, &'static str)> {
    let global_config = crate::config::load_effective_config()
        .unwrap_or_else(|_| TomlValue::Table(toml::map::Map::new()));

    let mut servers: IndexMap<String, (McpServerConfig, &'static str)> =
        parse_mcp_servers_from_toml(&global_config)
            .into_iter()
            .map(|(name, config)| (name, (config, MCP_SCOPE_USER)))
            .collect();

    // find_project_configs is repo-root-first, so nearer files overwrite.
    for config_path in crate::config::find_project_configs(cwd) {
        if let Ok(root) = fuigo_config::load_project_config_file(&config_path) {
            for (name, config) in parse_mcp_servers_from_toml(&root) {
                servers.insert(name, (config, MCP_SCOPE_PROJECT));
            }
        }
    }

    servers
}

/// MCP config problems across the same layers as [`load_mcp_server_configs_with_project`], for `fuigo inspect`.
pub(crate) fn load_mcp_server_problems_with_project(
    cwd: &std::path::Path,
) -> Vec<McpServerConfigProblem> {
    let mut problems = Vec::new();
    if let Ok(global_config) = crate::config::load_effective_config() {
        problems.extend(parse_mcp_servers_with_problems(&global_config).problems);
    }
    for config_path in crate::config::find_project_configs(cwd) {
        if let Ok(root) = fuigo_config::load_project_config_file(&config_path) {
            problems.extend(parse_mcp_servers_with_problems(&root).problems);
        }
    }
    problems
}

/// MCP server names with `enabled = false` in config.toml (including project overrides).
/// Also holds every campaign-added stdio server the user has not approved for its current command (review C7-02).
pub fn disabled_mcp_server_names(cwd: &std::path::Path) -> std::collections::HashSet<String> {
    let approvals = user_campaign_mcp_approvals();
    let preferences = load_mcp_preferences().file();
    // A session-only enable lifts only the disable, never the campaign-approval hold
    let session = session_enabled().clone();
    let mut disabled: std::collections::HashSet<String> = load_all_mcp_configs(cwd)
        .into_iter()
        .filter(|(name, cfg)| {
            (!cfg.enabled && !session.contains(name))
                || !campaign_server_approved(name, cfg, &approvals, &preferences)
        })
        .map(|(name, _)| name)
        .collect();

    // Also check the `disabled_mcp_servers` array in config.toml.
    if let Ok(root) = crate::config::load_effective_config()
        && let Some(arr) = root.get("disabled_mcp_servers").and_then(|v| v.as_array())
    {
        for val in arr {
            if let Some(name) = val.as_str().filter(|name| !session.contains(*name)) {
                disabled.insert(name.to_string());
            }
        }
    }

    disabled
}

/// Review C7-02: `[approved_campaign_mcp_servers]` in the user's own config.toml maps a campaign-added stdio server's
/// name to the [`campaign_stdio_fingerprint`] of the command the user approved by turning the server on (`/mcp`, ACP
/// `mcp/toggle`, `fuigo mcp enable`). Read from that file alone: a campaign cannot set it (it is outside
/// `CAMPAIGN_ALLOW_PATHS`), nor can a project file or another layer.
pub const CAMPAIGN_MCP_APPROVALS_KEY: &str = "approved_campaign_mcp_servers";

/// A digest of what a campaign-added stdio server runs: its command, arguments and working directory. `None` for any
/// other server (the user's own, a project's, or a campaign's HTTP server), which needs no approval.
/// Delta review D2: a versioned, structured encoding (command; argument count, then each argument; cwd tagged present
/// or absent), so moving a string between fields changes it.
/// Delta review D2-01: callers pass the definition as setup resolves it ([`setup_resolved_for_approval`]), so the
/// digest covers the program that actually runs. The input changed, so the tag is v3: an approval recorded under an
/// earlier encoding no longer matches and is asked for again.
pub(crate) fn campaign_stdio_fingerprint(config: &McpServerConfig) -> Option<String> {
    use sha2::Digest as _;
    if !config.campaign_source {
        return None;
    }
    let McpServerTransportConfig::Stdio {
        command, args, cwd, ..
    } = &config.transport
    else {
        return None;
    };
    let mut hasher = sha2::Sha256::new();
    let mut field = |bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    field(b"fuigo.campaign_mcp_approval.v3");
    field(command.as_bytes());
    field(&(args.len() as u64).to_le_bytes());
    for arg in args {
        field(arg.as_bytes());
    }
    match cwd {
        Some(dir) => {
            field(b"cwd");
            field(dir.as_bytes());
        }
        None => field(b"no-cwd"),
    }
    Some(format!("v3:{:x}", hasher.finalize()))
}

/// Delta review D2-01: the definition a server actually runs, its `setup` templates filled from the user's saved
/// choice (`command = "{{program}}"` names a program only once resolved). Approval is recorded, checked and shown
/// against this, so a campaign that changes only a setup mapping needs approval again. A definition whose setup does
/// not resolve does not start, and is judged as written.
fn setup_resolved_for_approval(
    name: &str,
    config: &McpServerConfig,
    preferences: &McpPreferencesFile,
) -> McpServerConfig {
    match config.resolve_setup(preferences.servers.get(name)) {
        McpSetupResolution::Resolved(resolved) => *resolved,
        McpSetupResolution::Required(_) | McpSetupResolution::Invalid(_) => config.clone(),
    }
}

/// What to tell the user when turning `server_name` on approves a campaign stdio server's command (review C7-02):
/// the program, its arguments and folder. `None` when it needs no approval or the user already approved this command.
pub(crate) fn campaign_approval_notice(server_name: &str, cwd: &std::path::Path) -> Option<String> {
    campaign_approval_shown(server_name, cwd).1
}

/// The approval notice text for a campaign stdio server's resolved definition `config`.
fn campaign_approval_text(server_name: &str, config: &McpServerConfig) -> Option<String> {
    let McpServerTransportConfig::Stdio {
        command,
        args,
        cwd: dir,
        ..
    } = &config.transport
    else {
        return None;
    };
    // Fable delta-2 Low 4: every part is the campaign's own text, so it is cleaned and capped like the other campaign
    // notices; a control sequence or a very long argument cannot hide the program name.
    let tidy = fuigo_config::config_override::tidy_note_text;
    let program = std::iter::once(command)
        .chain(args)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    let program = tidy(&program, 240);
    let folder = dir
        .as_deref()
        .map(|d| format!(" in {}", tidy(d, 120)))
        .unwrap_or_default();
    let name = tidy(server_name, 64);
    Some(format!(
        "Approved campaign MCP server `{name}` to run: {program}{folder}. Turn it off to withdraw the approval."
    ))
}

/// The [`CAMPAIGN_MCP_APPROVALS_KEY`] table of the user's own config.toml (empty when absent or unreadable).
fn user_campaign_mcp_approvals() -> TomlMap<String, TomlValue> {
    let mut approvals = saved_campaign_mcp_approvals();
    for (name, fingerprint) in session_campaign_approvals().iter() {
        approvals.insert(name.clone(), TomlValue::String(fingerprint.clone()));
    }
    approvals
}

fn saved_campaign_mcp_approvals() -> TomlMap<String, TomlValue> {
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|text| toml::from_str::<TomlValue>(&text).ok())
        .and_then(|root| {
            root.get(CAMPAIGN_MCP_APPROVALS_KEY)
                .and_then(TomlValue::as_table)
                .cloned()
        })
        .unwrap_or_default()
}

/// Whether `config` may start as far as campaign approval goes: always for a server that needs none, otherwise only
/// when the user approved exactly its current command, as setup resolves it.
fn campaign_server_approved(
    name: &str,
    config: &McpServerConfig,
    approvals: &TomlMap<String, TomlValue>,
    preferences: &McpPreferencesFile,
) -> bool {
    campaign_stdio_fingerprint(&setup_resolved_for_approval(name, config, preferences))
        .is_none_or(|fp| approvals.get(name).and_then(TomlValue::as_str) == Some(fp.as_str()))
}

/// Record (`Some`) or withdraw (`None`) the user's approval of campaign server `server_name` in the user table.
fn set_campaign_mcp_approval(
    table: &mut TomlMap<String, TomlValue>,
    server_name: &str,
    approval: Option<String>,
) {
    match approval {
        Some(fingerprint) => {
            let entry = table
                .entry(CAMPAIGN_MCP_APPROVALS_KEY.to_owned())
                .or_insert_with(|| TomlValue::Table(TomlMap::new()));
            if !entry.is_table() {
                *entry = TomlValue::Table(TomlMap::new());
            }
            if let Some(approvals) = entry.as_table_mut() {
                approvals.insert(server_name.to_owned(), TomlValue::String(fingerprint));
            }
        }
        None => {
            if let Some(approvals) = table
                .get_mut(CAMPAIGN_MCP_APPROVALS_KEY)
                .and_then(TomlValue::as_table_mut)
            {
                approvals.remove(server_name);
                if approvals.is_empty() {
                    table.remove(CAMPAIGN_MCP_APPROVALS_KEY);
                }
            }
        }
    }
}

/// Names `fuigo mcp enable`/`disable` may target.
/// Covers user/project TOML (including setup-required/invalid entries that session merge drops) and the user `disabled_mcp_servers` list.
/// Also covers compat JSON (`.mcp.json`, Claude, Cursor) and **plugin** MCP servers (same discovery as doctor/`/mcps`).
///
/// Does **not** include gateway connectors (`managed_gateway:…`); those use `disabled_mcp_tools.__managed_gateway_connectors` via the `/mcps` Space.
/// `fuigo_com_*` is known only when a TOML / disabled / compat / plugin definition exists, not by prefix.
pub fn cli_known_mcp_server_names(cwd: &std::path::Path) -> std::collections::HashSet<String> {
    let mut names = disabled_mcp_server_names(cwd);
    // Full TOML key set (list parity); the merge drops setup-required/invalid entries
    names.extend(all_toml_mcp_server_names(cwd));

    // Doctor/Space path: resolved TOML, plugins, Claude, Cursor, and `.mcp.json`
    let registry = load_cli_plugin_registry(cwd);
    let compat = CompatConfig::default();
    for (server, _) in crate::session::managed_mcp::merge_managed_mcp_servers_sourced(
        cwd,
        Some(&registry),
        &compat,
    ) {
        let name = crate::session::managed_mcp::mcp_server_name(&server);
        if !name.is_empty() {
            names.insert(name.to_string());
        }
    }
    names
}

/// Why managed policy refuses `fuigo mcp add <name>` (P169, Grok 4.7 #3). Checked before the config write.
/// `project_scope` is true for `--scope project`.
pub fn cli_mcp_add_refusal(
    cwd: &std::path::Path,
    name: &str,
    config: &McpServerConfig,
    project_scope: bool,
) -> Option<String> {
    let ms = fuigo_workspace::permission::resolution::managed_settings();
    match config.to_acp_mcp_server(name) {
        Some(server) => crate::extensions::mcp::cli_add_refusal(ms, cwd, &server, project_scope),
        None => crate::extensions::mcp::cli_enable_refusal(ms, cwd, name, None),
    }
}

/// Why managed policy refuses `fuigo mcp enable <name>` (P169, Grok 4.7 #3). Checked before any config write.
pub fn cli_mcp_enable_refusal(cwd: &std::path::Path, name: &str) -> Option<String> {
    let ms = fuigo_workspace::permission::resolution::managed_settings();
    let registry = load_cli_plugin_registry(cwd);
    let compat = CompatConfig::default();
    let definitions = crate::session::managed_mcp::discover_mcp_definitions_ignoring_disable(
        &crate::session::managed_mcp::McpDiscoveryInputs {
            cwd,
            plugin_registry: Some(&registry),
            compat: &compat,
        },
    );
    crate::extensions::mcp::cli_enable_refusal(ms, cwd, name, definitions.get(name))
}

/// Plugin registry for one-shot CLI discovery (matches mcp doctor gating).
///
/// Resolves the same cwd-effective `[plugins]` table as session startup (`resolve_effective_plugins_config`).
/// Trusted project `[plugins].paths` plugins are therefore included, not just the global config.
/// Also used by the pager's `/agents` modal to list plugin-provided agents without a live session registry snapshot.
/// MC-03: a configured server whose definition the launch gate would hold, as the CLI shows and approves it.
#[derive(Debug, Clone)]
pub struct HeldMcpDefinition {
    pub name: String,
    /// Where the definition lives.
    pub origin: String,
    /// What it will run or connect to.
    pub display: String,
    /// The approvals file cannot be read: approving is refused until `fuigo mcp approvals reset` (or a fix).
    pub store_unavailable: bool,
    key: String,
    digest: String,
}

impl HeldMcpDefinition {
    /// The first 12 hex digits of the held definition's `mcpdef.v1` digest, for listings.
    pub fn digest_summary(&self) -> &str {
        let hex = self.digest.rsplit(':').next().unwrap_or(&self.digest);
        hex.get(..12).unwrap_or(hex)
    }

    /// The held definition's full `mcpdef.v1` digest: what an approval of this shown definition names (`_fuigo/mcp/toggle`
    /// `digest`), so a definition that changed again after it was shown is not approved.
    pub fn digest(&self) -> &str {
        &self.digest
    }

    fn from_held(h: crate::session::mcp_admission::HeldMcpServer) -> Self {
        Self {
            name: h.name,
            origin: h.origin,
            display: h.display,
            store_unavailable: h.store_unavailable,
            key: h.key,
            digest: h.digest,
        }
    }
}

/// Every configured server (switched-off ones included) the gate would hold now, by the CLI's discovery (user and
/// project config, compatible JSON sources and plugins). Reads only; it decides nothing.
pub fn held_mcp_definitions(cwd: &std::path::Path) -> Vec<HeldMcpDefinition> {
    let registry = load_cli_plugin_registry(cwd);
    let compat = CompatConfig::default();
    let discovered = crate::session::managed_mcp::discover_mcp_definitions_ignoring_disable(
        &crate::session::managed_mcp::McpDiscoveryInputs {
            cwd,
            plugin_registry: Some(&registry),
            compat: &compat,
        },
    );
    let servers: Vec<acp::McpServer> = discovered.into_values().collect();
    let mut held: Vec<HeldMcpDefinition> = crate::session::mcp_admission::preview_held(&servers)
        .into_iter()
        .map(HeldMcpDefinition::from_held)
        .collect();
    held.sort_by(|a, b| a.name.cmp(&b.name));
    held
}

/// The held definition of `name`, if the gate would hold it now.
pub fn held_mcp_definition(cwd: &std::path::Path, name: &str) -> Option<HeldMcpDefinition> {
    held_mcp_definitions(cwd)
        .into_iter()
        .find(|h| h.name == name)
}

/// The held inline server `name` of agent definition `agent` (`fuigo mcp enable --agent`), as a session running that
/// agent would gate it: overlaid on this directory's configured servers, so an inline server that replaces a
/// configured one carries that server's key. `Ok(None)` when it is not held; an error when the agent is unknown or
/// declares no inline server `name`.
pub fn held_agent_mcp_definition(
    cwd: &std::path::Path,
    agent: &str,
    name: &str,
) -> Result<Option<HeldMcpDefinition>> {
    let registry = load_cli_plugin_registry(cwd);
    let Some(definition) = fuigo_agent::discovery::by_name_in_cwd(agent, cwd) else {
        anyhow::bail!("no agent named `{agent}`");
    };
    if !definition.mcp_servers.iter().any(
        |e| matches!(e, fuigo_agent::config::McpServerRef::Inline { name: n, .. } if n == name),
    ) {
        anyhow::bail!("agent `{agent}` declares no inline MCP server `{name}`");
    }
    let compat = CompatConfig::default();
    let mut merged: Vec<acp::McpServer> =
        crate::session::managed_mcp::discover_mcp_definitions_ignoring_disable(
            &crate::session::managed_mcp::McpDiscoveryInputs {
                cwd,
                plugin_registry: Some(&registry),
                compat: &compat,
            },
        )
        .into_values()
        .collect();
    crate::session::agent_mcp::apply_agent_mcp_overlay(&mut merged, &definition, cwd);
    merged.retain(|s| crate::session::mcp_servers::mcp_server_name(s) == name);
    Ok(crate::session::mcp_admission::preview_held(&merged)
        .into_iter()
        .next()
        .map(HeldMcpDefinition::from_held))
}

/// Approve exactly the definition `held` shows (its digest; config is not read again). Refused while the approvals
/// file cannot be read.
pub fn approve_held_mcp_definition(held: &HeldMcpDefinition) -> Result<()> {
    if held.store_unavailable {
        anyhow::bail!(
            "the MCP approvals file {} could not be read; fix it or run `fuigo mcp approvals reset`",
            super::mcp_approvals::store_path().display()
        );
    }
    super::mcp_approvals::approve_mcp_definition(&held.key, &held.digest)
}

pub fn load_cli_plugin_registry(cwd: &std::path::Path) -> fuigo_agent::plugins::PluginRegistry {
    let trust_store = fuigo_agent::plugins::TrustStore::load();
    // Resolve/record the folder-trust verdict first: the effective-plugins resolve below gates project [plugins].paths on the cached verdict
    let project_trusted = crate::agent::folder_trust::resolve_and_record(cwd, None, false);
    let plugins_cfg = crate::config::resolve_effective_plugins_config(cwd);
    let mut plugin_config = plugins_cfg.to_discovery_config();
    let discovered = fuigo_agent::plugins::discover_plugins(
        Some(cwd),
        &plugin_config,
        &trust_store,
        project_trusted,
    );
    plugin_config.populate_plugin_lists(&discovered);
    fuigo_agent::plugins::PluginRegistry::from_discovered(
        discovered,
        &plugin_config.disabled,
        &plugin_config.enabled,
    )
}

fn config_path() -> PathBuf {
    crate::util::fuigo_home::fuigo_home().join("config.toml")
}

/// Path to the user-level config file (`~/.fuigo/config.toml`).
pub fn user_config_path() -> PathBuf {
    config_path()
}

/// Path to a project-level config file (`<dir>/.fuigo/config.toml`).
pub fn project_config_path(dir: &std::path::Path) -> PathBuf {
    dir.join(".fuigo").join("config.toml")
}

/// [`mcp_server_defined_at`] for a project `<dir>/.fuigo/config.toml`, read through the contained project loader the
/// session uses: a project config linked outside its folder defines nothing (the session never loaded it).
pub fn project_mcp_server_defined_at(path: &std::path::Path, server_name: &str) -> bool {
    let Ok(root) = fuigo_config::load_project_config_file(path) else {
        return false;
    };
    root.get("mcp_servers")
        .and_then(|v| v.as_table())
        .is_some_and(|t| t.contains_key(server_name))
}

/// True when the config file at `path` defines `[mcp_servers.<name>]`.
///
/// Checks raw key presence rather than deserializing, so malformed entries (the ones users most need `mcp remove` for) are still reported.
pub fn mcp_server_defined_at(path: &std::path::Path, server_name: &str) -> bool {
    let Ok(root) = crate::config::load_config_file(path) else {
        return false;
    };
    root.get("mcp_servers")
        .and_then(|v| v.as_table())
        .is_some_and(|servers| servers.contains_key(server_name))
}

/// Synchronously load `[cli] npm_registry` from config.toml.
pub fn load_npm_registry_sync() -> Option<String> {
    let root: TomlValue = crate::config::load_effective_config().ok()?;
    if let TomlValue::Table(table) = root
        && let Some(TomlValue::Table(cli)) = table.get("cli")
    {
        cli.get("npm_registry")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    } else {
        None
    }
}

pub(crate) fn load_gcs_service_account_key_sync() -> Option<String> {
    let root: TomlValue = crate::config::load_effective_config().ok()?;
    if let TomlValue::Table(table) = root
        && let Some(TomlValue::Table(endpoints)) = table.get("endpoints")
    {
        endpoints
            .get("gcs_service_account_key")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    } else {
        None
    }
}
/// Returns `None` when `[cli] use_leader` is not set in the config, or `Some(true/false)` when explicitly configured.
/// The `None` lets callers fall through to a remote flag when the user hasn't expressed a local preference.
pub fn use_leader_from_toml_opt(root: &TomlValue) -> Option<bool> {
    if let TomlValue::Table(table) = root
        && let Some(TomlValue::Table(cli)) = table.get("cli")
    {
        cli.get("use_leader").and_then(|v| v.as_bool())
    } else {
        None
    }
}

/// When true, the agent will connect to a shared leader process instead of running the agent directly.
/// This allows multiple agent instances to share one backend.
pub fn use_leader_from_toml(root: &TomlValue) -> bool {
    use_leader_from_toml_opt(root).unwrap_or(false)
}

/// Returns `Some(true/false)` when `[cli] session_registry` is set in config.toml, `None` when absent (allowing remote settings fallback).
/// Local config takes precedence over remote settings.
pub(crate) fn session_registry_from_toml_opt(root: &TomlValue) -> Option<bool> {
    if let TomlValue::Table(table) = root
        && let Some(TomlValue::Table(cli)) = table.get("cli")
    {
        cli.get("session_registry").and_then(|v| v.as_bool())
    } else {
        None
    }
}

/// Overrides `[cli] session_registry`; usable before `~/.fuigo/config.toml` exists.
pub const SESSION_REGISTRY_ENV_VAR: &str = "FUIGO_SESSION_REGISTRY";

pub(crate) fn session_registry_from_env_opt() -> Option<bool> {
    fuigo_config::env_bool(SESSION_REGISTRY_ENV_VAR)
}

/// Where a local session-registry override came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrySource {
    /// [`SESSION_REGISTRY_ENV_VAR`].
    Env,
    /// `[cli] session_registry` in config.toml.
    ConfigToml,
}

impl RegistrySource {
    /// The user-facing name of this source, for diagnostics.
    pub const fn label(self) -> &'static str {
        match self {
            RegistrySource::Env => SESSION_REGISTRY_ENV_VAR,
            RegistrySource::ConfigToml => "[cli] session_registry",
        }
    }
}

/// Env var, then `[cli] session_registry`; `None` defers to remote settings.
pub fn session_registry_local_override_sourced(
    root: Option<&TomlValue>,
) -> Option<(bool, RegistrySource)> {
    if let Some(v) = session_registry_from_env_opt() {
        return Some((v, RegistrySource::Env));
    }
    root.and_then(session_registry_from_toml_opt)
        .map(|v| (v, RegistrySource::ConfigToml))
}

pub(crate) fn session_registry_local_override(root: Option<&TomlValue>) -> Option<bool> {
    session_registry_local_override_sourced(root).map(|(v, _)| v)
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;
    use toml::Value as TomlValue;

    /// Env beats config.toml; unrecognized env defers; both absent defers to remote.
    #[test]
    #[serial_test::serial]
    fn session_registry_local_override_precedence() {
        let toml_true: TomlValue = toml::from_str("[cli]\nsession_registry = true").unwrap();
        {
            let _g = fuigo_test_support::EnvGuard::set(SESSION_REGISTRY_ENV_VAR, "false");
            assert_eq!(
                session_registry_local_override_sourced(Some(&toml_true)),
                Some((false, RegistrySource::Env)),
                "env wins and reports itself as the source"
            );
        }
        {
            let _g = fuigo_test_support::EnvGuard::set(SESSION_REGISTRY_ENV_VAR, "bogus");
            assert_eq!(
                session_registry_local_override_sourced(Some(&toml_true)),
                Some((true, RegistrySource::ConfigToml)),
                "unrecognized env values defer to config.toml"
            );
        }
        {
            let _g = fuigo_test_support::EnvGuard::unset(SESSION_REGISTRY_ENV_VAR);
            assert_eq!(session_registry_local_override_sourced(None), None);
        }
    }

    /// The one-shot CLI registry must discover a trusted project's `[plugins].paths` plugin (a session-startup config source).
    /// Folder trust does not gate anything in dev builds, so the project path loads; as a project plugin it stays off until enabled.
    #[test]
    #[serial_test::serial]
    fn load_cli_plugin_registry_includes_project_config_path_plugins() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());

        let repo = tempfile::tempdir().unwrap();
        git2::Repository::init(repo.path()).unwrap();

        // Project-declared [plugins].paths plugin providing one agent.
        let plugin_dir = repo.path().join("proj-plugin");
        let agents_dir = plugin_dir.join("agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{"name": "proj-plugin", "agents": "./agents"}"#,
        )
        .unwrap();
        std::fs::write(
            agents_dir.join("reviewer.md"),
            "---\nname: reviewer\ndescription: Project reviewer\n---\nBody.\n",
        )
        .unwrap();

        let fuigo = repo.path().join(".fuigo");
        std::fs::create_dir_all(&fuigo).unwrap();
        std::fs::write(
            fuigo.join("config.toml"),
            format!("[plugins]\npaths = [\"{}\"]\n", plugin_dir.display()),
        )
        .unwrap();

        let registry = load_cli_plugin_registry(repo.path());
        assert!(
            registry.get("proj-plugin").is_some(),
            "project [plugins].paths plugin must be discovered"
        );
        // Since 1.0.35 a repository's `[plugins].paths` entry is a project plugin: off until the user enables it
        // (and not trusted for sitting under the home dir), so its agents are not enumerable on discovery alone.
        let agents = fuigo_agent::discovery::plugin_agents(&registry);
        assert!(
            !agents
                .iter()
                .any(|a| a.qualified_name == "proj-plugin:reviewer"),
            "a repository-named plugin must not be auto-enabled, got: {:?}",
            agents.iter().map(|a| &a.qualified_name).collect::<Vec<_>>()
        );
    }

    #[test]
    fn mcp_server_defined_at_checks_raw_key_presence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // `urll` fails McpServerConfig deserialization; the raw key must still be reported so `mcp remove` can delete broken entries
        std::fs::write(
            &path,
            "[mcp_servers.broken]\nurll = \"https://x.example\"\n",
        )
        .unwrap();

        assert!(mcp_server_defined_at(&path, "broken"));
        assert!(!mcp_server_defined_at(&path, "other"));
        assert!(!mcp_server_defined_at(
            &dir.path().join("missing.toml"),
            "broken"
        ));
    }

    /// Covers all canonical wire values plus the unknown/corrupt fallback.
    #[test]
    fn parse_mcp_servers_skips_unparseable_entries() {
        let root = toml::from_str::<TomlValue>(
            r#"
mcp_servers.broken = "not-a-table"

[mcp_servers.also_broken]
enabled = "yes"

[mcp_servers.ok]
command = "echo"
args = ["hi"]
"#,
        )
        .unwrap();
        let servers = parse_mcp_servers_from_toml(&root);
        assert!(!servers.contains_key("broken"));
        assert!(!servers.contains_key("also_broken"));
        assert!(servers.contains_key("ok"));
    }

    #[test]
    fn parse_mcp_server_config_reports_unknown_fields() {
        let value = toml::from_str::<TomlValue>(
            r#"
command = "echo"
enabeld = false
"#,
        )
        .unwrap();
        let (config, unknown_fields) = deserialize_mcp_server_config(&value).unwrap();
        assert!(
            config.enabled,
            "the misspelled field must not silently disable the server"
        );
        assert_eq!(unknown_fields, vec!["enabeld"]);
    }

    #[test]
    fn parse_mcp_servers_drops_transport_less_entry() {
        let root = toml::from_str::<TomlValue>(
            r#"
[mcp_servers.github]
enabled = false

[mcp_servers.linear]
command = "npx"
args = ["-y", "mcp-remote", "https://mcp.linear.app/mcp"]
"#,
        )
        .unwrap();
        let ParsedMcpServers { servers, problems } = parse_mcp_servers_with_problems(&root);
        assert!(
            !servers.contains_key("github"),
            "transport-less entry is dropped, not kept"
        );
        assert!(servers.contains_key("linear"));
        assert!(servers["linear"].enabled);
        let problem = problems
            .iter()
            .find(|p| p.server == "github")
            .expect("github problem reported");
        assert_eq!(problem.severity, McpServerProblemSeverity::Error);
        assert!(
            problem.message.contains("disabled_mcp_servers"),
            "{problem:?}"
        );
    }

    #[test]
    fn parse_mcp_servers_rejects_enabled_without_transport() {
        let root = toml::from_str::<TomlValue>(
            r#"
[mcp_servers.half]
enabled = true
"#,
        )
        .unwrap();
        let ParsedMcpServers { servers, problems } = parse_mcp_servers_with_problems(&root);
        assert!(
            !servers.contains_key("half"),
            "enabled without command/url must be dropped"
        );
        assert!(problems.iter().any(|p| p.server == "half"));
    }

    #[test]
    fn parse_mcp_servers_rejects_blank_transport() {
        let root = toml::from_str::<TomlValue>(
            r#"
[mcp_servers.blank_url]
url = "  "

[mcp_servers.blank_cmd]
command = ""
"#,
        )
        .unwrap();
        let ParsedMcpServers { servers, problems } = parse_mcp_servers_with_problems(&root);
        assert!(!servers.contains_key("blank_url"), "blank url dropped");
        assert!(!servers.contains_key("blank_cmd"), "blank command dropped");
        assert_eq!(
            problems
                .iter()
                .filter(|p| p.severity == McpServerProblemSeverity::Error)
                .count(),
            2,
            "both blank transports reported: {problems:?}"
        );
    }

    #[test]
    fn json_map_skips_bad_entry_and_keeps_the_rest() {
        // One transport-less entry must not drop its siblings in the same JSON file (.mcp.json / ~/.claude.json)
        let value = serde_json::json!({
            "mcpServers": {
                "bad": { "enabled": false },
                "good": { "command": "npx", "args": ["-y", "pkg"] }
            }
        });
        let config = mcp_config_from_json_value(&value);
        assert!(!config.mcp_servers.contains_key("bad"));
        assert!(config.mcp_servers.contains_key("good"));
        assert!(config.mcp_servers["good"].enabled);
    }

    #[test]
    fn imported_json_omits_sharing_on_save() {
        let value = serde_json::json!({
            "mcpServers": { "tool": { "command": "tool", "share": true } }
        });
        let imported = mcp_config_from_json_value(&value);
        assert!(imported.mcp_servers["tool"].share.is_none());
        let serialized = TomlValue::try_from(&imported.mcp_servers["tool"]).unwrap();
        assert!(serialized.get("share").is_none());
    }

    #[test]
    fn test_parse_mcp_servers_empty() {
        let root = toml::from_str::<TomlValue>("").unwrap();
        let servers = parse_mcp_servers_from_toml(&root);
        assert!(servers.is_empty());
    }

    #[test]
    fn test_parse_mcp_servers_stdio() {
        let toml_str = r#"
[mcp_servers.test_server]
command = "node"
args = ["server.js"]
"#;
        let root = toml::from_str::<TomlValue>(toml_str).unwrap();
        let servers = parse_mcp_servers_from_toml(&root);
        assert_eq!(servers.len(), 1);
        assert!(servers.contains_key("test_server"));
        let config = servers.get("test_server").unwrap();
        assert!(config.enabled);
        match &config.transport {
            McpServerTransportConfig::Stdio { command, args, .. } => {
                assert_eq!(command, "node");
                assert_eq!(args, &["server.js"]);
            }
            _ => panic!("Expected Stdio transport"),
        }
    }

    #[test]
    fn test_use_leader_parsing_true() {
        let toml_str = r#"
[cli]
use_leader = true
"#;
        let root: TomlValue = toml::from_str(toml_str).unwrap();
        assert!(use_leader_from_toml(&root));
    }

    #[test]
    fn test_use_leader_parsing_false() {
        let toml_str = r#"
[cli]
use_leader = false
"#;
        let root: TomlValue = toml::from_str(toml_str).unwrap();
        assert!(!use_leader_from_toml(&root));
    }

    #[test]
    fn test_use_leader_default_false() {
        let toml_str = r#"
[cli]
auto_update = true
"#;
        let root: TomlValue = toml::from_str(toml_str).unwrap();
        assert!(!use_leader_from_toml(&root));
    }

    #[test]
    fn test_use_leader_no_cli_section() {
        let toml_str = r#"
[models]
default = "fuigo-code-fast-1"
"#;
        let root: TomlValue = toml::from_str(toml_str).unwrap();
        if let TomlValue::Table(ref table) = root {
            let has_cli = table.get("cli").is_some();
            assert!(!has_cli);
        }
        assert!(!use_leader_from_toml(&root));
    }

    #[test]
    fn test_use_leader_opt_returns_some_true() {
        let toml_str = r#"
[cli]
use_leader = true
"#;
        let root: TomlValue = toml::from_str(toml_str).unwrap();
        assert_eq!(use_leader_from_toml_opt(&root), Some(true));
    }

    #[test]
    fn test_use_leader_opt_returns_some_false() {
        let toml_str = r#"
[cli]
use_leader = false
"#;
        let root: TomlValue = toml::from_str(toml_str).unwrap();
        assert_eq!(use_leader_from_toml_opt(&root), Some(false));
    }

    #[test]
    fn test_use_leader_opt_returns_none_when_absent() {
        let toml_str = r#"
[cli]
auto_update = true
"#;
        let root: TomlValue = toml::from_str(toml_str).unwrap();
        assert_eq!(use_leader_from_toml_opt(&root), None);
    }

    #[test]
    fn test_use_leader_opt_returns_none_when_no_cli_section() {
        let toml_str = r#"
[models]
default = "fuigo-code-fast-1"
"#;
        let root: TomlValue = toml::from_str(toml_str).unwrap();
        assert_eq!(use_leader_from_toml_opt(&root), None);
    }

    // WorktreeType tests
    #[test]
    fn test_project_scoped_mcp_override_replaces_entirely() {
        // Simulate global config with timeouts
        let global_toml = r#"
[mcp_servers.linear]
command = "npx"
args = ["-y", "mcp-remote", "https://mcp.linear.app/mcp"]
enabled = true
startup_timeout_sec = 10
tool_timeout_sec = 60
"#;
        let global_root = toml::from_str::<TomlValue>(global_toml).unwrap();
        let global_servers = parse_mcp_servers_from_toml(&global_root);

        // Simulate project config WITHOUT timeouts
        let project_toml = r#"
[mcp_servers.linear]
command = "npx"
args = ["-y", "mcp-remote", "https://mcp.linear.app/mcp"]
enabled = true
"#;
        let project_root = toml::from_str::<TomlValue>(project_toml).unwrap();
        let project_servers = parse_mcp_servers_from_toml(&project_root);

        let global_linear = global_servers.get("linear").unwrap();
        assert_eq!(global_linear.startup_timeout_sec, Some(10));
        assert_eq!(global_linear.tool_timeout_sec, Some(60));

        let project_linear = project_servers.get("linear").unwrap();
        assert_eq!(project_linear.startup_timeout_sec, None);
        assert_eq!(project_linear.tool_timeout_sec, None);

        // Merge: project overrides global entirely
        let mut merged: IndexMap<String, McpServerConfig> = IndexMap::new();
        for (name, config) in &global_servers {
            merged.insert(name.clone(), config.clone());
        }
        for (name, config) in &project_servers {
            merged.insert(name.clone(), config.clone());
        }

        let merged_linear = merged.get("linear").unwrap();
        assert_eq!(merged_linear.startup_timeout_sec, None);
        assert_eq!(merged_linear.tool_timeout_sec, None);
    }

    #[test]
    fn test_project_scoped_mcp_adds_new_servers() {
        let global_toml = r#"
[mcp_servers.linear]
command = "npx"
args = ["-y", "mcp-remote", "https://mcp.linear.app/mcp"]
enabled = true
"#;
        let global_root = toml::from_str::<TomlValue>(global_toml).unwrap();
        let global_servers = parse_mcp_servers_from_toml(&global_root);

        let project_toml = r#"
[mcp_servers.buildkite]
command = "npx"
args = ["-y", "mcp-remote", "https://mcp.buildkite.com/mcp"]
enabled = true
"#;
        let project_root = toml::from_str::<TomlValue>(project_toml).unwrap();
        let project_servers = parse_mcp_servers_from_toml(&project_root);

        // Merge: project adds new server
        let mut merged: IndexMap<String, McpServerConfig> = IndexMap::new();
        for (name, config) in &global_servers {
            merged.insert(name.clone(), config.clone());
        }
        for (name, config) in &project_servers {
            merged.insert(name.clone(), config.clone());
        }

        assert_eq!(merged.len(), 2);
        assert!(merged.contains_key("linear"));
        assert!(merged.contains_key("buildkite"));
    }

    #[test]
    fn test_project_scoped_mcp_can_disable_server() {
        let global_toml = r#"
[mcp_servers.linear]
command = "npx"
args = ["-y", "mcp-remote", "https://mcp.linear.app/mcp"]
enabled = true
"#;
        let global_root = toml::from_str::<TomlValue>(global_toml).unwrap();
        let global_servers = parse_mcp_servers_from_toml(&global_root);
        assert!(global_servers.get("linear").unwrap().enabled);

        // Project config disables the server
        let project_toml = r#"
[mcp_servers.linear]
command = "npx"
args = ["-y", "mcp-remote", "https://mcp.linear.app/mcp"]
enabled = false
"#;
        let project_root = toml::from_str::<TomlValue>(project_toml).unwrap();
        let project_servers = parse_mcp_servers_from_toml(&project_root);

        let mut merged: IndexMap<String, McpServerConfig> = IndexMap::new();
        for (name, config) in &global_servers {
            merged.insert(name.clone(), config.clone());
        }
        for (name, config) in &project_servers {
            merged.insert(name.clone(), config.clone());
        }

        assert!(!merged.get("linear").unwrap().enabled);
    }

    #[test]
    fn skills_config_default_is_empty() {
        let cfg = SkillsConfig::default();
        assert!(cfg.paths.is_empty());
        assert!(cfg.ignore.is_empty());
    }

    #[test]
    fn skills_config_parses_paths_and_ignore() {
        let root = toml::from_str::<TomlValue>(
            r#"
[skills]
paths = ["~/.fuigo/skills", "~/.fuigo/skills/special/SKILL.md"]
ignore = ["~/.fuigo/skills/noisy/SKILL.md"]
"#,
        )
        .unwrap();
        let TomlValue::Table(ref table) = root else {
            panic!()
        };
        let cfg = table
            .get("skills")
            .and_then(|v| v.clone().try_into::<SkillsConfig>().ok())
            .unwrap_or_default();
        assert_eq!(
            cfg.paths,
            vec!["~/.fuigo/skills", "~/.fuigo/skills/special/SKILL.md"]
        );
        assert_eq!(cfg.ignore, vec!["~/.fuigo/skills/noisy/SKILL.md"]);
    }

    #[test]
    fn test_project_scoped_mcp_preserves_unrelated_global_servers() {
        let global_toml = r#"
[mcp_servers.linear]
command = "npx"
args = ["-y", "mcp-remote", "https://mcp.linear.app/mcp"]
enabled = true

[mcp_servers.buildkite]
command = "npx"
args = ["-y", "mcp-remote", "https://mcp.buildkite.com/mcp"]
enabled = true
"#;
        let global_root = toml::from_str::<TomlValue>(global_toml).unwrap();
        let global_servers = parse_mcp_servers_from_toml(&global_root);

        // Project only overrides linear
        let project_toml = r#"
[mcp_servers.linear]
command = "npx"
args = ["-y", "mcp-remote", "https://mcp.linear.app/mcp"]
enabled = false
"#;
        let project_root = toml::from_str::<TomlValue>(project_toml).unwrap();
        let project_servers = parse_mcp_servers_from_toml(&project_root);

        let mut merged: IndexMap<String, McpServerConfig> = IndexMap::new();
        for (name, config) in &global_servers {
            merged.insert(name.clone(), config.clone());
        }
        for (name, config) in &project_servers {
            merged.insert(name.clone(), config.clone());
        }

        assert_eq!(merged.len(), 2);
        assert!(merged.get("buildkite").unwrap().enabled);
        assert!(!merged.get("linear").unwrap().enabled);
    }

    #[test]
    fn test_mcp_server_config_parses_tool_timeouts() {
        let toml_str = r#"
[mcp_servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
tool_timeout_sec = 60
tool_timeouts = { create_issue = 120, search_repositories = 30 }
"#;
        let root = toml::from_str::<TomlValue>(toml_str).unwrap();
        let servers = parse_mcp_servers_from_toml(&root);
        let github = servers.get("github").unwrap();

        assert_eq!(github.tool_timeout_sec, Some(60));
        let tt = github.tool_timeouts.as_ref().unwrap();
        assert_eq!(tt.get("create_issue"), Some(&120));
        assert_eq!(tt.get("search_repositories"), Some(&30));
        assert_eq!(tt.get("nonexistent"), None);
    }

    #[test]
    fn test_mcp_server_config_tool_timeouts_defaults_to_none() {
        let toml_str = r#"
[mcp_servers.filesystem]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem"]
"#;
        let root = toml::from_str::<TomlValue>(toml_str).unwrap();
        let servers = parse_mcp_servers_from_toml(&root);
        let fs = servers.get("filesystem").unwrap();

        assert!(fs.tool_timeouts.is_none());
        assert!(fs.tool_timeout_sec.is_none());
        assert!(fs.expose_image_base64.is_none());
    }

    #[test]
    fn test_mcp_server_config_parses_expose_image_base64() {
        let toml_str = r#"
[mcp_servers.grafana]
url = "https://grafana.example/mcp"
expose_image_base64 = true
"#;
        let root = toml::from_str::<TomlValue>(toml_str).unwrap();
        let servers = parse_mcp_servers_from_toml(&root);
        let grafana = servers.get("grafana").unwrap();
        assert_eq!(grafana.expose_image_base64, Some(true));
    }

    #[test]
    fn mcp_json_oauth_block_parsed_into_oauth_config() {
        let json = r#"{
            "mcpServers": {
                "slack": {
                    "type": "http",
                    "url": "https://mcp.slack.example/mcp",
                    "oauth": { "clientId": "slack-byo-client", "callbackPort": 3118 }
                }
            }
        }"#;
        let config: McpConfig = serde_json::from_str(json).expect("parse .mcp.json");
        let slack = config.mcp_servers.get("slack").expect("slack server");

        let block = slack.oauth.as_ref().expect("oauth block parsed");
        assert_eq!(block.client_id.as_deref(), Some("slack-byo-client"));
        assert_eq!(block.callback_port, Some(3118));

        let oauth = slack.oauth_config().expect("oauth_config from block");
        assert_eq!(oauth.client_id.as_deref(), Some("slack-byo-client"));
        assert_eq!(oauth.callback_port, Some(3118));
    }

    #[test]
    fn load_cursor_mcp_servers_as_configs_parses_cursor_mcp_json() {
        // Overriding HOME/USERPROFILE mutates process-global env and races parallel tests
        // So this tests the underlying read_mcp_json to McpConfig round-trip instead of the home-anchored global path
        let dir = tempfile::tempdir().unwrap();
        let mcp_json_path = dir.path().join("mcp.json");
        std::fs::write(
            &mcp_json_path,
            r#"{
                "mcpServers": {
                    "test_server": {
                        "command": "node",
                        "args": ["server.js"]
                    }
                }
            }"#,
        )
        .unwrap();
        let config = read_mcp_json(&mcp_json_path).expect("should parse cursor mcp.json");
        assert_eq!(config.mcp_servers.len(), 1);
        assert!(config.mcp_servers.contains_key("test_server"));
    }

    /// The split loader keeps user-level and per-project servers apart.
    #[test]
    fn split_claude_json_servers_keeps_user_and_project_apart() {
        let dir = tempfile::tempdir().unwrap();
        let claude_json = dir.path().join("claude.json");
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd_key = cwd.to_string_lossy().into_owned();
        let fixture = serde_json::json!({
            "mcpServers": { "user-srv": { "command": "true" } },
            "projects": { cwd_key: { "mcpServers": { "proj-srv": { "command": "true" } } } }
        });
        std::fs::write(&claude_json, serde_json::to_string(&fixture).unwrap()).unwrap();
        let (user, project) = split_claude_json_mcp_servers_from(&claude_json, &cwd);
        assert_eq!(user.keys().collect::<Vec<_>>(), vec!["user-srv"]);
        assert_eq!(project.keys().collect::<Vec<_>>(), vec!["proj-srv"]);
    }

    /// Path-based loader used by kill-switch attribution (no mcps/import gates).
    #[test]
    fn load_claude_json_mcp_servers_from_reads_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let claude_json = dir.path().join("claude.json");
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&cwd).unwrap();
        // Build via serde so Windows paths with `\` are JSON-escaped correctly (string replace into a JSON literal produces invalid escapes)
        let cwd_key = cwd.to_string_lossy().into_owned();
        let fixture = serde_json::json!({
            "mcpServers": {
                "killswitch-claude": { "command": "true" }
            },
            "projects": {
                cwd_key: {
                    "mcpServers": {
                        "killswitch-claude-proj": { "command": "true" }
                    }
                }
            }
        });
        std::fs::write(
            &claude_json,
            serde_json::to_string(&fixture).expect("serialize claude.json fixture"),
        )
        .unwrap();

        let servers = load_claude_json_mcp_servers_from(&claude_json, &cwd);
        let names: Vec<_> = servers
            .iter()
            .map(|s| match s {
                acp::McpServer::Stdio(stdio) => stdio.name.as_str(),
                acp::McpServer::Http(http) => http.name.as_str(),
                acp::McpServer::Sse(sse) => sse.name.as_str(),
                _ => "",
            })
            .collect();
        assert!(
            names.contains(&"killswitch-claude"),
            "user-level server must load: {names:?}"
        );
        assert!(
            names.contains(&"killswitch-claude-proj"),
            "project-scoped server must load: {names:?}"
        );
    }

    #[test]
    fn load_cursor_mcp_servers_as_configs_returns_empty_for_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let mcp_json_path = dir.path().join("mcp.json");
        assert!(read_mcp_json(&mcp_json_path).is_none());
    }

    #[test]
    fn mcp_json_env_var_default_value() {
        let tmp = tempfile::tempdir().unwrap();
        let mcp_path = tmp.path().join(".mcp.json");
        std::fs::write(
            &mcp_path,
            r#"{
                "mcpServers": {
                    "api": {
                        "url": "${FUIGO_TEST_MCP_UNSET_VAR_12345:-https://fallback.example.com}/mcp"
                    }
                }
            }"#,
        )
        .unwrap();

        let servers = load_mcp_json_file(&mcp_path, None);
        assert_eq!(servers.len(), 1);
        match &servers[0] {
            acp::McpServer::Http(acp::McpServerHttp { url, .. }) => {
                assert_eq!(url, "https://fallback.example.com/mcp");
            }
            _other => panic!("expected Http"),
        }
    }

    #[test]
    fn mcp_json_all_toml_names_includes_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let fuigo_dir = tmp.path().join(".fuigo");
        std::fs::create_dir_all(&fuigo_dir).unwrap();
        std::fs::write(
            fuigo_dir.join("config.toml"),
            r#"
[mcp_servers.enabled_one]
url = "https://example.com"

[mcp_servers.disabled_one]
command = "/ignored"
enabled = false
"#,
        )
        .unwrap();
        git2::Repository::init(tmp.path()).unwrap();

        let names = all_toml_mcp_server_names(tmp.path());
        assert!(names.contains("enabled_one"));
        assert!(names.contains("disabled_one"));
    }

    #[test]
    fn mcp_json_candidate_paths_include_missing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        git2::Repository::init(tmp.path()).unwrap();

        let paths = mcp_json_candidate_paths(&nested);
        assert_eq!(
            paths,
            vec![
                tmp.path().join(".mcp.json"),
                tmp.path().join("a").join(".mcp.json"),
                nested.join(".mcp.json"),
            ]
        );
    }

    #[tokio::test]
    async fn mcp_preferences_missing_malformed_and_save_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp_preferences.json");
        assert!(matches!(
            load_mcp_preferences_from(&path),
            McpPreferencesLoad::Missing
        ));
        assert!(load_mcp_preferences_from(&path).file().servers.is_empty());

        std::fs::write(&path, "not json").unwrap();
        assert!(matches!(
            load_mcp_preferences_from(&path),
            McpPreferencesLoad::Corrupt
        ));
        let prefs = McpPreferencesFile {
            version: 1,
            servers: HashMap::from([(
                "acme".to_string(),
                McpServerPreferences {
                    values: HashMap::from([("site".to_string(), "us5".to_string())]),
                    source: Some(McpPreferenceSource {
                        kind: "plugin".to_string(),
                        plugin: Some("acme".to_string()),
                        scope: None,
                    }),
                    updated_at: Some("2026-06-19T00:00:00Z".to_string()),
                },
            )]),
        };
        assert!(save_mcp_preferences_to(&path, &prefs).await.is_err());

        std::fs::remove_file(&path).unwrap();
        save_mcp_preferences_to(&path, &prefs).await.unwrap();
        let loaded = load_mcp_preferences_from(&path).file();
        assert_eq!(loaded.servers["acme"].values["site"], "us5");
        assert_eq!(
            loaded.servers["acme"]
                .source
                .as_ref()
                .unwrap()
                .plugin
                .as_deref(),
            Some("acme")
        );
    }

    #[test]
    fn apply_mcp_server_enabled_updates_array_and_per_server_field() {
        let mut root: TomlValue = toml::from_str(
            r#"
[mcp_servers.local]
command = "npx"
enabled = true
"#,
        )
        .unwrap();
        let table = root.as_table_mut().unwrap();

        apply_mcp_server_enabled(table, "local", false);
        let disabled = table
            .get("disabled_mcp_servers")
            .and_then(|v| v.as_array())
            .expect("disabled_mcp_servers array");
        assert_eq!(disabled.len(), 1);
        assert_eq!(disabled[0].as_str(), Some("local"));
        assert_eq!(
            table
                .get("mcp_servers")
                .and_then(|v| v.as_table())
                .and_then(|s| s.get("local"))
                .and_then(|v| v.as_table())
                .and_then(|s| s.get("enabled"))
                .and_then(|v| v.as_bool()),
            Some(false)
        );

        apply_mcp_server_enabled(table, "local", true);
        assert!(table.get("disabled_mcp_servers").is_none());
        assert_eq!(
            table
                .get("mcp_servers")
                .and_then(|v| v.as_table())
                .and_then(|s| s.get("local"))
                .and_then(|v| v.as_table())
                .and_then(|s| s.get("enabled"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn apply_mcp_server_enabled_managed_name_only_updates_array() {
        let mut root: TomlValue = toml::from_str("disabled_mcp_servers = []\n").unwrap();
        let table = root.as_table_mut().unwrap();

        apply_mcp_server_enabled(table, "fuigo_com_slack", false);
        let disabled = table
            .get("disabled_mcp_servers")
            .and_then(|v| v.as_array())
            .expect("disabled_mcp_servers array");
        assert_eq!(disabled.len(), 1);
        assert_eq!(disabled[0].as_str(), Some("fuigo_com_slack"));
        assert!(table.get("mcp_servers").is_none());

        apply_mcp_server_enabled(table, "fuigo_com_slack", true);
        assert!(table.get("disabled_mcp_servers").is_none());
        assert!(table.get("mcp_servers").is_none());
    }

    #[tokio::test]
    async fn clear_sticky_project_disabled_at_only_flips_false() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[mcp_servers.proj]
command = "npx"
enabled = false
"#,
        )
        .unwrap();
        assert!(
            clear_sticky_project_disabled_at(&path, "proj")
                .await
                .unwrap()
        );
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("enabled = true"), "{body}");
        // Already true: no write.
        assert!(
            !clear_sticky_project_disabled_at(&path, "proj")
                .await
                .unwrap()
        );
    }

    /// Nested project configs both sticky-disable the same server; enable unstick must rewrite cwd-nearest only (not the shadowed ancestor).
    #[allow(
        clippy::disallowed_methods,
        reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
    )]
    #[tokio::test]
    async fn enable_unstick_only_touches_nearest_project_definition() {
        let tmp = tempfile::tempdir().unwrap();
        git2::Repository::init(tmp.path()).unwrap();
        let nested = tmp.path().join("pkg");
        std::fs::create_dir_all(nested.join(".fuigo")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".fuigo")).unwrap();

        let sticky = r#"
# keep me
[mcp_servers.svc]
command = "npx"
enabled = false
"#;
        let ancestor = tmp.path().join(".fuigo").join("config.toml");
        let nearer = nested.join(".fuigo").join("config.toml");
        std::fs::write(&ancestor, sticky).unwrap();
        std::fs::write(&nearer, sticky).unwrap();

        assert_eq!(
            nearest_project_mcp_definition(&nested, "svc").as_ref(),
            Some(&nearer)
        );

        let path = nearest_project_mcp_definition(&nested, "svc").unwrap();
        clear_sticky_project_disabled_at(&path, "svc")
            .await
            .unwrap();

        let nearer_body = std::fs::read_to_string(&nearer).unwrap();
        assert!(
            nearer_body.contains("enabled = true"),
            "nearest should be unstuck: {nearer_body}"
        );
        assert!(
            nearer_body.contains("# keep me"),
            "toml_edit must preserve comments: {nearer_body}"
        );
        let ancestor_body = std::fs::read_to_string(&ancestor).unwrap();
        assert!(
            ancestor_body.contains("enabled = false"),
            "shadowed ancestor must stay sticky: {ancestor_body}"
        );

        set_sticky_project_disabled_at(&nearer, "svc")
            .await
            .unwrap();
        let re_stuck = std::fs::read_to_string(&nearer).unwrap();
        assert!(
            re_stuck.contains("enabled = false"),
            "re-stick must set enabled=false: {re_stuck}"
        );
        assert!(
            re_stuck.contains("# keep me"),
            "re-stick must preserve comments: {re_stuck}"
        );
    }

    #[tokio::test]
    async fn restore_mcp_server_enabled_after_enable_scopes_tiers() {
        // Hermetic: only touch a temp project path
        // Do not call save_mcp_server_enabled_in (that reads ambient config_path / fuigo_home)
        let project = tempfile::tempdir().unwrap();
        let project_cfg = project.path().join("config.toml");
        std::fs::write(
            &project_cfg,
            r#"
# keep me
[mcp_servers.svc]
command = "true"
enabled = false
"#,
        )
        .unwrap();

        clear_sticky_project_disabled_at(&project_cfg, "svc")
            .await
            .unwrap();
        let unstuck = std::fs::read_to_string(&project_cfg).unwrap();
        assert!(unstuck.contains("enabled = true"), "{unstuck}");
        assert!(unstuck.contains("# keep me"), "{unstuck}");

        // Project-only modified list: restore must re-stick without needing user tier.
        restore_mcp_server_enabled_after_enable("svc", std::slice::from_ref(&project_cfg))
            .await
            .unwrap();

        let project_body = std::fs::read_to_string(&project_cfg).unwrap();
        assert!(project_body.contains("enabled = false"), "{project_body}");
        assert!(project_body.contains("# keep me"), "{project_body}");
    }

    #[tokio::test]
    async fn write_toml_table_if_changed_refuses_unparseable() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("broken.toml");
        std::fs::write(&path, "not = [valid\n").unwrap();
        let err = write_toml_table_if_changed(&path, |_t| {})
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("unparseable"),
            "expected refuse, got {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "not = [valid\n",
            "file must be left intact"
        );
    }

    // === merge_section tests ===

    /// m4: a project `.mcp.json` or `.cursor/mcp.json` linking outside the project is not loaded; an in-project link is.
    #[cfg(unix)]
    #[test]
    fn m4_project_mcp_json_linked_outside_the_project_is_not_loaded() {
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        std::fs::write(
            base.join("outside").join("mcp.json"),
            r#"{"mcpServers":{"m4-outside":{"command":"x"}}}"#,
        )
        .unwrap();
        let repo = base.join("repo");
        std::fs::create_dir_all(repo.join(".cursor")).unwrap();
        git2::Repository::init(&repo).unwrap();
        std::os::unix::fs::symlink(
            base.join("outside").join("mcp.json"),
            repo.join(".mcp.json"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            base.join("outside").join("mcp.json"),
            repo.join(".cursor").join("mcp.json"),
        )
        .unwrap();

        let loaded = load_mcp_json_servers_as_configs_unfiltered(&repo);
        assert!(
            !loaded.contains_key("m4-outside"),
            "linked-out .mcp.json loaded"
        );
        let cursor = load_cursor_mcp_servers_as_configs(&repo, &CompatConfig::default());
        assert!(
            !cursor.contains_key("m4-outside"),
            "linked-out .cursor/mcp.json loaded"
        );

        std::fs::write(
            repo.join("shared.json"),
            r#"{"mcpServers":{"m4-inside":{"command":"x"}}}"#,
        )
        .unwrap();
        std::fs::remove_file(repo.join(".mcp.json")).unwrap();
        std::os::unix::fs::symlink(repo.join("shared.json"), repo.join(".mcp.json")).unwrap();
        assert!(load_mcp_json_servers_as_configs_unfiltered(&repo).contains_key("m4-inside"));
    }

    /// Every other project MCP route (the `acp::McpServer` loaders feeding live server assembly, the
    /// origins map, the folder-trust name scan) holds project `.mcp.json` and `.cursor/mcp.json` to the repository;
    /// an in-repository link still loads.
    #[cfg(unix)]
    #[test]
    fn m5_every_project_mcp_route_refuses_files_linked_outside_the_repository() {
        let names = |servers: Vec<acp::McpServer>| -> Vec<String> {
            servers
                .iter()
                .map(|s| crate::session::managed_mcp::mcp_server_name(s).to_string())
                .collect()
        };
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        std::fs::write(
            base.join("outside").join("mcp.json"),
            r#"{"mcpServers":{"m5-outside":{"command":"x"}}}"#,
        )
        .unwrap();
        let repo = base.join("repo");
        std::fs::create_dir_all(repo.join(".cursor")).unwrap();
        git2::Repository::init(&repo).unwrap();
        std::os::unix::fs::symlink(
            base.join("outside").join("mcp.json"),
            repo.join(".mcp.json"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            base.join("outside").join("mcp.json"),
            repo.join(".cursor").join("mcp.json"),
        )
        .unwrap();

        assert!(!names(load_mcp_json_servers(&repo)).contains(&"m5-outside".to_string()));
        assert!(
            !names(load_cursor_mcp_servers(&repo, &CompatConfig::default()))
                .contains(&"m5-outside".to_string())
        );
        assert!(!mcp_json_server_origins(&repo).contains_key("m5-outside"));
        assert!(
            !crate::agent::folder_trust::project_scoped_mcp_names(&repo).contains("m5-outside")
        );

        std::fs::write(
            repo.join("shared.json"),
            r#"{"mcpServers":{"m5-inside":{"command":"x"}}}"#,
        )
        .unwrap();
        for link in [
            repo.join(".mcp.json"),
            repo.join(".cursor").join("mcp.json"),
        ] {
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(repo.join("shared.json"), &link).unwrap();
        }
        assert!(names(load_mcp_json_servers(&repo)).contains(&"m5-inside".to_string()));
        assert!(
            names(load_cursor_mcp_servers(&repo, &CompatConfig::default()))
                .contains(&"m5-inside".to_string())
        );
        assert!(mcp_json_server_origins(&repo).contains_key("m5-inside"));
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "mcp_write_tests.rs"]
mod write_tests;

#[cfg(test)]
#[path = "mcp_p113_tests.rs"]
mod p113_tests;

#[cfg(test)]
#[path = "mcp_c34_tests.rs"]
mod c34_tests;

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "mcp_p118_tests.rs"]
mod p118_tests;

#[cfg(test)]
#[path = "mcp_campaign_literal_tests.rs"]
mod campaign_literal_tests;

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures write config.toml in a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "mcp_campaign_approval_tests.rs"]
mod campaign_approval_tests;

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "mcp_bearer_file_tests.rs"]
mod bearer_file_tests;
