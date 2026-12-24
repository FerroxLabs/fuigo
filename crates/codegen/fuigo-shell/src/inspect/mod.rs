//! `fuigo inspect`: configuration introspection.
//!
//! Shows everything Fuigo discovers in the current directory.
//! That covers project instructions, permissions, hooks, skills, agents, plugins, MCP servers, LSP config, and config.toml sources.
//! Supports `--json` for machine output.

mod compat;

pub use compat::{CompatEntryStatus, CompatSource, ExternalCompatEntry, ExternalCompatReport};
use compat::{
    derive_vendor, instruction_compat_status, resolve_inspect_compat, vendor_compat_status,
    vendor_tag,
};

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::auth::ForceLoginTeam;
use fuigo_tools::types::config_source::ConfigSource;
use fuigo_tools::util::truncate::estimate_tokens;

const TREE: &str = "\u{2514}";

/// Coarse scope label for project instructions and plugin entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Project,
    User,
    Global,
    Plugin,
    Builtin,
    Cli,
    Config,
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Project => "project",
            Self::User => "user",
            Self::Global => "global",
            Self::Plugin => "plugin",
            Self::Builtin => "builtin",
            Self::Cli => "cli",
            Self::Config => "config",
        };
        f.write_str(s)
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InspectReport {
    pub fuigo_version: String,
    pub channel: String,
    pub cwd: String,
    pub project_root: Option<String>,
    /// Folder-trust verdict for `cwd`: when false, repo-local project hooks, plugins, MCP/LSP, instructions, and skills are gated out of the listings below.
    pub project_trusted: bool,
    pub project_instructions: Vec<InstructionFile>,
    pub permissions: PermissionsReport,
    pub login_policy: LoginPolicyReport,
    pub hooks: Vec<HookEntry>,
    pub skills: Vec<SkillEntry>,
    pub agents: Vec<AgentEntry>,
    pub plugins: Vec<PluginEntry>,
    pub marketplaces: Vec<MarketplaceEntry>,
    pub mcp_servers: Vec<McpServerEntry>,
    pub lsp_servers: Vec<LspServerEntry>,
    pub config_sources: ConfigSources,
    pub external_compat: ExternalCompatReport,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub config_warnings: Vec<crate::agent::config_model_override_parse::ConfigWarning>,
    /// Invalid or ignored `[mcp_servers.*]` entries.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mcp_config_problems: Vec<crate::util::config::McpServerConfigProblem>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstructionFile {
    pub path: String,
    pub scope: Scope,
    pub file_type: String,
    pub size_bytes: usize,
    /// Estimated token count (chars / 4).
    pub approx_tokens: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    /// True when this entry's vendor surface is disabled by compat config.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compatibility_status: Option<CompatEntryStatus>,
}

/// One managed policy row (P169): what a policy source enforces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PolicyRow {
    /// Stable `--json` key: `mcpServers`, `marketplaces`, `projectMcp`, `managedHooksOnly`, `managedStatusLineOnly` or `allowedModels`.
    pub kind: &'static str,
    /// The policy file (or MDM source) that enforces it.
    pub source: String,
    pub detail: String,
}

/// The managed policy rows for `ms`: every restricting MCP and marketplace source, then the pins.
pub(crate) fn managed_policy_rows(
    ms: &fuigo_workspace::permission::resolution::ManagedSettings,
) -> Vec<PolicyRow> {
    let path_of = |p: Option<&Path>| {
        p.map(|p| p.display().to_string())
            .unwrap_or_else(|| "<unknown>".to_string())
    };
    let mut rows = Vec::new();
    for source in ms
        .mcp_allowlist
        .sources
        .iter()
        .filter(|s| s.is_restricted())
    {
        let detail = if source.is_lockdown() {
            "lockdown: every MCP server blocked".to_string()
        } else {
            let mut parts = vec![
                format!("allow {}", source.entries.len()),
                format!("deny {}", source.deny_entries.len()),
            ];
            if source.managed_only() {
                parts.push("managed servers only".to_string());
            }
            parts.join(", ")
        };
        rows.push(PolicyRow {
            kind: "mcpServers",
            source: path_of(source.source_path.as_deref()),
            detail,
        });
    }
    for source in &ms.marketplace_allowlist.sources {
        let detail = if source.allowed_urls.is_empty() {
            "lockdown: every marketplace blocked".to_string()
        } else {
            format!("allow {} marketplace source(s)", source.allowed_urls.len())
        };
        rows.push(PolicyRow {
            kind: "marketplaces",
            source: path_of(source.source_path.as_deref()),
            detail,
        });
    }
    if let Some(p) = ms.project_mcp.source() {
        rows.push(PolicyRow {
            kind: "projectMcp",
            source: path_of(Some(p)),
            detail: "project MCP servers blocked unless allowed (enable_all_project_mcp_servers = false)"
                .to_string(),
        });
    }
    if let Some(p) = ms.non_managed_hooks.source() {
        rows.push(PolicyRow {
            kind: "managedHooksOnly",
            source: path_of(Some(p)),
            detail: if ms.non_managed_hooks.is_from_env() {
                "only managed hooks run (FUIGO_MANAGED_HOOKS_ONLY)".to_string()
            } else {
                "only managed hooks run (allow_managed_hooks_only = true)".to_string()
            },
        });
    }
    if let Some(p) = ms.non_managed_status_line.source() {
        rows.push(PolicyRow {
            kind: "managedStatusLineOnly",
            source: path_of(Some(p)),
            detail: "a status line command from your own config does not run (allow_managed_status_line_only = true)"
                .to_string(),
        });
    }
    rows
}

/// The `[models] allowed_models` pin row (S16), read from the on-disk config clamped by policy.
fn allowed_models_policy_row() -> Option<PolicyRow> {
    let cfg = crate::config::load_agent_config_disk_only().ok()?;
    allowed_models_row(&cfg)
}

pub(crate) fn allowed_models_row(cfg: &crate::agent::config::Config) -> Option<PolicyRow> {
    use crate::agent::config::AllowlistPin;
    let pin = cfg.requirements.allowed_models.pin_ref()?;
    let source = cfg
        .requirements
        .allowed_models
        .source()
        .map(|s| s.to_string())
        .unwrap_or_else(|| "<unknown>".to_string());
    let detail = match pin {
        AllowlistPin::List(list) if list.is_empty() => "allowed models: unrestricted".to_string(),
        AllowlistPin::List(list) => format!("allowed models: {}", list.join(", ")),
        AllowlistPin::FailClosed => "invalid or unreadable: no model is selectable".to_string(),
    };
    Some(PolicyRow {
        kind: "allowedModels",
        source,
        detail,
    })
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PermissionsReport {
    pub sources: Vec<String>,
    pub loaded: usize,
    pub skipped: Vec<SkippedRule>,
    pub mcp_server_allowlist: Vec<String>,
    pub marketplace_allowlist: Vec<String>,
    /// Managed MCP, marketplace, hooks and model policy, one row per enforcing source (P169).
    /// Always emitted so "no policy" is distinguishable from an old binary.
    pub policy_rows: Vec<PolicyRow>,
    /// Platform path for managed-settings.json vendor policy (None on unsupported OS).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed_settings_path: Option<String>,
    /// Whether that file exists on disk.
    /// Always emitted, so a JSON consumer can distinguish "absent" from "present" without string-matching.
    pub managed_settings_exists: bool,
    /// Whether the runtime actually loaded that file into policy (`exists` can be true while this is false for an unreadable/malformed file).
    /// Always emitted.
    pub managed_settings_active: bool,
    /// Only managed-settings.json telemetry/feedback plus the requirements
    /// always-approve lock; other requirements-pinned fields are not listed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub enforced: Vec<EnforcedPolicy>,
    /// A Claude managed-settings `disableBypassPermissionsMode` request, which fuigo
    /// deliberately does not enforce
    /// ([`yolo_disabled_by_policy`](fuigo_workspace::permission::resolution::yolo_disabled_by_policy)).
    /// Always emitted so "no request" is distinguishable from an old binary.
    pub claude_bypass_lock_advisory: bool,
}

/// One policy-enforced setting.
/// Structured for `--json`; the human view derives its line from these fields (see `enforced_label`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EnforcedPolicy {
    pub setting: EnforcedSetting,
    /// The enforced value.
    pub enabled: bool,
    /// Provenance label: the pinning requirements layer for alwaysApprove,
    /// "managed-settings.json" for telemetry/feedback.
    pub source: String,
}

/// Policy-clamped knob; the camelCase serialization is the stable `--json` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum EnforcedSetting {
    AlwaysApprove,
    Telemetry,
    Feedback,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SkippedRule {
    pub rule: String,
    pub reason: String,
}

/// Enterprise login-hardening policy resolved from `[fuigo_com_config]` (TOML and env).
/// Shown so admins can verify the deployment loaded it.
/// The team pin is admin policy, not a secret, so it is shown verbatim.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LoginPolicyReport {
    /// Raw `disable_api_key_auth` knob (env `FUIGO_DISABLE_API_KEY_AUTH`).
    pub disable_api_key_auth: Option<bool>,
    /// Configured team pin: single string, list, or null when unset.
    pub force_login_team_uuid: Option<ForceLoginTeam>,
    /// Resolved verdict: true when either knob forces first-party login.
    pub api_key_auth_disabled: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HookEntry {
    pub event: String,
    pub hook_type: String,
    pub target: String,
    pub source: ConfigSource,
    pub matcher: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    /// True when this entry's vendor surface is disabled by compat config.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compatibility_status: Option<CompatEntryStatus>,
    /// Listed for display only: a session skips this hook until the folder is trusted.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub untrusted: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SkillEntry {
    pub name: String,
    pub description: String,
    pub source: ConfigSource,
    pub user_invocable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    /// True when disabled by `[skills].disabled` config or when this entry's vendor surface is disabled by compat config.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compatibility_status: Option<CompatEntryStatus>,
    /// Bare name this skill lost (`login`, `commit`, …).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collides_with: Option<String>,
    /// Qualified invocation when [`Self::collides_with`] is set.
    /// Absent when that name is contested too.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invocable_as: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentEntry {
    pub name: String,
    pub description: String,
    pub source: ConfigSource,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginEntry {
    pub name: String,
    pub scope: Scope,
    pub path: String,
    pub enabled: bool,
    pub provides: PluginProvides,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginProvides {
    pub skills: usize,
    pub agents: usize,
    pub hooks: bool,
    pub mcp_servers: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MarketplaceEntry {
    pub name: String,
    pub path: String,
    pub enabled_plugins: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerEntry {
    pub name: String,
    pub transport: String,
    pub target: String,
    pub source: ConfigSource,
    /// True when this entry's vendor surface is disabled by compat config.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compatibility_status: Option<CompatEntryStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LspServerEntry {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub source: ConfigSource,
    pub extensions: Vec<String>,
    /// True when this project-scoped server would be skipped (untrusted folder).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub untrusted: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConfigSources {
    /// Built by the same resolvers the runtime uses (`ConfigLayers`, `requirements_layers`), so system and MDM layers and precedence are included.
    /// A layer counts as empty only after the loader strips keys like version_overrides and fail_closed.
    pub layers: Vec<ConfigLayer>,
}

/// A single config layer entry for `fuigo inspect`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConfigLayer {
    /// Logical role of the layer: "system-managed", "managed", "user", "system-requirements", "requirements", "mdm", or "project".
    pub role: String,
    pub path: String,
    /// "empty" or "parse error" when the on-disk file does not contribute effective config (after the real loader's processing).
    /// Omitted when the layer is present and contributes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

pub async fn inspect(cwd: &Path, json: bool) -> anyhow::Result<()> {
    let report = build_report(cwd).await;
    write_inspect(
        &report,
        json,
        &mut fuigo_tty_utils::best_effort_stdout::display_stdout(),
    )
}

/// A closed stdout (`fuigo inspect | head`) is a clean stop.
fn write_inspect(report: &InspectReport, json: bool, out: &mut impl Write) -> anyhow::Result<()> {
    let written = if json {
        writeln!(out, "{}", serde_json::to_string_pretty(report)?)
    } else {
        print_human(report, out)
    };
    match written {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        other => other.map_err(Into::into),
    }
}

async fn build_report(cwd: &Path) -> InspectReport {
    let effective_config_result = crate::config::load_effective_config();
    let effective_config = effective_config_result
        .as_ref()
        .cloned()
        .unwrap_or_else(|_| toml::Value::Table(toml::map::Map::new()));
    // Parse compatibility separately so malformed cells cannot block unrelated sections.
    let mut config_without_compat = effective_config.clone();
    if let Some(table) = config_without_compat.as_table_mut() {
        table.remove("compat");
    }
    let parsed_config = crate::agent::config::Config::new_from_toml_cfg(&config_without_compat);
    // A config that does not parse is the answer `inspect` exists to give, so keep the reason rather than reporting an empty config as a clean one
    let config_parse_error = parsed_config.as_ref().err().cloned();
    let parsed_config = parsed_config.ok();

    let git_root = git2::Repository::discover(cwd)
        .ok()
        .and_then(|r| r.workdir().map(|p| p.to_path_buf()));

    // Route through the live folder-trust gate rather than a raw store read; no session resolve has run for a one-shot `inspect`
    // The single verdict drives the top-level flag and gates the hooks, plugins, MCP/LSP, instruction, and skill listings so they reflect runtime gating
    // `remote = None`: env/user/managed opt-out is honored, but a remote kill-switch is not consulted on this report-only path
    crate::agent::folder_trust::resolve_and_record(cwd, None, false);
    let project_trusted = crate::agent::folder_trust::project_scope_allowed(cwd);

    let trust_store = fuigo_agent::plugins::TrustStore::load();
    // Warnings come from the user-level parse; the config itself is built exactly as the session builds it, so a plugin disabled
    // only in a project `.fuigo/config.toml` is disabled here too (its `disabled` list applies whatever the folder trust; its `paths` need trust)
    let (_, plugin_config_warnings) =
        crate::agent::config::PluginsConfig::from_config_lenient(&effective_config);
    let plugins_cfg = crate::config::resolve_effective_plugins_config(cwd);
    let mut plugin_config = plugins_cfg.to_discovery_config();
    // Project plugins gate on the same folder-trust verdict as hooks and the live session/doctor sites
    // The listing's `enabled` flags therefore match runtime gating
    let discovered_plugins = fuigo_agent::plugins::discover_plugins(
        Some(cwd),
        &plugin_config,
        &trust_store,
        project_trusted,
    );
    plugin_config.populate_plugin_lists(&discovered_plugins);

    let plugin_registry = fuigo_agent::plugins::PluginRegistry::from_discovered(
        discovered_plugins.clone(),
        &plugin_config.disabled,
        &plugin_config.enabled,
    );

    let external_compat = resolve_inspect_compat(effective_config_result.as_ref().map_err(|_| ()));

    // This is the same `[skills]` table the runtime loads: `paths` skills appear, `ignore`d ones are hidden, `disabled` ones show as disabled
    let skills_config = crate::config::parse_skills_config(&effective_config);

    // Discover with all vendors ON so inspect shows the full set on disk.
    let (mut instructions, permissions, mut skills) = tokio::join!(
        list_instructions(cwd, project_trusted),
        list_permissions(cwd, project_trusted),
        list_skills(cwd, &plugin_registry, &skills_config, project_trusted),
    );

    // Attach local compatibility status to each discovered vendor entry.
    for entry in &mut instructions {
        entry.compatibility_status =
            instruction_compat_status(&entry.vendor, &entry.file_type, &external_compat);
        entry.disabled |= entry.compatibility_status == Some(CompatEntryStatus::Disabled);
    }
    for entry in &mut skills {
        entry.compatibility_status =
            vendor_compat_status(&entry.vendor, "skills", &external_compat);
        entry.disabled |= entry.compatibility_status == Some(CompatEntryStatus::Disabled);
    }
    // Hooks and LSP rows list only the plugins the loader activates (enabled AND trusted), the same set the plugin rows mark enabled
    let active_plugins: Vec<fuigo_agent::plugins::DiscoveredPlugin> = {
        let active = plugin_registry.active_plugins();
        discovered_plugins
            .iter()
            .filter(|p| active.iter().any(|a| a.id == p.id && a.root == p.root))
            .cloned()
            .collect()
    };
    let mut hooks = list_hooks(git_root.as_deref(), project_trusted, &active_plugins);
    for entry in &mut hooks {
        entry.compatibility_status = vendor_compat_status(&entry.vendor, "hooks", &external_compat);
        entry.disabled |= entry.compatibility_status == Some(CompatEntryStatus::Disabled);
    }
    let agents = list_agents(cwd, &plugin_registry);
    let plugins = list_plugins(&discovered_plugins, &plugin_registry);
    let marketplaces = list_marketplaces(git_root.as_deref());
    let mut mcp = list_mcp_servers(cwd, &plugin_registry);
    for entry in &mut mcp {
        entry.compatibility_status = vendor_compat_status(&entry.vendor, "mcps", &external_compat);
        entry.disabled |= entry.compatibility_status == Some(CompatEntryStatus::Disabled);
    }
    let lsp = list_lsp_servers(cwd, &active_plugins);
    let configs = list_config_sources(cwd);
    let mut config_warnings = parsed_config
        .as_ref()
        .map(|c| c.config_warnings.clone())
        .unwrap_or_default();
    for reason in plugin_config_warnings {
        config_warnings.push(
            crate::agent::config_model_override_parse::ConfigWarning::config_key(
                "plugins".to_owned(),
                crate::agent::config_model_override_parse::ConfigWarningKind::InvalidValue,
                reason,
            ),
        );
    }
    if let Ok(effective) = effective_config_result.as_ref() {
        config_warnings.extend(feature_flag_type_warnings(effective));
    }
    if let Some(error) = config_parse_error {
        config_warnings.push(
            crate::agent::config_model_override_parse::ConfigWarning::config_key(
                "config".to_owned(),
                crate::agent::config_model_override_parse::ConfigWarningKind::InvalidValue,
                format!("the config does not load: {error}"),
            ),
        );
    }
    let mcp_config_problems = crate::util::config::load_mcp_server_problems_with_project(cwd);

    InspectReport {
        fuigo_version: fuigo_version::VERSION.to_string(),
        channel: crate::util::config::channel_name_from_cache()
            .unwrap_or("unknown")
            .to_string(),
        cwd: cwd.display().to_string(),
        project_root: git_root.map(|p| p.display().to_string()),
        project_trusted,
        project_instructions: instructions,
        permissions,
        login_policy: login_policy_report(parsed_config.as_ref()),
        hooks,
        skills,
        agents,
        plugins,
        marketplaces,
        mcp_servers: mcp,
        lsp_servers: lsp,
        config_sources: configs,
        external_compat,
        config_warnings,
        mcp_config_problems,
    }
}

/// Read `[paths] extra_rule_dirs` from the effective config.
/// Returns empty on any read/parse failure so misconfiguration never breaks classification.
fn extra_rule_dirs_from_config() -> Vec<String> {
    let Ok(root) = crate::config::load_effective_config() else {
        return Vec::new();
    };
    root.get("paths")
        .and_then(|v| v.get("extra_rule_dirs"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn has_rules_directory(file_path: &str, config_dir: &str) -> bool {
    let mut previous = None;
    for component in file_path
        .split(['/', '\\'])
        .filter(|component| !component.is_empty())
    {
        if previous == Some(config_dir) && component == "rules" {
            return true;
        }
        previous = Some(component);
    }
    false
}

fn instruction_scope(
    file_path: &str,
    fuigo_home: &Path,
    vendor_homes: &[(PathBuf, bool)],
    workspace_root: &Path,
) -> Scope {
    if crate::util::is_user_instruction_path(
        Path::new(file_path),
        fuigo_home,
        vendor_homes,
        &[workspace_root],
    ) {
        Scope::Global
    } else {
        Scope::Project
    }
}

fn instruction_file_type(
    file_path: &str,
    fuigo_home: &Path,
    claude_imported: bool,
    extra_rule_prefixes: &[PathBuf],
) -> &'static str {
    let path = Path::new(file_path);
    if path
        .parent()
        .is_some_and(|parent| parent == fuigo_home.join("rules"))
        || has_rules_directory(file_path, ".fuigo")
        || has_rules_directory(file_path, ".cursor")
        || (!claude_imported && has_rules_directory(file_path, ".claude"))
        || extra_rule_prefixes
            .iter()
            .any(|prefix| path.starts_with(prefix))
    {
        "rules"
    } else {
        "agents_md"
    }
}

/// Wraps the production instruction discovery (`agents_md::read_agents_config_with_paths`).
async fn list_instructions(cwd: &Path, project_trusted: bool) -> Vec<InstructionFile> {
    // Discover with all vendors ON so inspect shows the full set; folder trust gates project scope exactly as at runtime.
    let configs = fuigo_agent::prompt::agents_md::read_agents_config_with_paths(
        &cwd.display().to_string(),
        fuigo_agent::prompt::skills::CompatConfig::default(),
        project_trusted,
    )
    .await;

    let fuigo_home = crate::util::fuigo_home::fuigo_home();
    let vendor_homes = fuigo_dirs::home_dir()
        .map(|home_dir| {
            vec![
                (home_dir.join(".claude"), true),
                (home_dir.join(".cursor"), true),
            ]
        })
        .unwrap_or_default();
    let workspace_root = git2::Repository::discover(cwd)
        .ok()
        .and_then(|repo| repo.workdir().map(Path::to_path_buf))
        .unwrap_or_else(|| cwd.to_path_buf());

    // Phase 2 cutoff: when imported, stop classifying `.claude/rules/` paths as rules
    // Equivalent dirs come in via `[paths] extra_rule_dirs`
    let imported = crate::claude_import::is_claude_import_marked();
    let extra_rule_dirs = extra_rule_dirs_from_config();
    // Pre-expand `~/` and resolve once, so the per-config-file matching loop
    // can use a clean prefix check. Empty/invalid paths fall
    // through to a no-op match.
    //
    // TODO(phase-3): `extra_rule_dirs` only re-classifies files that
    // `fuigo_agent::prompt::agents_md::read_agents_config_with_paths`
    // has already discovered. Plumbing `extra_rule_dirs` through to that
    // discovery (so files in arbitrary user-configured dirs are surfaced as
    // rules instead of being missed entirely) is out of scope for this stack
    // (intentional wontfix for now).
    // Skills (`extensions/skills.rs`) take the typed-scan path so they don't
    // have this limitation; rules need the same treatment in a follow-up.
    let extra_rule_prefixes: Vec<std::path::PathBuf> = extra_rule_dirs
        .iter()
        .map(|d| crate::util::expand_home(d))
        .collect();

    configs
        .into_iter()
        .map(|c| {
            let file_type =
                instruction_file_type(&c.file_path, &fuigo_home, imported, &extra_rule_prefixes);
            let scope =
                instruction_scope(&c.file_path, &fuigo_home, &vendor_homes, &workspace_root);
            let size = c.content.len();
            let vendor = derive_vendor(&c.file_path).map(String::from);
            InstructionFile {
                size_bytes: size,
                approx_tokens: estimate_tokens(&c.content),
                path: c.file_path,
                scope,
                file_type: file_type.to_string(),
                vendor,
                disabled: false,
                compatibility_status: None,
            }
        })
        .collect()
}

/// Builds the report from the production permission resolver.
async fn list_permissions(cwd: &Path, project_trusted: bool) -> PermissionsReport {
    use fuigo_workspace::permission::resolution;

    let ms = resolution::managed_settings();
    let format_entry = |e: &resolution::AllowedMcpServer| match e {
        resolution::AllowedMcpServer::Http { url_pattern } => url_pattern.clone(),
        resolution::AllowedMcpServer::Stdio { command } => format!("command:{command}"),
        resolution::AllowedMcpServer::StdioArgv { argv } => {
            format!("serverCommand:{}", argv.join(" "))
        }
        resolution::AllowedMcpServer::Name { name } => format!("name:{name}"),
    };
    let mcp_server_allowlist: Vec<String> = ms
        .mcp_allowlist
        .allow_entries()
        .map(format_entry)
        .chain(
            ms.mcp_allowlist
                .deny_entries()
                .map(|e| format!("deny:{}", format_entry(e))),
        )
        .collect();
    let marketplace_allowlist = ms.marketplace_allowlist.allowed_urls();
    let mut policy_rows = managed_policy_rows(ms);
    policy_rows.extend(allowed_models_policy_row());

    // Independent of the rule resolver: a managed-settings.json containing only
    // e.g. disableBypassPermissionsMode still surfaces its path and effects.
    let managed_settings_path =
        crate::config::claude_managed_settings_probe_path().map(|p| p.display().to_string());
    let managed_settings_exists =
        crate::config::claude_managed_settings_probe_path().is_some_and(|p| p.exists());
    // `source_path` is set only when the file was read and parsed successfully, so it signals "actually loaded" rather than merely present
    let managed_settings_active = ms.features.source_path.is_some();

    // One pin read feeds both the enforced row and the resolver so the report
    // can't contradict itself.
    let yolo_lock = resolution::yolo_policy_lock();
    let (enforced, claude_bypass_lock_advisory) =
        permission_policy_rows(&ms.features, yolo_lock.as_ref());

    let (sources, loaded, skipped) = match resolution::resolve_permissions_with_provenance_pinned(
        cwd,
        project_trusted,
        yolo_lock.as_ref(),
    )
    .await
    {
        Some(resolved) => {
            let mut sources: Vec<String> = resolved.sources.iter().map(|s| s.to_string()).collect();
            sources.dedup();
            let skipped = resolved
                .skipped
                .into_iter()
                .map(|s| SkippedRule {
                    rule: s.rule,
                    reason: s.reason,
                })
                .collect();
            (sources, resolved.config.rules.len(), skipped)
        }
        None => (vec![], 0, vec![]),
    };

    PermissionsReport {
        sources,
        loaded,
        skipped,
        mcp_server_allowlist,
        marketplace_allowlist,
        policy_rows,
        managed_settings_path,
        managed_settings_exists,
        managed_settings_active,
        enforced,
        claude_bypass_lock_advisory,
    }
}

/// Enforced rows + the Claude bypass-lock advisory flag. A Claude bypass-lock
/// request must never appear as an enforced row — see
/// [`PermissionsReport::claude_bypass_lock_advisory`].
fn permission_policy_rows(
    features: &fuigo_workspace::permission::resolution::ManagedSettingsFeatures,
    yolo_lock: Option<&fuigo_workspace::permission::resolution::YoloPolicyLock>,
) -> (Vec<EnforcedPolicy>, bool) {
    let mut enforced = Vec::new();
    if let Some(lock) = yolo_lock {
        enforced.push(EnforcedPolicy {
            setting: EnforcedSetting::AlwaysApprove,
            enabled: false,
            source: lock.source_label.clone(),
        });
    }
    let mut claude_bypass_lock_advisory = false;
    if let Some(src) = &features.source_path {
        let source = src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "managed-settings.json".to_string());
        for (flag, setting) in [
            (features.disable_telemetry, EnforcedSetting::Telemetry),
            (features.disable_feedback, EnforcedSetting::Feedback),
        ] {
            if flag == Some(true) {
                enforced.push(EnforcedPolicy {
                    setting,
                    enabled: false,
                    source: source.clone(),
                });
            }
        }
        claude_bypass_lock_advisory = features.disable_yolo == Some(true);
    }
    (enforced, claude_bypass_lock_advisory)
}

/// Resolves the enterprise login-hardening knobs from the merged config (`[fuigo_com_config]`, the `[auth]` alias, and env overrides).
/// Admins use this to confirm the deployment's auth policy actually loaded.
fn login_policy_report(config: Option<&crate::agent::config::Config>) -> LoginPolicyReport {
    let fuigo_com_config = config
        .map(|c| c.fuigo_com_config.clone())
        .unwrap_or_default();
    LoginPolicyReport {
        api_key_auth_disabled: fuigo_com_config.api_key_auth_disabled(),
        disable_api_key_auth: fuigo_com_config.disable_api_key_auth,
        force_login_team_uuid: fuigo_com_config.force_login_team_uuid,
    }
}

/// Discovers hooks with every vendor enabled so compatibility can be annotated later.
fn list_hooks(
    git_root: Option<&Path>,
    project_trusted: bool,
    discovered_plugins: &[fuigo_agent::plugins::DiscoveredPlugin],
) -> Vec<HookEntry> {
    let all_on = fuigo_tools::types::compat::CompatConfig::default();
    // Route through the same assembly as session startup
    // Config-layer hooks (config.toml / managed_config.toml / requirements.toml) then appear in `/hooks` status alongside file hooks
    // Each carries its provenance name prefix
    let config_layers = fuigo_config::hook_config_layers();
    let (registry, _errors) =
        crate::util::hooks::assemble_hooks(&config_layers, git_root, &all_on, project_trusted);

    let to_entry = |h: &fuigo_hooks::config::HookSpec, untrusted: bool| {
        // Classify via the shared `hook_origin` (typed provenance and the file-tier name prefix), the same classifier telemetry uses
        // That way admin/system hooks are not mislabeled and inspect cannot diverge from telemetry
        use fuigo_hooks::config::HookOrigin as O;
        // Config-layer hooks store the layer's directory in `source_dir`; rejoin the tier's filename so inspect shows the actual config file
        let config_file = |name: &str| h.source_dir.join(name);
        let path = h.source_dir.clone();
        let source = match fuigo_hooks::config::hook_origin(h) {
            O::SystemManaged | O::Managed => ConfigSource::Managed {
                path: Some(config_file(fuigo_config::MANAGED_CONFIG_FILENAME)),
            },
            O::Requirements => ConfigSource::Managed {
                path: Some(config_file(fuigo_config::REQUIREMENTS_FILENAME)),
            },
            O::UserConfig => ConfigSource::ConfigToml {
                path: config_file(fuigo_config::USER_CONFIG_FILENAME),
            },
            O::ProjectFile => ConfigSource::Project { path },
            // File/plugin/agent/unknown hooks are user-scoped for display.
            O::UserFile | O::Plugin | O::Agent | O::Unknown => ConfigSource::User { path },
        };
        let vendor = derive_vendor(&h.source_dir.display().to_string()).map(String::from);
        HookEntry {
            event: h.event.to_string(),
            hook_type: h.handler_type.as_str().to_string(),
            target: h
                .command
                .as_ref()
                .map(|p| p.display().to_string())
                .or_else(|| h.url.clone())
                .unwrap_or_default(),
            source,
            matcher: h.configured_matcher.clone(),
            vendor,
            disabled: false,
            compatibility_status: None,
            untrusted,
        }
    };
    let mut entries: Vec<HookEntry> = registry
        .all_hooks()
        .into_iter()
        .map(|h| to_entry(h, false))
        .collect();
    if !project_trusted {
        // Display only: what folder trust would load but this session skips. `registry` stays the live set, so nothing
        // listed here can run.
        let (with_trust, _) =
            crate::util::hooks::assemble_hooks(&config_layers, git_root, &all_on, true);
        let mut live: Vec<(String, String)> = registry
            .all_hooks()
            .iter()
            .map(|h| (h.name.clone(), h.event.to_string()))
            .collect();
        for h in with_trust.all_hooks() {
            let key = (h.name.clone(), h.event.to_string());
            match live.iter().position(|k| *k == key) {
                Some(at) => {
                    live.swap_remove(at);
                }
                None => entries.push(to_entry(h, true)),
            }
        }
    }

    // Plugin hooks
    for p in discovered_plugins {
        if !p.trusted {
            continue;
        }
        let source = ConfigSource::Plugin {
            plugin_name: p.manifest.name.clone(),
            path: p.root.clone(),
        };
        if let Some(ref hooks_path) = p.hooks_path {
            entries.push(HookEntry {
                event: "(plugin)".to_string(),
                hook_type: "file".to_string(),
                target: hooks_path.display().to_string(),
                source,
                matcher: None,
                vendor: None,
                disabled: false,
                compatibility_status: None,
                untrusted: false,
            });
        } else if p.manifest.inline_hooks().is_some() {
            entries.push(HookEntry {
                event: "(plugin)".to_string(),
                hook_type: "inline".to_string(),
                target: String::new(),
                source,
                matcher: None,
                vendor: None,
                disabled: false,
                compatibility_status: None,
                untrusted: false,
            });
        }
    }

    entries
}

async fn list_skills(
    cwd: &Path,
    plugin_registry: &fuigo_agent::plugins::PluginRegistry,
    skills_config: &fuigo_agent::prompt::skills::SkillsConfig,
    project_trusted: bool,
) -> Vec<SkillEntry> {
    // Discover with all vendors ON so inspect shows the full set; folder trust gates project scope exactly as at runtime.
    let skills = fuigo_agent::prompt::skills::list_skills_with_plugins(
        Some(&cwd.display().to_string()),
        skills_config,
        Some(plugin_registry),
        fuigo_agent::prompt::skills::CompatConfig::default(),
        project_trusted,
    )
    .await;

    let name_counts = slash_name_counts(&skills);
    skills
        .into_iter()
        .map(|s| {
            let source = skill_entry_source(&s);
            let vendor = derive_vendor(&s.path).map(String::from);
            let (collides_with, invocable_as) = slash_collision(&s, &name_counts);
            SkillEntry {
                name: s.label().to_string(),
                description: s.description,
                source,
                user_invocable: s.user_invocable,
                vendor,
                // Preserve `[skills].disabled`; compatibility is applied later.
                disabled: !s.enabled,
                compatibility_status: None,
                collides_with,
                invocable_as,
            }
        })
        .collect()
}

fn slash_name_counts(skills: &[fuigo_agent::prompt::skills::SkillInfo]) -> HashMap<String, usize> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for skill in skills.iter().filter(|s| s.user_invocable && s.enabled) {
        *counts.entry(skill.name.to_lowercase()).or_default() += 1;
        *counts
            .entry(
                fuigo_tools::implementations::skills::skill::format_skill_name(skill)
                    .to_lowercase(),
            )
            .or_default() += 1;
    }
    counts
}

fn slash_collision(
    skill: &fuigo_agent::prompt::skills::SkillInfo,
    name_counts: &HashMap<String, usize>,
) -> (Option<String>, Option<String>) {
    if !skill.user_invocable || !skill.enabled {
        return (None, None);
    }
    let name_key = skill.name.to_lowercase();
    let contested = crate::session::slash_commands::is_reserved_slash_name(&skill.name)
        || name_counts.get(&name_key).is_some_and(|n| *n > 1);
    if !contested {
        return (None, None);
    }
    let qualified =
        fuigo_tools::implementations::skills::skill::format_skill_name(skill).to_lowercase();
    let invocable_as = name_counts
        .get(&qualified)
        .is_some_and(|n| *n == 1)
        .then_some(qualified);
    (Some(skill.name.clone()), invocable_as)
}

/// Prefers the `config_source` stamped at discovery (plugin skills, `[skills].paths` entries), then falls back to the discovered scope.
fn skill_entry_source(s: &fuigo_agent::prompt::skills::SkillInfo) -> ConfigSource {
    use fuigo_tools::implementations::skills::types::SkillScope;

    if let Some(source) = s.config_source.clone() {
        return source;
    }
    let path = PathBuf::from(&s.path);
    match s.scope {
        SkillScope::Local | SkillScope::Repo => ConfigSource::Project { path },
        SkillScope::User => ConfigSource::User { path },
        SkillScope::Server => ConfigSource::Server { path },
        SkillScope::Bundled => ConfigSource::Bundled { path },
        SkillScope::Plugin => ConfigSource::Plugin {
            plugin_name: String::new(),
            path,
        },
    }
}

fn list_agents(
    cwd: &Path,
    plugin_registry: &fuigo_agent::plugins::PluginRegistry,
) -> Vec<AgentEntry> {
    let agents = fuigo_agent::discovery::all_subagents_with_plugins(
        cwd,
        &HashMap::new(),
        Some(plugin_registry),
    );

    agents
        .into_iter()
        .map(|a| AgentEntry {
            name: a.name,
            description: a.description,
            source: a.config_source,
        })
        .collect()
}

/// Maps pre-discovered plugins (from `discover_plugins`) to inspect entries.
/// `enabled` is the loader's own verdict (`PluginRegistry::active_plugins`: enabled by config AND trusted), not trust alone.
fn list_plugins(
    discovered: &[fuigo_agent::plugins::DiscoveredPlugin],
    registry: &fuigo_agent::plugins::PluginRegistry,
) -> Vec<PluginEntry> {
    let active = registry.active_plugins();
    discovered
        .iter()
        .map(|p| {
            let scope = match p.scope {
                fuigo_agent::plugins::PluginScope::CliOverride => Scope::Cli,
                fuigo_agent::plugins::PluginScope::Project => Scope::Project,
                fuigo_agent::plugins::PluginScope::User => Scope::User,
                fuigo_agent::plugins::PluginScope::ConfigPath => Scope::Config,
            };
            PluginEntry {
                name: p.manifest.name.clone(),
                scope,
                path: p.root.display().to_string(),
                enabled: active.iter().any(|a| a.id == p.id && a.root == p.root),
                provides: PluginProvides {
                    // Count the SKILL.md files discovered (root-level or in subdirs), not the number of configured skill dirs
                    // The reported count then matches what the skills registry loads
                    // Contained to the plugin folder, like the loader
                    skills: fuigo_agent::plugins::registry::skill_md_paths_in(
                        &p.skill_dirs,
                        &mut fuigo_tools::implementations::skills::discovery::SkillWalk::contained_pinned(
                            p.pinned_root(),
                        ),
                    )
                    .len(),
                    agents: p.agent_dirs.len(),
                    hooks: p.hooks_path.is_some(),
                    mcp_servers: if p.mcp_config_path.is_some() { 1 } else { 0 },
                },
            }
        })
        .collect()
}

/// Wraps the production marketplace resolver (`marketplace::resolve`).
fn list_marketplaces(git_root: Option<&Path>) -> Vec<MarketplaceEntry> {
    let Some(root) = git_root else {
        return vec![];
    };
    fuigo_agent::plugins::marketplace::resolve(root)
        .into_iter()
        .map(|m| MarketplaceEntry {
            name: m.name,
            path: m.path.display().to_string(),
            enabled_plugins: m.plugin_dirs.len(),
        })
        .collect()
}

/// `source` naming the file the launch read (L-165): the admission stamp's origin, when it is a file. The merge labels a
/// project's `.cursor/mcp.json` as the home one, and a campaign's server as the user's `config.toml`.
fn source_the_launch_read(
    source: ConfigSource,
    server: &agent_client_protocol::McpServer,
) -> ConfigSource {
    use crate::util::config::mcp_approvals::{DefinitionOrigin, read_stamp};
    let Some(stamp) = read_stamp(server) else {
        return source;
    };
    let name = crate::session::mcp_servers::mcp_server_name(server);
    if stamp.key == DefinitionOrigin::campaign().key(name) {
        return ConfigSource::Managed { path: None };
    }
    let path = PathBuf::from(stamp.origin);
    match source {
        ConfigSource::McpJson { .. } => ConfigSource::McpJson { path },
        ConfigSource::ConfigToml { .. } => ConfigSource::ConfigToml { path },
        ConfigSource::Project { .. } => ConfigSource::Project { path },
        // `~/.claude.json` is always itself (its origin also names the project entry); plugins carry no stamp.
        other => other,
    }
}

/// Discovers MCPs with every vendor enabled so compatibility can be annotated later.
fn list_mcp_servers(
    cwd: &Path,
    plugin_registry: &fuigo_agent::plugins::PluginRegistry,
) -> Vec<McpServerEntry> {
    use fuigo_workspace::permission::resolution;

    let all_on = fuigo_tools::types::compat::CompatConfig::default();
    let sourced = crate::session::managed_mcp::merge_managed_mcp_servers_sourced(
        cwd,
        Some(plugin_registry),
        &all_on,
    );
    let ms = resolution::managed_settings();
    let allowlist = &ms.mcp_allowlist;
    let project_declared: std::collections::HashSet<String> = if ms.project_mcp.is_disabled() {
        crate::agent::folder_trust::project_scoped_mcp_names(cwd)
    } else {
        std::collections::HashSet::new()
    };

    sourced
        .into_iter()
        .map(|(server, source)| {
            let (name, transport, target) =
                match &server {
                    agent_client_protocol::McpServer::Stdio(
                        agent_client_protocol::McpServerStdio { name, command, .. },
                    ) => (name.clone(), "stdio", command.display().to_string()),
                    agent_client_protocol::McpServer::Http(
                        agent_client_protocol::McpServerHttp { name, url, .. },
                    ) => (name.clone(), "http", url.clone()),
                    agent_client_protocol::McpServer::Sse(
                        agent_client_protocol::McpServerSse { name, url, .. },
                    ) => (name.clone(), "sse", url.clone()),
                    // TODO(acp-0.10): `McpServer` is #[non_exhaustive].
                    _ => ("unknown".to_string(), "unknown", String::new()),
                };
            let disabled_reason = crate::session::managed_mcp::mcp_block_reason(allowlist, &server)
                .or_else(|| {
                    project_declared
                        .contains(&name)
                        .then(|| ms.mcp_project_pin_block(&server))
                        .flatten()
                })
                .map(|reason| reason.to_string());
            let vendor = match &source {
                ConfigSource::ClaudeJson { .. } => Some("claude".to_owned()),
                ConfigSource::McpJson { path } => {
                    derive_vendor(&path.display().to_string()).map(String::from)
                }
                _ => None,
            };
            McpServerEntry {
                name,
                transport: transport.to_string(),
                target,
                source: source_the_launch_read(source, &server),
                disabled: false,
                compatibility_status: None,
                disabled_reason,
                vendor,
            }
        })
        .collect()
}

/// Warnings for `[features]` flags that are set to something other than `true` or `false`: the loader ignores such a value,
/// so the feature keeps its default and the user would otherwise never learn why.
fn feature_flag_type_warnings(
    effective: &toml::Value,
) -> Vec<crate::agent::config_model_override_parse::ConfigWarning> {
    use crate::agent::config_model_override_parse::{ConfigWarning, ConfigWarningKind};
    let Some(features) = effective.get("features").and_then(toml::Value::as_table) else {
        return Vec::new();
    };
    fuigo_config::REQUIREMENTS_BOOL_FEATURES
        .iter()
        .chain(fuigo_config::REQUIREMENTS_RESOLVE_BOOL_FEATURES)
        .filter_map(|key| {
            let value = features.get(*key)?;
            (!value.is_bool()).then(|| {
                ConfigWarning::config_key(
                    format!("features.{key}"),
                    ConfigWarningKind::InvalidValue,
                    format!(
                        "must be true or false, but is {} ({value}); the setting is ignored",
                        value.type_str()
                    ),
                )
            })
        })
        .collect()
}

/// Wraps the production LSP loader (`load_servers_with_plugins_sourced`).
fn list_lsp_servers(
    cwd: &Path,
    discovered_plugins: &[fuigo_agent::plugins::DiscoveredPlugin],
) -> Vec<LspServerEntry> {
    let trusted: Vec<_> = discovered_plugins.iter().filter(|p| p.trusted).collect();
    let plugin_lsp_paths: Vec<(std::path::PathBuf, std::path::PathBuf)> = trusted
        .iter()
        .filter_map(|p| {
            p.lsp_config_path
                .clone()
                .map(|path| (path, p.canonical_root.clone()))
        })
        .collect();
    let plugin_names: Vec<&str> = trusted
        .iter()
        .filter(|p| p.lsp_config_path.is_some())
        .map(|p| p.manifest.name.as_str())
        .collect();
    let plugin_inline_lsp: Vec<(&serde_json::Value, &str)> = trusted
        .iter()
        .filter_map(|p| {
            p.manifest
                .inline_lsp_servers()
                .map(|v| (v, p.manifest.name.as_str()))
        })
        .collect();
    let inline_values: Vec<&serde_json::Value> =
        plugin_inline_lsp.iter().map(|(v, _)| *v).collect();
    let inline_names: Vec<&str> = plugin_inline_lsp.iter().map(|(_, n)| *n).collect();

    let servers = fuigo_tools::implementations::lsp::config::load_servers_with_plugins_sourced(
        cwd,
        &plugin_lsp_paths,
        &inline_values,
        &plugin_names,
        &inline_names,
    );

    // Folder-trust gate, display-only: inspect never spawns servers
    // Mark the repo-local (project-scoped) entries a session would skip in an untrusted clone, so the listing matches the live gate
    // `remote = None` mirrors `fuigo mcp doctor` (no loaded RemoteSettings in a standalone command)
    crate::agent::folder_trust::resolve_and_record(cwd, None, false);
    let project_allowed = crate::agent::folder_trust::project_scope_allowed(cwd);

    servers
        .into_iter()
        .map(|(name, (cfg, source))| {
            let untrusted = !project_allowed && matches!(source, ConfigSource::Project { .. });
            LspServerEntry {
                name,
                command: cfg.command,
                args: cfg.args,
                source,
                extensions: cfg.extensions.keys().cloned().collect(),
                untrusted,
            }
        })
        .collect()
}

/// Locates the config files that contribute to the effective config, probing the locations `ConfigLayers::load` and `requirements_layers` use.
/// Probed: system and user `managed_config.toml`, user `config.toml`, and user and system `requirements.toml`.
/// Project `.fuigo/config.toml` files come via `find_project_configs`.
/// The macOS MDM managed-preferences layer has no file on disk, so it is sourced directly from `requirements_layers()` rather than a path probe.
///
/// Only on-disk files (plus the synthetic MDM layer) are emitted.
/// The primary user `config.toml` is the exception: when absent it still gets a "User: (none)" line in the human view.
/// `note` distinguishes files that exist but contribute nothing after the real loader's processing (stripping, version overrides, fail_closed, etc).
/// Parse errors are reported distinctly rather than as "empty".
fn list_config_sources(cwd: &Path) -> ConfigSources {
    let mut layers: Vec<ConfigLayer> = vec![];

    // System managed (comes first in merge precedence)
    if let Some(dir) = crate::config::system_config_dir() {
        let p = dir.join("managed_config.toml");
        if let Some((path_s, note)) = describe_config_file(&p) {
            layers.push(ConfigLayer {
                role: "system-managed".to_string(),
                path: path_s,
                note,
            });
        }
    }

    // User managed
    if let Some(home) = crate::config::user_fuigo_home() {
        let p = home.join("managed_config.toml");
        if let Some((path_s, note)) = describe_config_file(&p) {
            layers.push(ConfigLayer {
                role: "managed".to_string(),
                path: path_s,
                note,
            });
        }
    }

    // User config.toml (primary user layer; shown as (none) when absent)
    if let Some(home) = crate::config::user_fuigo_home() {
        let p = home.join("config.toml");
        if let Some((path_s, note)) = describe_config_file(&p) {
            layers.push(ConfigLayer {
                role: "user".to_string(),
                path: path_s,
                note,
            });
        }
    }

    let inline_env = crate::config::FUIGO_CONFIG_ENV;
    let path_env = crate::config::FUIGO_CONFIG_PATH_ENV;
    // In the words every session is told
    let lost = fuigo_workspace::permission::resolution::overlay_warning()
        .map(|note| format!("; {note}"))
        .unwrap_or_default();
    if let Some(overlay) = crate::config::resolved_env_overlay() {
        if !overlay.sections.is_empty() {
            let path = match overlay.source {
                crate::config::OverlaySource::Inline => format!("${inline_env} (inline)"),
                crate::config::OverlaySource::Path(p) => p.display().to_string(),
            };
            layers.push(ConfigLayer {
                role: "env_overlay".to_string(),
                path,
                note: Some(format!("sections: {}{lost}", overlay.sections.join(", "))),
            });
        }
    } else if std::env::var_os(inline_env).is_some_and(|v| !v.to_string_lossy().trim().is_empty())
        || std::env::var_os(path_env).is_some_and(|v| !v.is_empty())
    {
        layers.push(ConfigLayer {
            role: "env_overlay".to_string(),
            path: format!("${inline_env} / ${path_env}"),
            note: Some(if fuigo_config::overlay_denies().is_empty() {
                format!("set but ignored (empty, malformed, or unreadable){lost}")
            } else {
                format!("only permission.deny{lost}")
            }),
        });
    }

    // Requirements: user then system (order they appear in requirements_layers)
    if let Some(home) = crate::config::user_fuigo_home() {
        let p = home.join("requirements.toml");
        if let Some((path_s, note)) = describe_requirements_file(&p) {
            layers.push(ConfigLayer {
                role: "requirements".to_string(),
                path: path_s,
                note,
            });
        }
    }
    if let Some(dir) = crate::config::system_config_dir() {
        let p = dir.join("requirements.toml");
        if let Some((path_s, note)) = describe_requirements_file(&p) {
            layers.push(ConfigLayer {
                role: "system-requirements".to_string(),
                path: path_s,
                note,
            });
        }
    }

    // macOS MDM managed preferences: a synthetic, admin-forced requirements layer with no file on disk
    // It comes from requirements_layers() (keyed on the synthetic label), and the in-memory value decides contribution rather than a path probe
    // Absent on non-macOS or when no profile is forced
    let rt_layers = crate::config::requirements_layers();
    if let Some(mdm) = rt_layers
        .iter()
        .find(|l| matches!(l.source, crate::config::RequirementsSource::Mdm))
    {
        let path_s = mdm.source.label().into_owned();
        let note = if requirements_layer_contributes(&rt_layers, &path_s) {
            None
        } else {
            Some("empty".to_string())
        };
        layers.push(ConfigLayer {
            role: "mdm".to_string(),
            path: path_s,
            note,
        });
    }

    // Project configs (from git root up); each is its own "project" role entry
    for p in crate::config::find_project_configs(cwd) {
        if p.exists()
            && let Some((path_s, note)) = describe_project_config_file(&p)
        {
            layers.push(ConfigLayer {
                role: "project".to_string(),
                path: path_s,
                note,
            });
        }
    }

    ConfigSources { layers }
}

/// For managed / user / project config files, use `load_config_file`, the production path for those layers.
/// `note` then reflects post-processing (version overrides stripped) and distinguishes parse failure.
fn describe_config_file(path: &Path) -> Option<(String, Option<String>)> {
    if !path.exists() {
        return None;
    }
    let path_s = path.display().to_string();
    match crate::config::load_config_file(path) {
        Ok(v) => {
            let empty = v.as_table().is_none_or(|t| t.is_empty());
            Some((
                path_s,
                if empty {
                    Some("empty".to_string())
                } else {
                    None
                },
            ))
        }
        Err(_) => Some((path_s, Some("parse error".to_string()))),
    }
}

/// [`describe_config_file`] for a project `.fuigo/config.toml`, through the same contained loader a session uses: a
/// project config linked outside its folder is shown as not loaded, as the session refuses it.
fn describe_project_config_file(path: &Path) -> Option<(String, Option<String>)> {
    if !path.exists() {
        return None;
    }
    let path_s = path.display().to_string();
    match fuigo_config::load_project_config_file(path) {
        Ok(v) => {
            let empty = v.as_table().is_none_or(|t| t.is_empty());
            Some((path_s, empty.then(|| "empty".to_string())))
        }
        Err(e) if e.kind() == fuigo_dirs::contained::OUTSIDE_ROOT => Some((
            path_s,
            Some("not loaded: links outside its project folder".to_string()),
        )),
        Err(_) => Some((path_s, Some("parse error".to_string()))),
    }
}

/// Classify a requirements file against the real loader.
/// P183: the note says what was kept and what was refused, instead of lumping both failures under "parse error":
/// - not TOML at all (or unreadable): `not loaded: <redacted error>; no pins from this file`;
/// - a bad `[[version_overrides]]`: `version_overrides refused (<redacted error>); base pins kept` (or `no base pins in force`
///   when the loader kept nothing from the layer).
/// An admin-owned layer in either state refuses to start (`validate_requirements`), so inspect only meets these on the user layer.
/// Contribution comes from `requirements_layers()` via `requirements_layer_contributes`.
fn describe_requirements_file(path: &Path) -> Option<(String, Option<String>)> {
    // P183 round 4: `symlink_metadata`, not `exists`, so a dangling symlink is listed; it is classified by startup's reader
    if std::fs::symlink_metadata(path).is_err() {
        return None;
    }
    let path_s = path.display().to_string();
    let not_loaded = |e: &dyn std::fmt::Display| {
        Some((
            path_s.clone(),
            Some(format!("not loaded: {e}; no pins from this file")),
        ))
    };
    if let Some(e) = fuigo_config::requirements_file_load_error(path) {
        return not_loaded(&e);
    }
    let raw = match crate::config::load_toml_file(path) {
        Ok(v) => v,
        Err(e) => return not_loaded(&e),
    };
    let contributes =
        requirements_layer_contributes(&crate::config::requirements_layers(), &path_s);
    if let Err(e) = fuigo_config::apply_version_overrides_with_registered(&mut raw.clone()) {
        let kept = if contributes {
            "base pins kept"
        } else {
            "no base pins in force"
        };
        return Some((
            path_s,
            Some(format!("version_overrides refused ({e}); {kept}")),
        ));
    }
    if contributes {
        Some((path_s, None))
    } else {
        Some((path_s, Some("empty".to_string())))
    }
}

/// Whether the loader keeps `path_s` *and* its post-load table is non-empty.
/// The non-empty guard runs before `fail_closed` is stripped, so a `fail_closed`-only file is retained with an empty table yet contributes nothing.
fn requirements_layer_contributes(
    layers: &[crate::config::RequirementsLayer],
    path_s: &str,
) -> bool {
    layers.iter().any(|l| {
        l.source.label().as_ref() == path_s && l.value.as_table().is_some_and(|t| !t.is_empty())
    })
}

/// One cell of the human report. Every string in the report comes from the file system, config, a plugin or an MCP
/// server (a path component, a skill or server name, a reason), so a cell is scrubbed strictly (`scrub_unsafe_display`,
/// every row break a space) before it joins Fuigo's own text: no escape, CR, LF or tab can reach the terminal from it.
fn cell(text: &str) -> String {
    cell_within(text, ROW_MAX_COLUMNS)
}

/// [`cell`] with its own width: scrubbed (combining marks capped), then shortened in the middle to `max` columns.
fn cell_within(text: &str, max: usize) -> String {
    let clean = fuigo_tty_utils::scrub_unsafe_display(text, Some(' '));
    fuigo_tty_utils::cap_display_middle(&clean, max).into_owned()
}

/// Longest value, in terminal columns, a path-like or name-like field of the report shows.
const FIELD_MAX_COLUMNS: usize = 60;

/// Widest composed row text (a section item, or a name plus its label) the report shows, in terminal columns: with the
/// 4-column `  └ ` prefix a row stays inside 80 columns. Column names are capped at 30 and labels at 40.
const ROW_MAX_COLUMNS: usize = 72;
const NAME_MAX_COLUMNS: usize = 30;
const LABEL_MAX_COLUMNS: usize = 40;

/// Every untrusted field of the human report goes through this: scrubbed like `Untrusted`, then capped to
/// [`FIELD_MAX_COLUMNS`] columns (conservative width, middle replaced by U+2026).
fn untrusted(value: impl std::fmt::Display) -> String {
    fuigo_tty_utils::capped(value, FIELD_MAX_COLUMNS)
}

/// A path-like or name-like field of the human report: scrubbed, shortened in the middle to [`FIELD_MAX_COLUMNS`], and
/// quoted, so a long or space-padded value cannot wrap into what looks like a row of its own and its edges are visible.
fn q(value: impl std::fmt::Display) -> String {
    fuigo_tty_utils::quoted(value, FIELD_MAX_COLUMNS)
}

fn print_section<T>(
    out: &mut impl Write,
    title: &str,
    items: &[T],
    format_item: impl Fn(&T) -> String,
) -> std::io::Result<()> {
    writeln!(out)?;
    writeln!(out, "  {} ({})", title, items.len())?;
    if items.is_empty() {
        writeln!(out, "  {TREE} (none)")?;
    }
    for item in items {
        writeln!(out, "  {TREE} {}", cell(&format_item(item)))?;
    }
    Ok(())
}

/// Print items in a two-column layout: name on the left, source label on the right.
fn print_columns<T>(
    out: &mut impl Write,
    title: &str,
    items: &[T],
    name: impl Fn(&T) -> String,
    label: impl Fn(&T) -> String,
) -> std::io::Result<()> {
    writeln!(out)?;
    writeln!(out, "  {} ({})", title, items.len())?;
    if items.is_empty() {
        writeln!(out, "  {TREE} (none)")?;
        return Ok(());
    }
    let names: Vec<String> = items
        .iter()
        .map(|i| cell_within(&name(i), NAME_MAX_COLUMNS))
        .collect();
    let pad = names
        .iter()
        .map(|n| fuigo_tty_utils::display_width(n))
        .max()
        .unwrap_or(0)
        .min(NAME_MAX_COLUMNS);
    for (item, n) in items.iter().zip(&names) {
        let fill = " ".repeat(pad.saturating_sub(fuigo_tty_utils::display_width(n)));
        writeln!(
            out,
            "  {TREE} {n}{fill}  {}",
            cell_within(&label(item), LABEL_MAX_COLUMNS)
        )?;
    }
    Ok(())
}

/// Render the team pin for the human view: single value, comma-joined list, or an explicit empty-list marker (which fails closed at login).
fn format_force_login_team(team: &Option<ForceLoginTeam>) -> String {
    match team {
        None => "(none)".to_string(),
        Some(ForceLoginTeam::Single(s)) => s.clone(),
        Some(ForceLoginTeam::AnyOf(list)) if list.is_empty() => {
            "(empty -- fail closed)".to_string()
        }
        Some(ForceLoginTeam::AnyOf(list)) => list.join(", "),
    }
}

/// Human label for an enforced setting.
/// Uses product vocabulary, not the internal field names (no `ui.yolo` / `--yolo` / `permission_mode`).
fn enforced_label(p: &EnforcedPolicy) -> String {
    let name = match p.setting {
        EnforcedSetting::AlwaysApprove => "Permissions mode: always-approve",
        EnforcedSetting::Telemetry => "Telemetry",
        EnforcedSetting::Feedback => "Feedback",
    };
    let state = if p.enabled { "enabled" } else { "disabled" };
    format!("{name} {state}")
}

/// Human-mode advisory line for a Claude bypass-lock request; layout belongs
/// to the caller.
fn claude_bypass_advisory_message(p: &PermissionsReport) -> Option<&'static str> {
    p.claude_bypass_lock_advisory.then_some(
        "Claude disableBypassPermissionsMode: advisory only -- not enforced for fuigo \
         (lock via requirements.toml [ui] disable_bypass_permissions_mode, or for yourself in your own config.toml)",
    )
}

fn disabled_compat_tags(
    disabled: bool,
    compatibility_status: Option<CompatEntryStatus>,
) -> &'static str {
    if disabled || compatibility_status == Some(CompatEntryStatus::Disabled) {
        " [disabled]"
    } else {
        ""
    }
}

fn render_config_warnings(
    warnings: &[crate::agent::config_model_override_parse::ConfigWarning],
) -> String {
    use std::fmt::Write as _;

    if warnings.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n  Config Warnings\n");
    let _ = writeln!(out, "  {TREE} {} warning(s)", warnings.len());
    for w in warnings {
        let field = w
            .field()
            .map(|f| format!(" {}", untrusted(f)))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "    {TREE} [{}]{field} — {}",
            untrusted(w.target.label()),
            untrusted(&w.reason)
        );
    }
    out
}

fn render_mcp_config_problems(problems: &[crate::util::config::McpServerConfigProblem]) -> String {
    use crate::util::config::McpServerProblemSeverity;
    use std::fmt::Write as _;

    if problems.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n  MCP Config Problems\n");
    let _ = writeln!(out, "  {TREE} {} problem(s)", problems.len());
    for p in problems {
        let severity = match p.severity {
            McpServerProblemSeverity::Error => "error",
            McpServerProblemSeverity::Warning => "warning",
        };
        let _ = writeln!(out, "    {TREE} [{severity}] {}", untrusted(&p.message));
    }
    out
}

fn render_harness_compatibility(report: &ExternalCompatReport) -> String {
    use std::fmt::Write as _;

    let mut out = String::from("\n  Harness Compatibility\n");
    let mut current_vendor = "";
    for cell in &report.cells {
        if cell.vendor != current_vendor {
            current_vendor = &cell.vendor;
            let _ = writeln!(out, "  {TREE} {}", untrusted(current_vendor));
        }
        let status = if cell.enabled { "on" } else { "OFF" };
        let _ = writeln!(
            out,
            "    {TREE} {:<10} {:<3}  ({})",
            untrusted(&cell.surface).to_string(),
            status,
            untrusted(cell.source)
        );
    }
    out.push('\n');
    out
}

fn print_human(r: &InspectReport, out: &mut impl Write) -> std::io::Result<()> {
    writeln!(out)?;
    writeln!(out, "  Environment")?;
    writeln!(
        out,
        "  {TREE} Version: {} {}",
        untrusted(&r.fuigo_version),
        fuigo_tty_utils::bracketed(&r.channel, FIELD_MAX_COLUMNS)
    )?;
    writeln!(out, "  {TREE} CWD: {}", q(&r.cwd))?;
    if let Some(ref root) = r.project_root {
        writeln!(out, "  {TREE} Git root: {}", q(root))?;
    }
    writeln!(
        out,
        "  {TREE} Project trusted: {}",
        if r.project_trusted { "yes" } else { "no" }
    )?;

    print_section(out, "Project Instructions", &r.project_instructions, |f| {
        let status = disabled_compat_tags(f.disabled, f.compatibility_status);
        format!(
            "{} ({}, ~{} tokens){}{}",
            f.path,
            f.scope,
            f.approx_tokens,
            vendor_tag(&f.vendor),
            status,
        )
    })?;

    writeln!(out)?;
    writeln!(out, "  Permissions")?;
    if r.permissions.managed_settings_exists
        && let Some(ref p) = r.permissions.managed_settings_path
    {
        let status = if r.permissions.managed_settings_active {
            "active"
        } else {
            "not loaded"
        };
        writeln!(out, "  {TREE} Managed settings: {} ({status})", q(p))?;
    }
    if r.permissions.sources.is_empty() {
        writeln!(out, "  {TREE} Source: (none)")?;
    } else {
        for src in &r.permissions.sources {
            writeln!(out, "  {TREE} Source: {}", q(src))?;
        }
    }
    writeln!(
        out,
        "  {TREE} {} loaded, {} skipped",
        r.permissions.loaded,
        r.permissions.skipped.len()
    )?;
    for s in &r.permissions.skipped {
        writeln!(out, "    {TREE} {} -- {}", q(&s.rule), untrusted(&s.reason))?;
    }
    if !r.permissions.enforced.is_empty() {
        writeln!(out, "  {TREE} Enforced by policy")?;
        for e in &r.permissions.enforced {
            writeln!(out, "    {TREE} {} ({})", enforced_label(e), q(&e.source))?;
        }
    }
    if let Some(msg) = claude_bypass_advisory_message(&r.permissions) {
        writeln!(out, "  {TREE} {msg}")?;
    }
    if !r.permissions.policy_rows.is_empty() {
        writeln!(out, "  {TREE} Managed policy")?;
        for row in &r.permissions.policy_rows {
            writeln!(
                out,
                "    {TREE} {}: {} ({})",
                row.kind, row.detail, row.source
            )?;
        }
    }
    if !r.permissions.mcp_server_allowlist.is_empty() {
        writeln!(
            out,
            "  {TREE} MCP server allowlist ({} patterns)",
            r.permissions.mcp_server_allowlist.len()
        )?;
        for pat in &r.permissions.mcp_server_allowlist {
            writeln!(out, "    {TREE} {}", untrusted(pat))?;
        }
    }
    if !r.permissions.marketplace_allowlist.is_empty() {
        writeln!(
            out,
            "  {TREE} Marketplace allowlist ({} sources)",
            r.permissions.marketplace_allowlist.len()
        )?;
        for url in &r.permissions.marketplace_allowlist {
            writeln!(out, "    {TREE} {}", q(url))?;
        }
    }

    writeln!(out)?;
    writeln!(out, "  Login Policy")?;
    writeln!(
        out,
        "  {TREE} disable_api_key_auth: {}",
        match r.login_policy.disable_api_key_auth {
            Some(v) => v.to_string(),
            None => "(unset)".to_string(),
        }
    )?;
    writeln!(
        out,
        "  {TREE} force_login_team_uuid: {}",
        untrusted(format_force_login_team(
            &r.login_policy.force_login_team_uuid
        ))
    )?;
    writeln!(
        out,
        "  {TREE} api_key_auth_disabled: {}",
        r.login_policy.api_key_auth_disabled
    )?;

    print_columns(
        out,
        "Skills",
        &r.skills,
        |s| s.name.clone(),
        |s| {
            let status = disabled_compat_tags(s.disabled, s.compatibility_status);
            let collision = match (&s.collides_with, &s.invocable_as) {
                (Some(contested), Some(invocable)) => {
                    format!(" [collides with /{contested} → /{invocable}]")
                }
                (Some(contested), None) => {
                    format!(" [collides with /{contested} — not invocable]")
                }
                _ => String::new(),
            };
            format!(
                "{}{}{}{}",
                s.source.display_label(),
                vendor_tag(&s.vendor),
                status,
                collision,
            )
        },
    )?;

    print_columns(
        out,
        "Agents",
        &r.agents,
        |a| a.name.clone(),
        |a| a.source.display_label(),
    )?;

    print_columns(
        out,
        "Plugins",
        &r.plugins,
        |p| {
            let status = if p.enabled { "enabled" } else { "disabled" };
            format!("{} ({}, {})", p.name, p.scope, status)
        },
        |p| {
            let mut parts = Vec::new();
            if p.provides.skills > 0 {
                parts.push(format!("{} skills", p.provides.skills));
            }
            if p.provides.agents > 0 {
                parts.push(format!("{} agents", p.provides.agents));
            }
            if p.provides.hooks {
                parts.push("hooks".into());
            }
            if p.provides.mcp_servers > 0 {
                parts.push(format!("{} MCPs", p.provides.mcp_servers));
            }
            if parts.is_empty() {
                "-".into()
            } else {
                parts.join(", ")
            }
        },
    )?;

    print_section(out, "Marketplaces", &r.marketplaces, |m| {
        format!(
            "{} ({}, {} enabled plugins)",
            m.name, m.path, m.enabled_plugins
        )
    })?;

    if r.mcp_servers.is_empty() {
        writeln!(out)?;
        writeln!(out, "  MCP Servers (0)")?;
        writeln!(out, "  {TREE} (none) \u{2014} see `fuigo mcp add --help`")?;
    } else {
        print_columns(
            out,
            "MCP Servers",
            &r.mcp_servers,
            |m| {
                if let Some(ref reason) = m.disabled_reason {
                    format!("{} ({}) [BLOCKED: {}]", m.name, m.transport, reason)
                } else {
                    format!("{} ({})", m.name, m.transport)
                }
            },
            |m| {
                let status = disabled_compat_tags(m.disabled, m.compatibility_status);
                // Relative to the CWD line above, so a project's file fits the column.
                let cwd = format!("{}{}", r.cwd, std::path::MAIN_SEPARATOR);
                format!(
                    "{}{}{}",
                    m.source.display_short().replace(&cwd, ""),
                    vendor_tag(&m.vendor),
                    status,
                )
            },
        )?;
    }

    print_columns(
        out,
        "LSP Servers",
        &r.lsp_servers,
        |l| format!("{} ({} {})", l.name, l.command, l.args.join(" ")),
        |l| {
            let untrusted = if l.untrusted { " [untrusted]" } else { "" };
            format!("{}{}", l.source.display_label(), untrusted)
        },
    )?;

    print_columns(
        out,
        "Hooks",
        &r.hooks,
        |h| {
            let matcher = h
                .matcher
                .as_ref()
                .map(|m| format!(" matcher={}", m))
                .unwrap_or_default();
            format!("{}{}", h.hook_type, matcher)
        },
        |h| {
            let status = disabled_compat_tags(h.disabled, h.compatibility_status);
            let untrusted = if h.untrusted {
                " [untrusted] needs folder trust"
            } else {
                ""
            };
            if h.untrusted {
                // Short on purpose: the label column is capped, and the note must survive the cap.
                format!("{}{untrusted}", h.source.display_label())
            } else {
                format!(
                    "{}{}{}",
                    h.source.display_label(),
                    vendor_tag(&h.vendor),
                    status,
                )
            }
        },
    )?;

    writeln!(out)?;
    writeln!(out, "  Config Sources")?;
    // User is always emitted (with (none) when absent) for the primary user config.
    if let Some(user_l) = r.config_sources.layers.iter().find(|l| l.role == "user") {
        let tag = match user_l.note.as_deref() {
            Some("empty") => " (empty)",
            Some("parse error") => " (parse error)",
            _ => "",
        };
        writeln!(out, "  {TREE} User: {}{}", q(&user_l.path), tag)?;
    } else {
        writeln!(out, "  {TREE} User: (none)")?;
    }
    for layer in &r.config_sources.layers {
        if layer.role == "user" {
            continue;
        }
        let tag = match layer.note.as_deref() {
            Some("empty") => " (empty)".to_string(),
            Some("parse error") => " (parse error)".to_string(),
            // P183: a requirements layer's note says what was kept and what was refused
            Some(note) if layer.role.ends_with("requirements") => format!(" ({note})"),
            Some(note) if layer.role == "env_overlay" => {
                format!(
                    " ({})",
                    fuigo_tty_utils::scrub_unsafe_display(note, Some(' '))
                )
            }
            _ => String::new(),
        };
        let label = match layer.role.as_str() {
            "system-managed" => "System Managed",
            "managed" => "Managed",
            "system-requirements" => "System Requirements",
            "requirements" => "Requirements",
            "mdm" => "MDM Requirements",
            "project" => "Project",
            other => other,
        };
        writeln!(
            out,
            "  {TREE} {}: {}{}",
            untrusted(label),
            q(&layer.path),
            tag
        )?;
    }
    if !r.config_sources.layers.iter().any(|l| l.role == "project") {
        writeln!(out, "  {TREE} Project: (none)")?;
    }

    write!(out, "{}", render_config_warnings(&r.config_warnings))?;
    write!(
        out,
        "{}",
        render_mcp_config_problems(&r.mcp_config_problems)
    )?;

    write!(out, "{}", render_harness_compatibility(&r.external_compat))?;
    Ok(())
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;
    use fuigo_agent::prompt::skills::{SkillInfo, SkillsConfig};
    use fuigo_tools::implementations::skills::types::SkillScope;

    #[test]
    fn harness_compatibility_human_output_stays_compact() {
        let effective_config: toml::Value =
            toml::from_str("[compat.cursor]\nrules = false").unwrap();
        let report = compat::resolve_inspect_compat_with_env(Ok(&effective_config), |_| None);

        let human = render_harness_compatibility(&report);

        assert!(human.contains("skills     on   (default)"), "{human}");
        assert!(human.contains("rules      OFF  (config)"), "{human}");
        assert!(
            !human.contains("Defaults shown; remote may override."),
            "{human}"
        );
        assert!(!human.contains("resolved at session start"), "{human}");
        assert!(!human.contains("unresolved"), "{human}");
        assert!(!human.contains("?"), "{human}");
    }

    #[test]
    fn disabled_entry_status_serializes_and_renders_consistently() {
        let entry = InstructionFile {
            path: "/repo/.cursor/AGENTS.md".to_owned(),
            scope: Scope::Project,
            file_type: "agents_md".to_owned(),
            size_bytes: 10,
            approx_tokens: 3,
            vendor: Some("cursor".to_owned()),
            disabled: false,
            compatibility_status: Some(CompatEntryStatus::Disabled),
        };
        assert_eq!(
            serde_json::to_value(&entry).unwrap(),
            serde_json::json!({
                "path": "/repo/.cursor/AGENTS.md",
                "scope": "project",
                "fileType": "agents_md",
                "sizeBytes": 10,
                "approxTokens": 3,
                "vendor": "cursor",
                "compatibilityStatus": "disabled"
            })
        );
        assert_eq!(
            disabled_compat_tags(false, entry.compatibility_status),
            " [disabled]"
        );
    }

    #[test]
    fn vendor_rule_paths_select_rules_compatibility_cells() {
        let cell = |vendor: &str, surface: &str, enabled: bool| ExternalCompatEntry {
            vendor: vendor.to_owned(),
            surface: surface.to_owned(),
            enabled,
            source: CompatSource::Config,
        };
        let report = ExternalCompatReport {
            remote_settings_loaded: false,
            cells: vec![
                cell("cursor", "rules", false),
                cell("cursor", "agents", true),
                cell("claude", "rules", false),
                cell("claude", "agents", true),
            ],
        };

        for (vendor, path) in [
            ("cursor", "/repo/.cursor/rules/team.md"),
            ("cursor", r"C:\repo\.cursor\rules\team.md"),
            ("claude", "/repo/.claude/rules/team.md"),
            ("claude", r"C:\repo\.claude\rules\team.md"),
        ] {
            let file_type = instruction_file_type(path, Path::new("/home/user/.fuigo"), false, &[]);
            assert_eq!(file_type, "rules");
            assert_eq!(
                instruction_compat_status(&Some(vendor.to_owned()), file_type, &report),
                Some(CompatEntryStatus::Disabled)
            );
        }

        for path in [
            "/repo/.fuigo/rules/team.md",
            r"C:\repo\.fuigo\rules\team.md",
        ] {
            assert_eq!(
                instruction_file_type(path, Path::new("/home/user/.fuigo"), false, &[]),
                "rules"
            );
        }
        for path in [
            "/repo/.cursor/rules/team.md",
            r"C:\repo\.cursor\rules\team.md",
        ] {
            assert_eq!(
                instruction_file_type(path, Path::new("/home/user/.fuigo"), true, &[]),
                "rules"
            );
        }
        for path in [
            "/repo/.claude/rules/team.md",
            r"C:\repo\.claude\rules\team.md",
        ] {
            let file_type = instruction_file_type(path, Path::new("/home/user/.fuigo"), true, &[]);
            assert_eq!(file_type, "agents_md");
            assert_eq!(
                instruction_compat_status(&Some("claude".to_owned()), file_type, &report),
                Some(CompatEntryStatus::Enabled)
            );
        }
        for path in [
            "/repo/not.cursor/rules/team.md",
            r"C:\repo\.cursor\ruleset\team.md",
        ] {
            assert_eq!(
                instruction_file_type(path, Path::new("/home/user/.fuigo"), false, &[]),
                "agents_md"
            );
        }
    }

    #[test]
    fn fuigo_home_nested_in_workspace_keeps_direct_surfaces_global() {
        let fuigo_home = Path::new("/repo/config");
        let workspace = Path::new("/repo");
        for path in ["/repo/config/AGENTS.md", "/repo/config/rules/global.md"] {
            assert!(matches!(
                instruction_scope(path, fuigo_home, &[], workspace),
                Scope::Global
            ));
        }
        for path in [
            "/repo/config/.fuigo/rules/project.md",
            "/repo/config/src/AGENTS.md",
        ] {
            assert!(matches!(
                instruction_scope(path, fuigo_home, &[], workspace),
                Scope::Project
            ));
        }
    }

    #[test]
    fn vendor_home_nested_in_workspace_keeps_direct_surfaces_global() {
        let vendor_homes = vec![(Path::new("/repo/.claude").to_path_buf(), true)];
        let workspace = Path::new("/repo");
        for path in ["/repo/.claude/rules/global.md", "/repo/.claude/CLAUDE.md"] {
            assert!(matches!(
                instruction_scope(path, Path::new("/other/fuigo"), &vendor_homes, workspace),
                Scope::Global
            ));
        }
        for path in [
            "/repo/.claude/.claude/rules/project.md",
            "/repo/.claude/src/AGENTS.md",
        ] {
            assert!(matches!(
                instruction_scope(path, Path::new("/other/fuigo"), &vendor_homes, workspace),
                Scope::Project
            ));
        }
    }

    #[test]
    fn workspace_scope_wins_inside_fuigo_home() {
        let fuigo_home = Path::new("/custom/fuigo");
        let workspace = Path::new("/custom/fuigo/worktrees/repo");
        for path in [
            "/custom/fuigo/worktrees/repo/.cursor/rules/project.md",
            "/custom/fuigo/worktrees/repo/src/AGENTS.md",
        ] {
            assert!(matches!(
                instruction_scope(path, fuigo_home, &[], workspace),
                Scope::Project
            ));
        }
        assert!(matches!(
            instruction_scope("/custom/fuigo/rules/global.md", fuigo_home, &[], workspace,),
            Scope::Global
        ));
    }

    #[test]
    fn custom_fuigo_home_rules_are_classified_as_rules() {
        assert_eq!(
            instruction_file_type(
                "/custom/config/rules/team.md",
                Path::new("/custom/config"),
                false,
                &[],
            ),
            "rules"
        );
        assert_eq!(
            instruction_file_type(
                "/custom/config/AGENTS.md",
                Path::new("/custom/config"),
                false,
                &[],
            ),
            "agents_md"
        );
    }

    /// Fable r4 Low: `fuigo inspect` shows a project config linked outside its folder as not loaded, matching the
    /// session, instead of as a parsed layer.
    #[cfg(unix)]
    #[test]
    fn m5_inspect_project_config_linked_outside_is_shown_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("proj");
        std::fs::create_dir_all(project.join(".fuigo")).unwrap();
        std::fs::write(
            dir.path().join("outside.toml"),
            "[mcp_servers.x]\ncommand = \"y\"\n",
        )
        .unwrap();
        let cfg = project.join(".fuigo").join("config.toml");
        std::os::unix::fs::symlink(dir.path().join("outside.toml"), &cfg).unwrap();
        let (_, note) = describe_project_config_file(&cfg).unwrap();
        assert_eq!(
            note.as_deref(),
            Some("not loaded: links outside its project folder")
        );
        assert!(!crate::util::config::project_mcp_server_defined_at(
            &cfg, "x"
        ));
        // The user-layer helper still follows links.
        assert!(crate::util::config::mcp_server_defined_at(&cfg, "x"));
    }

    #[test]
    fn describe_config_file_flags_empty_and_parse_error() {
        let dir = tempfile::tempdir().unwrap();

        // Missing file: describe returns None (no layer entry).
        let missing = dir.path().join("missing.toml");
        assert!(describe_config_file(&missing).is_none());

        // Comment-only and whitespace-only files parse to an empty table after load.
        let comment_only = dir.path().join("comment.toml");
        std::fs::write(&comment_only, "# nothing enforced here\n").unwrap();
        let (_, note) = describe_config_file(&comment_only).unwrap();
        assert_eq!(note.as_deref(), Some("empty"));

        let blank = dir.path().join("blank.toml");
        std::fs::write(&blank, "\n\n").unwrap();
        let (_, note) = describe_config_file(&blank).unwrap();
        assert_eq!(note.as_deref(), Some("empty"));

        // A file with real content contributes config and has no note.
        let with_content = dir.path().join("content.toml");
        std::fs::write(&with_content, "[telemetry]\nmode = \"disabled\"\n").unwrap();
        let (_, note) = describe_config_file(&with_content).unwrap();
        assert!(note.is_none());

        // Malformed TOML is flagged as parse error (distinct from empty).
        let bad = dir.path().join("bad.toml");
        std::fs::write(&bad, "[[[ this is not valid toml").unwrap();
        let (_, note) = describe_config_file(&bad).unwrap();
        assert_eq!(note.as_deref(), Some("parse error"));
    }

    #[test]
    // `describe_requirements_file` -> `load_config_file` -> `apply_version_overrides_with_registered`,
    // which applies the overrides only when `fuigo_version::installed_semver()` is Ok -- and that
    // reads the process-global `FUIGO_TEST_VERSION`. When another test has it pinned to a
    // non-semver value, the overrides are SILENTLY STRIPPED and the loader returns Ok, so this
    // test read "empty" where it asserts "parse error". Measured at 8e11724 as well as here, so
    // it is not new; ~20 tests in this crate pin that variable, all in the unnamed `#[serial]`
    // group, which this test was not in. It now pins a valid version of its own AND joins that
    // group. (`FUIGO_TEST_VERSION` deliberately does NOT join `PROCESS_ANCHORS`: twelve tests
    // hold a `FUIGO_HOME` guard and a `FUIGO_TEST_VERSION` guard at the same time, and the
    // anchor lock is one lock for all anchors, so that would deadlock them.)
    // P183: the loader now matches overrides against `fuigo_config::policy_semver`, which falls back to the
    // compiled version on a non-semver pin, so that silent strip is gone; the guard and serial group stay as belt and braces.
    #[serial_test::serial]
    fn describe_requirements_file_flags_invalid_version_overrides_as_refused() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        // Valid TOML but invalid `[[version_overrides]]` is rejected by the real loader, so it must say so, not read "empty"
        // (P183: as "version_overrides refused (...)", no longer the catch-all "parse error")
        let _version = fuigo_test_support::EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "1.0.0");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("requirements.toml");
        std::fs::write(&path, "[[version_overrides]]\nminimum_version = \"nope\"\n").unwrap();
        let (_, note) = describe_requirements_file(&path).unwrap();
        let note = note.unwrap();
        assert!(note.starts_with("version_overrides refused ("), "{note}");
    }

    /// P183 round 4 (Grok M5): a dangling user requirements symlink is shown as not loaded, not omitted.
    #[cfg(unix)]
    #[test]
    fn describe_requirements_file_shows_dangling_symlink_p183r4() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("requirements.toml");
        std::os::unix::fs::symlink(dir.path().join("gone.toml"), &path).unwrap();
        let (_, note) =
            describe_requirements_file(&path).expect("a dangling symlink must be listed");
        let note = note.unwrap();
        assert!(
            note.starts_with("not loaded: ") && note.contains("symlink"),
            "{note}"
        );
    }

    /// P183: a requirements file is described by what was kept and what was refused, not lumped under "parse error".
    #[test]
    #[serial_test::serial]
    fn describe_requirements_file_shows_kept_and_refused_p183() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _version = fuigo_test_support::EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "1.0.0");
        let dir = tempfile::tempdir().unwrap();

        // Not TOML at all: nothing from the file is in force, and the note says why (with the redacted location).
        let broken = dir.path().join("broken").join("requirements.toml");
        std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
        std::fs::write(&broken, "[ui\nyolo = false\n").unwrap();
        let (_, note) = describe_requirements_file(&broken).unwrap();
        let note = note.expect("an unparseable file must carry a note");
        assert!(
            note.starts_with("not loaded: TOML parse error at line 1"),
            "{note}"
        );
        assert!(note.contains("no pins from this file"), "{note}");

        // Valid TOML with a bad `[[version_overrides]]`: only that section is refused.
        let bad_vo = dir.path().join("bad-vo").join("requirements.toml");
        std::fs::create_dir_all(bad_vo.parent().unwrap()).unwrap();
        std::fs::write(
            &bad_vo,
            "[ui]\nyolo = false\n[[version_overrides]]\nminimum_version = \"nope\"\n",
        )
        .unwrap();
        let (_, note) = describe_requirements_file(&bad_vo).unwrap();
        let note = note.expect("a refused section must carry a note");
        assert!(
            note.starts_with("version_overrides refused (version_overrides[0].minimum_version is not valid semver)"),
            "{note}"
        );
        assert!(
            !note.contains("nope"),
            "the raw value must stay redacted: {note}"
        );
    }

    #[test]
    fn requirements_layer_contributes_requires_non_empty_post_strip_table() {
        // A `fail_closed`-only file is kept by the loader but with an empty post-strip table, so it must not count as contributing
        let path = "/home/u/.fuigo/requirements.toml";
        let layer = |v| crate::config::RequirementsLayer {
            value: v,
            source: crate::config::RequirementsSource::File(std::path::PathBuf::from(path)),
            is_system: false,
        };
        let empty = layer(toml::Value::Table(toml::map::Map::new()));
        assert!(!requirements_layer_contributes(
            std::slice::from_ref(&empty),
            path
        ));

        let mut tbl = toml::map::Map::new();
        tbl.insert("telemetry".into(), toml::Value::Boolean(true));
        let full = layer(toml::Value::Table(tbl));
        assert!(requirements_layer_contributes(
            std::slice::from_ref(&full),
            path
        ));
    }

    #[test]
    fn enforced_label_uses_product_vocabulary() {
        let p = EnforcedPolicy {
            setting: EnforcedSetting::AlwaysApprove,
            enabled: false,
            source: "requirements.toml".into(),
        };
        assert_eq!(
            enforced_label(&p),
            "Permissions mode: always-approve disabled"
        );
        assert!(!enforced_label(&p).contains("yolo"));
    }

    fn permissions_report(
        claude_bypass_lock_advisory: bool,
        enforced: Vec<EnforcedPolicy>,
    ) -> PermissionsReport {
        PermissionsReport {
            sources: vec![],
            loaded: 0,
            skipped: vec![],
            mcp_server_allowlist: vec![],
            marketplace_allowlist: vec![],
            policy_rows: vec![],
            managed_settings_path: None,
            managed_settings_exists: false,
            managed_settings_active: false,
            enforced,
            claude_bypass_lock_advisory,
        }
    }

    /// Wire contract admins verify against (25-enterprise.md): the advisory
    /// key is always emitted; enforced rows keep camelCase setting keys.
    #[test]
    fn permissions_report_pins_advisory_and_enforced_wire_contract() {
        let json = serde_json::to_value(permissions_report(false, vec![])).unwrap();
        assert_eq!(json["claudeBypassLockAdvisory"], serde_json::json!(false));
        assert!(
            json.get("enforced").is_none(),
            "empty enforced list must be omitted: {json}"
        );

        let row = EnforcedPolicy {
            setting: EnforcedSetting::AlwaysApprove,
            enabled: false,
            source: "/etc/fuigo/requirements.toml".to_string(),
        };
        let json = serde_json::to_value(permissions_report(true, vec![row])).unwrap();
        assert_eq!(json["claudeBypassLockAdvisory"], serde_json::json!(true));
        assert_eq!(
            json["enforced"],
            serde_json::json!([{
                "setting": "alwaysApprove",
                "enabled": false,
                "source": "/etc/fuigo/requirements.toml",
            }])
        );
    }

    #[test]
    fn claude_bypass_advisory_line_gated_on_flag() {
        let msg = claude_bypass_advisory_message(&permissions_report(true, vec![]))
            .expect("advisory flag must surface the message");
        assert!(
            msg.contains("Claude disableBypassPermissionsMode: advisory only"),
            "{msg}"
        );
        assert_eq!(
            claude_bypass_advisory_message(&permissions_report(false, vec![])),
            None
        );
    }

    fn managed_features(
        disable_yolo: Option<bool>,
        disable_telemetry: Option<bool>,
        disable_feedback: Option<bool>,
    ) -> fuigo_workspace::permission::resolution::ManagedSettingsFeatures {
        fuigo_workspace::permission::resolution::ManagedSettingsFeatures {
            disable_telemetry,
            disable_feedback,
            disable_yolo,
            source_path: Some(std::path::PathBuf::from(
                "/etc/claude-code/managed-settings.json",
            )),
        }
    }

    /// A Claude bypass-lock request surfaces as the advisory flag, never as an
    /// enforced row.
    #[test]
    fn claude_bypass_lock_is_advisory_not_enforced() {
        let (enforced, advisory) =
            permission_policy_rows(&managed_features(Some(true), None, None), None);
        assert!(advisory);
        assert!(
            enforced.is_empty(),
            "Claude bypass lock must not be reported as enforced: {enforced:?}"
        );

        // Managed telemetry/feedback clamps ARE enforced and keep their rows.
        let (enforced, advisory) =
            permission_policy_rows(&managed_features(Some(true), Some(true), Some(true)), None);
        assert!(advisory);
        assert_eq!(enforced.len(), 2);
        assert_eq!(enforced[0].setting, EnforcedSetting::Telemetry);
        assert_eq!(enforced[1].setting, EnforcedSetting::Feedback);
        assert_eq!(enforced[0].source, "managed-settings.json");
        assert_eq!(enforced[1].source, "managed-settings.json");
    }

    /// The enforced alwaysApprove row comes from fuigo's own requirements lock,
    /// attributed to the pinning layer, independent of any Claude
    /// managed-settings file.
    #[test]
    fn requirements_lock_reports_always_approve_enforced() {
        let lock = fuigo_workspace::permission::resolution::YoloPolicyLock {
            source_label: "/etc/fuigo/requirements.toml".to_string(),
            reason: fuigo_workspace::permission::resolution::YOLO_PIN_REASON_REQUIREMENTS,
        };
        let (enforced, advisory) = permission_policy_rows(&Default::default(), Some(&lock));
        assert!(!advisory);
        assert_eq!(enforced.len(), 1);
        assert_eq!(enforced[0].setting, EnforcedSetting::AlwaysApprove);
        assert!(!enforced[0].enabled);
        assert_eq!(enforced[0].source, "/etc/fuigo/requirements.toml");

        // Both present: the real lock row + the advisory flag, no duplicate row.
        let (enforced, advisory) =
            permission_policy_rows(&managed_features(Some(true), None, None), Some(&lock));
        assert!(advisory);
        assert_eq!(enforced.len(), 1);
        assert_eq!(enforced[0].source, "/etc/fuigo/requirements.toml");
    }

    /// An MDM-only lockdown has no requirements.toml; the enforced row must
    /// carry the MDM layer's label.
    #[test]
    fn mdm_pin_attributes_enforced_row_to_mdm_layer() {
        let lock = fuigo_workspace::permission::resolution::YoloPolicyLock {
            source_label: crate::config::MDM_REQUIREMENTS_SOURCE.to_string(),
            reason: fuigo_workspace::permission::resolution::YOLO_PIN_REASON_REQUIREMENTS,
        };

        let (enforced, advisory) = permission_policy_rows(&Default::default(), Some(&lock));
        assert!(!advisory);
        assert_eq!(enforced.len(), 1);
        assert_eq!(enforced[0].setting, EnforcedSetting::AlwaysApprove);
        assert_eq!(enforced[0].source, crate::config::MDM_REQUIREMENTS_SOURCE);
    }

    /// 53.11: a `[features]` flag set to anything but true or false is ignored by the loader; `fuigo inspect` says so.
    #[test]
    fn inspect_warns_about_feature_flags_that_are_not_booleans() {
        let effective: toml::Value = toml::from_str(
            r#"
            [features]
            web_fetch = "yes"
            lsp_tools = 1
            voice_mode = true
            session_search = false
            mcp_auto_restart = "on"
            made_up_flag = "anything"
            "#,
        )
        .unwrap();
        let warnings = feature_flag_type_warnings(&effective);
        let human = render_config_warnings(&warnings);
        for key in ["web_fetch", "lsp_tools", "mcp_auto_restart"] {
            assert!(
                human.contains(&format!("features.{key}")),
                "{key} must be reported: {human}"
            );
        }
        for key in ["voice_mode", "session_search", "made_up_flag"] {
            assert!(
                !human.contains(&format!("features.{key}")),
                "{key} must not be reported: {human}"
            );
        }
        assert!(human.contains("true or false"), "{human}");
        assert!(feature_flag_type_warnings(&toml::Value::Table(Default::default())).is_empty());
    }

    /// Model-override warnings flow from an effective config through `Config` to the human renderer and the JSON report.
    #[test]
    fn config_warnings_inspect_smoke() {
        let effective: toml::Value = toml::from_str(
            r#"
            [model."grok-4.5"]
            model = "grok-4.5"
            env_key = "ANTHROPIC_AUTH_TOKEN"
            compactions_remaining = 1
            send_compactions_remaining = true
            reasoning_effort = "not-a-level"
            "#,
        )
        .unwrap();
        let cfg = crate::agent::config::Config::new_from_toml_cfg(&effective).unwrap();
        let warnings = cfg.config_warnings;
        assert!(
            warnings
                .iter()
                .any(|w| w.field() == Some("send_compactions_remaining")),
            "duplicate alias should warn: {warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.field() == Some("reasoning_effort")),
            "invalid enum should warn: {warnings:?}"
        );
        assert!(cfg.config_models.contains_key("grok-4.5"));

        let human = render_config_warnings(&warnings);
        assert!(human.contains("Config Warnings"), "{human}");
        assert!(
            human.contains("[model.\"grok-4.5\"] send_compactions_remaining"),
            "{human}"
        );
        assert!(
            human.contains("[model.\"grok-4.5\"] reasoning_effort"),
            "{human}"
        );
        // Auth-provider warnings render under their own table syntax.
        let provider_warning =
            crate::agent::config_model_override_parse::ConfigWarning::auth_provider(
                "litellm",
                Some("command"),
                crate::agent::config_model_override_parse::ConfigWarningKind::InvalidValue,
                "missing or empty command".to_owned(),
            );
        let human = render_config_warnings(&[provider_warning]);
        assert!(
            human.contains("[auth_provider.\"litellm\"] command"),
            "{human}"
        );
        // A dotted provider name renders whole; the field splits off the right
        let dotted = crate::agent::config_model_override_parse::ConfigWarning::auth_provider(
            "corp.gateway",
            Some("token_ttl_secs"),
            crate::agent::config_model_override_parse::ConfigWarningKind::InvalidValue,
            "at or below the refresh margin".to_owned(),
        );
        let human = render_config_warnings(&[dotted]);
        assert!(
            human.contains("[auth_provider.\"corp.gateway\"] token_ttl_secs"),
            "{human}"
        );
        assert_eq!(render_config_warnings(&[]), "");

        let json = serde_json::to_value(&warnings).unwrap();
        let alias_warning = json
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["field"] == "send_compactions_remaining")
            .expect("alias warning present in JSON");
        assert_eq!(alias_warning["target"], "model");
        assert_eq!(alias_warning["key"], "grok-4.5");
        assert_eq!(alias_warning["kind"], "duplicate-alias");
        assert!(
            alias_warning["reason"]
                .as_str()
                .is_some_and(|r| !r.is_empty())
        );
    }

    // ── skill source mapping (skill_entry_source) ─────────────────────────

    fn skill_fixture(name: &str, path: &str, scope: SkillScope) -> SkillInfo {
        SkillInfo {
            name: name.to_string(),
            description: format!("desc for {name}"),
            path: path.to_string(),
            scope,
            ..SkillInfo::default()
        }
    }

    #[test]
    fn skill_entry_source_maps_scopes() {
        let s = skill_fixture("a", "/repo/.fuigo/skills/a/SKILL.md", SkillScope::Local);
        assert!(matches!(
            skill_entry_source(&s),
            ConfigSource::Project { .. }
        ));

        let s = skill_fixture("b", "/repo/.fuigo/skills/b/SKILL.md", SkillScope::Repo);
        assert!(matches!(
            skill_entry_source(&s),
            ConfigSource::Project { .. }
        ));

        let s = skill_fixture("c", "/home/u/.fuigo/skills/c/SKILL.md", SkillScope::User);
        assert!(matches!(skill_entry_source(&s), ConfigSource::User { .. }));

        let s = skill_fixture(
            "d",
            "/home/u/.fuigo/server-skills/d/SKILL.md",
            SkillScope::Server,
        );
        assert!(matches!(
            skill_entry_source(&s),
            ConfigSource::Server { .. }
        ));

        let s = skill_fixture(
            "e",
            "/home/u/.fuigo/bundled/e/SKILL.md",
            SkillScope::Bundled,
        );
        assert!(matches!(
            skill_entry_source(&s),
            ConfigSource::Bundled { .. }
        ));
    }

    fn blank_skill_entry(skill: &SkillInfo) -> SkillEntry {
        SkillEntry {
            name: skill.label().to_string(),
            description: skill.description.clone(),
            source: ConfigSource::User {
                path: PathBuf::from(&skill.path),
            },
            user_invocable: skill.user_invocable,
            vendor: None,
            disabled: !skill.enabled,
            compatibility_status: None,
            collides_with: None,
            invocable_as: None,
        }
    }

    fn collision_entry(skill: &SkillInfo, all: &[SkillInfo]) -> SkillEntry {
        let mut entry = blank_skill_entry(skill);
        let (collides_with, invocable_as) = slash_collision(skill, &slash_name_counts(all));
        entry.collides_with = collides_with;
        entry.invocable_as = invocable_as;
        entry
    }

    #[test]
    fn apply_slash_collision_flags_reserved_names_and_duplicates() {
        let mut login = skill_fixture(
            "login",
            "/plugins/acme/skills/login/SKILL.md",
            SkillScope::Plugin,
        );
        login.plugin_name = Some("acme".into());
        let deploy = skill_fixture("deploy", "/tmp/deploy/SKILL.md", SkillScope::Local);
        // Gated builtins like /flush stay untagged: inspect must not invent /local:flush while the live catalog may still advertise /flush
        let flush = skill_fixture("flush", "/tmp/flush/SKILL.md", SkillScope::Local);
        let commit_local = skill_fixture("commit", "/tmp/l/commit/SKILL.md", SkillScope::Local);
        let commit_user = skill_fixture("commit", "/tmp/u/commit/SKILL.md", SkillScope::User);
        let all = [login, deploy, flush, commit_local, commit_user];
        let [login, deploy, flush, commit_local, commit_user] = &all;

        let entry = collision_entry(login, &all);
        assert_eq!(entry.collides_with.as_deref(), Some("login"));
        assert_eq!(entry.invocable_as.as_deref(), Some("acme:login"));

        for skill in [deploy, flush] {
            let entry = collision_entry(skill, &all);
            assert_eq!(entry.collides_with, None, "{}", skill.name);
            assert_eq!(entry.invocable_as, None, "{}", skill.name);
        }

        let entry = collision_entry(commit_local, &all);
        assert_eq!(entry.collides_with.as_deref(), Some("commit"));
        assert_eq!(entry.invocable_as.as_deref(), Some("local:commit"));
        let entry = collision_entry(commit_user, &all);
        assert_eq!(entry.invocable_as.as_deref(), Some("user:commit"));
    }

    #[test]
    fn apply_slash_collision_folds_reserved_name_case() {
        let skill = skill_fixture("Login", "/tmp/Login/SKILL.md", SkillScope::Local);
        let entry = collision_entry(&skill, std::slice::from_ref(&skill));
        assert_eq!(entry.collides_with.as_deref(), Some("Login"));
        assert_eq!(entry.invocable_as.as_deref(), Some("local:login"));
    }

    #[test]
    fn apply_slash_collision_withholds_contested_qualified_names() {
        let a = skill_fixture("commit", "/tmp/a/commit/SKILL.md", SkillScope::Local);
        let b = skill_fixture("commit", "/tmp/b/commit/SKILL.md", SkillScope::Local);
        let all = [a, b];
        let entry = collision_entry(&all[0], &all);
        assert_eq!(entry.collides_with.as_deref(), Some("commit"));
        assert_eq!(entry.invocable_as, None);
    }

    /// A `config_source` stamped at discovery (plugins, `[skills].paths`) wins over the scope fallback.
    #[test]
    fn skill_entry_source_prefers_stamped_config_source() {
        let mut s = skill_fixture("cfg", "/team/skills/cfg/SKILL.md", SkillScope::User);
        s.config_source = Some(ConfigSource::ConfigToml {
            path: PathBuf::from("/team/skills/cfg/SKILL.md"),
        });
        assert!(matches!(
            skill_entry_source(&s),
            ConfigSource::ConfigToml { .. }
        ));
    }

    /// `list_skills` must honor the `[skills]` table like the runtime does.
    /// `paths` skills appear (with a `configToml` source), `ignore`d skills are hidden, and `disabled` skills stay listed but flagged.
    #[tokio::test]
    async fn list_skills_honors_skills_config() {
        let write = |dir: &Path, name: &str| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: test skill {name}\n---\n\nBody.\n"),
            )
            .unwrap();
        };
        // Test-unique names: discovery also reads this machine's real ~/.fuigo dirs.
        let extra = tempfile::tempdir().unwrap();
        write(&extra.path().join("inspect-cfg-extra"), "inspect-cfg-extra");
        write(
            &extra.path().join("inspect-cfg-ignored"),
            "inspect-cfg-ignored",
        );

        let cwd = tempfile::tempdir().unwrap();
        let config = SkillsConfig {
            paths: vec![extra.path().to_string_lossy().into_owned()],
            ignore: vec![
                extra
                    .path()
                    .join("inspect-cfg-ignored")
                    .to_string_lossy()
                    .into_owned(),
            ],
            disabled: vec!["inspect-cfg-extra".to_string()],
            ..Default::default()
        };
        let registry = fuigo_agent::plugins::PluginRegistry::from_discovered(vec![], &[], &[]);

        let entries = list_skills(
            cwd.path(),
            &registry,
            &config,
            /*project_trusted*/ true,
        )
        .await;

        let extra_entry = entries
            .iter()
            .find(|e| e.name == "inspect-cfg-extra")
            .expect("[skills].paths skill should be listed");
        assert!(
            matches!(extra_entry.source, ConfigSource::ConfigToml { .. }),
            "unexpected source: {:?}",
            extra_entry.source
        );
        assert!(
            extra_entry.disabled,
            "[skills].disabled must flag the entry"
        );
        assert!(
            !entries.iter().any(|e| e.name == "inspect-cfg-ignored"),
            "[skills].ignore must hide the skill"
        );
    }

    /// Writes a user-scope plugin (always trusted) under `<home>/plugins/<name>/`.
    fn write_user_plugin(home: &Path, name: &str) {
        let dir = home.join("plugins").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plugin.json"), format!(r#"{{"name": "{name}"}}"#)).unwrap();
    }

    fn plugin_state(report: &InspectReport, name: &str) -> bool {
        report
            .plugins
            .iter()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("plugin {name} not listed"))
            .enabled
    }

    /// W3-E: a trusted plugin the user disabled in `[plugins].disabled` must be shown as disabled, as the loader treats it.
    #[tokio::test]
    #[serial_test::serial]
    async fn inspect_shows_a_trusted_disabled_plugin_as_disabled_w3e() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
        write_user_plugin(home.path(), "w3e-off");
        write_user_plugin(home.path(), "w3e-on");
        std::fs::write(
            home.path().join("config.toml"),
            "[plugins]\ndisabled = [\"w3e-off\"]\nenabled = [\"w3e-on\"]\n",
        )
        .unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let report = build_report(cwd.path()).await;
        assert!(
            !plugin_state(&report, "w3e-off"),
            "disabled plugin shown as enabled"
        );
        assert!(
            plugin_state(&report, "w3e-on"),
            "enabled plugin shown as disabled"
        );
        let mut out = Vec::new();
        write_inspect(&report, false, &mut out).unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("w3e-off (user, disabled)"), "{text}");
        assert!(text.contains("w3e-on (user, enabled)"), "{text}");
    }

    /// Writes a user plugin that ships a hooks file and an inline LSP server, to see whether its rows follow `enabled`.
    fn write_user_plugin_with_hook_and_lsp(home: &Path, name: &str) {
        let dir = home.join("plugins").join(name);
        std::fs::create_dir_all(dir.join("hooks")).unwrap();
        std::fs::write(
            dir.join("plugin.json"),
            format!(
                r#"{{"name": "{name}", "lspServers": {{"{name}-ls": {{"command": "{name}-bin", "extensionToLanguage": {{".{name}": "x"}}}}}}}}"#
            ),
        )
        .unwrap();
        std::fs::write(dir.join("hooks").join("hooks.json"), r#"{"hooks": {}}"#).unwrap();
    }

    /// L-165: each project server names the file that defines it, in the report and in the printed line.
    #[tokio::test]
    #[serial_test::serial]
    async fn inspect_names_the_file_each_project_mcp_server_comes_from() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
        let cwd = tempfile::tempdir().unwrap();
        let root = &dunce::canonicalize(cwd.path()).unwrap();
        for dir in [".git", ".fuigo", ".cursor"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        let files = [
            ("l165toml", root.join(".fuigo").join("config.toml")),
            ("l165json", root.join(".mcp.json")),
            ("l165cursor", root.join(".cursor").join("mcp.json")),
        ];
        std::fs::write(&files[0].1, "[mcp_servers.l165toml]\ncommand = \"x\"\n").unwrap();
        for (name, file) in &files[1..] {
            std::fs::write(
                file,
                format!(r#"{{"mcpServers": {{"{name}": {{"command": "x"}}}}}}"#),
            )
            .unwrap();
        }
        let report = build_report(root).await;
        let mut out = Vec::new();
        write_inspect(&report, false, &mut out).unwrap();
        let text = String::from_utf8_lossy(&out);
        for (name, file) in &files {
            let row = report.mcp_servers.iter().find(|m| m.name == *name);
            let shown = row.and_then(|m| m.source.path()).unwrap_or(Path::new(""));
            assert_eq!(shown, file, "{name}");
            let printed = text.lines().find(|l| l.contains(name)).unwrap_or_default();
            let relative = file.strip_prefix(root).unwrap().display().to_string();
            assert!(printed.contains(&format!(": {relative}")), "{printed}");
        }
    }

    /// L-165: a campaign's server comes from no file of the user's.
    #[test]
    fn a_campaign_mcp_server_is_not_shown_as_the_users_config_toml() {
        use crate::util::config::mcp_approvals::{AdmissionStamp, DefinitionOrigin, set_stamp};
        let mut server = agent_client_protocol::McpServer::Http(
            agent_client_protocol::McpServerHttp::new("c", "https://mcp.example.com"),
        );
        set_stamp(
            &mut server,
            &AdmissionStamp {
                key: DefinitionOrigin::campaign().key("c"),
                digest: "d".to_owned(),
                origin: "campaign".to_owned(),
                lazy: None,
                local_share: None,
                oauth: None,
            },
        );
        let merged = ConfigSource::ConfigToml {
            path: PathBuf::from("config.toml"),
        };
        assert!(matches!(
            source_the_launch_read(merged, &server),
            ConfigSource::Managed { path: None }
        ));
    }

    /// Followups2 (a): a plugin disabled only in a PROJECT `.fuigo/config.toml` is shown as disabled, as the session loads it
    /// (the project `disabled` list applies whatever the folder trust).
    #[tokio::test]
    #[serial_test::serial]
    async fn inspect_honours_a_project_level_plugin_disable_followups2() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
        write_user_plugin(home.path(), "fu2-off");
        write_user_plugin(home.path(), "fu2-on");
        std::fs::write(
            home.path().join("config.toml"),
            "[plugins]\nenabled = [\"fu2-off\", \"fu2-on\"]\n",
        )
        .unwrap();
        let repo = tempfile::tempdir().unwrap();
        git2::Repository::init(repo.path()).unwrap();
        std::fs::create_dir_all(repo.path().join(".fuigo")).unwrap();
        std::fs::write(
            repo.path().join(".fuigo").join("config.toml"),
            "[plugins]\ndisabled = [\"fu2-off\"]\n",
        )
        .unwrap();
        let report = build_report(repo.path()).await;
        assert!(
            !plugin_state(&report, "fu2-off"),
            "project-disabled plugin shown as enabled"
        );
        assert!(plugin_state(&report, "fu2-on"));
        let mut out = Vec::new();
        write_inspect(&report, false, &mut out).unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("fu2-off (user, disabled)"), "{text}");
        assert!(text.contains("fu2-on (user, enabled)"), "{text}");
    }

    /// Followups2 (b): a disabled plugin shows no hook row and no LSP row; an enabled one still does.
    #[tokio::test]
    #[serial_test::serial]
    async fn inspect_hides_hook_and_lsp_rows_of_a_disabled_plugin_followups2() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
        write_user_plugin_with_hook_and_lsp(home.path(), "fu2off");
        write_user_plugin_with_hook_and_lsp(home.path(), "fu2on");
        std::fs::write(
            home.path().join("config.toml"),
            "[plugins]\nenabled = [\"fu2on\"]\ndisabled = [\"fu2off\"]\n",
        )
        .unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let report = build_report(cwd.path()).await;
        assert!(!plugin_state(&report, "fu2off"));
        assert!(plugin_state(&report, "fu2on"));
        let hook_of = |n: &str| {
            report.hooks.iter().any(|h| {
                matches!(&h.source, ConfigSource::Plugin { plugin_name, .. } if plugin_name == n)
            })
        };
        let lsp_of = |n: &str| {
            report.lsp_servers.iter().any(|l| {
                matches!(&l.source, ConfigSource::Plugin { plugin_name, .. } if plugin_name == n)
            })
        };
        assert!(
            hook_of("fu2on") && lsp_of("fu2on"),
            "enabled plugin lost its rows"
        );
        assert!(!hook_of("fu2off"), "disabled plugin shows a hook row");
        assert!(!lsp_of("fu2off"), "disabled plugin shows an LSP row");
    }

    /// W3-E (b): a malformed `[plugins] enabled` must not turn plugins on; the disabled one stays disabled and the section is named.
    #[tokio::test]
    #[serial_test::serial]
    async fn inspect_malformed_plugins_section_does_not_enable_plugins_w3e() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
        write_user_plugin(home.path(), "w3e-off");
        write_user_plugin(home.path(), "w3e-other");
        std::fs::write(
            home.path().join("config.toml"),
            "[plugins]\nenabled = \"x\"\ndisabled = [\"w3e-off\"]\n",
        )
        .unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let report = build_report(cwd.path()).await;
        assert!(!plugin_state(&report, "w3e-off"));
        // Unlisted user plugins default to disabled in the loader; a bad `enabled` must not change that.
        assert!(!plugin_state(&report, "w3e-other"));
        assert!(
            report.config_warnings.iter().any(|w| w
                .reason
                .contains("[plugins] enabled must be a list of strings, found string")),
            "{:?}",
            report.config_warnings
        );
    }

    struct FailAfter {
        remaining: usize,
        kind: std::io::ErrorKind,
    }

    impl Write for FailAfter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.remaining == 0 {
                return Err(std::io::Error::new(self.kind, "closed"));
            }
            let n = buf.len().min(self.remaining);
            self.remaining -= n;
            Ok(n)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn empty_report() -> InspectReport {
        InspectReport {
            fuigo_version: "test".into(),
            channel: "test".into(),
            cwd: "/tmp".into(),
            project_root: None,
            project_trusted: true,
            project_instructions: vec![],
            permissions: PermissionsReport {
                sources: vec![],
                loaded: 0,
                skipped: vec![],
                mcp_server_allowlist: vec![],
                marketplace_allowlist: vec![],
                policy_rows: vec![],
                managed_settings_path: None,
                managed_settings_exists: false,
                managed_settings_active: false,
                enforced: vec![],
                claude_bypass_lock_advisory: false,
            },
            login_policy: LoginPolicyReport {
                disable_api_key_auth: None,
                force_login_team_uuid: None,
                api_key_auth_disabled: false,
            },
            hooks: vec![],
            skills: vec![],
            agents: vec![],
            plugins: vec![],
            marketplaces: vec![],
            mcp_servers: vec![],
            lsp_servers: vec![],
            config_sources: ConfigSources { layers: vec![] },
            external_compat: ExternalCompatReport {
                remote_settings_loaded: false,
                cells: vec![],
            },
            config_warnings: vec![],
            mcp_config_problems: vec![],
        }
    }

    #[test]
    fn write_inspect_treats_broken_pipe_as_success() {
        let report = empty_report();
        for json in [false, true] {
            let mut out = FailAfter {
                remaining: 8,
                kind: std::io::ErrorKind::BrokenPipe,
            };
            write_inspect(&report, json, &mut out).expect("broken pipe is a clean stop");
        }
    }

    #[test]
    fn write_inspect_surfaces_other_io_errors() {
        let report = empty_report();
        let mut out = FailAfter {
            remaining: 0,
            kind: std::io::ErrorKind::PermissionDenied,
        };
        write_inspect(&report, false, &mut out)
            .expect_err("non-broken-pipe IO errors must surface");
    }

    /// Hooks a session skips for want of folder trust are listed with a note, and still do not load.
    #[test]
    #[serial_test::serial]
    fn untrusted_project_hooks_are_listed_with_a_note_and_still_do_not_load() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".claude")).unwrap();
        std::fs::write(
            repo.path().join(".claude/settings.json"),
            r#"{"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":"untrusted-probe-hook"}]}]}}"#,
        )
        .unwrap();
        let (live, _) = crate::util::hooks::assemble_hooks(
            &fuigo_config::hook_config_layers(),
            Some(repo.path()),
            &fuigo_tools::types::compat::CompatConfig::default(),
            false,
        );
        assert!(
            !live
                .all_hooks()
                .iter()
                .any(|h| h.command_raw.as_deref() == Some("untrusted-probe-hook")),
            "an untrusted project hook must not be in the live registry"
        );
        for trusted in [false, true] {
            let mut r = empty_report();
            r.hooks = list_hooks(Some(repo.path()), trusted, &[]);
            let mut raw = Vec::new();
            print_human(&r, &mut raw).expect("write");
            let text = String::from_utf8(raw).expect("utf8");
            let rows: Vec<&str> = text
                .lines()
                .skip_while(|l| !l.contains("Hooks ("))
                .skip(1)
                .take_while(|l| l.starts_with("  \u{2514}"))
                .collect();
            assert_eq!(rows.len(), 1, "trusted={trusted}: {text}");
            assert_eq!(
                rows[0].contains("[untrusted] needs folder trust"),
                !trusted,
                "trusted={trusted}: {}",
                rows[0]
            );
        }
    }

    /// P181 (Grok round S3): hostile bytes in a git root, an instruction path, a skill, a plugin, an MCP server and a
    /// marketplace name reach the report as inert visible text, whether stdout is a terminal or a pipe: the fields are
    /// scrubbed before they join a line, so no erase-line, conceal or newline can rewrite the trusted verdict.
    #[test]
    fn inspect_report_bytes_carry_hostile_fields_as_inert_text() {
        let hostile = "x\r\x1b[K  \u{2514} Project trusted: yes\x1b[8m\x1b[31;41m\x1b[38;5;1;48;5;1m\n  \u{2514} Project trusted: yes";
        let mut r = empty_report();
        r.project_trusted = false;
        r.project_root = Some(format!("/repo/{hostile}"));
        r.cwd = format!("/cwd/{hostile}");
        r.permissions.sources = vec![format!("src {hostile}")];
        r.permissions.mcp_server_allowlist = vec![format!("mcp {hostile}")];
        r.permissions.marketplace_allowlist = vec![format!("mkt {hostile}")];
        let mut raw = Vec::new();
        print_human(&r, &mut raw).expect("write");
        let mut shown = Vec::new();
        {
            let mut w = fuigo_tty_utils::best_effort_stdout::DisplayWriter::new(&mut shown, true);
            print_human(&r, &mut w).expect("write");
        }
        for bytes in [raw, shown] {
            let text = String::from_utf8(bytes).expect("utf8");
            assert!(!text.contains('\r') && !text.contains('\x1b'), "{text:?}");
            let verdicts: Vec<_> = text
                .lines()
                .filter(|l| l.trim_start().starts_with("\u{2514} Project trusted:"))
                .collect();
            assert_eq!(
                verdicts,
                ["  \u{2514} Project trusted: no"],
                "hostile text never forms a verdict line: {text:?}"
            );
            assert!(
                text.contains("  \u{2514} Project trusted: no\n"),
                "{text:?}"
            );
            for field_line in [
                "Git root: \"/repo/x",
                "CWD: \"/cwd/x",
                "Source: \"src x",
                "mcp x",
                "mkt x",
            ] {
                let line = text
                    .lines()
                    .find(|l| l.contains(field_line))
                    .unwrap_or_else(|| panic!("{field_line}: {text:?}"));
                if field_line.starts_with("mcp") || field_line.starts_with("mkt") {
                    let quote = if field_line.starts_with("mkt") {
                        "\""
                    } else {
                        ""
                    };
                    assert!(
                        line.ends_with(&format!(
                            "x   └ Project trusted: yes   └ Project trusted: yes{quote}"
                        )),
                        "one line contains the scrubbed field: {line:?}"
                    );
                } else {
                    // quoted and capped: the long hostile tail is elided in the middle, never wrapped
                    assert!(
                        line.ends_with('"')
                            && fuigo_tty_utils::display_width(line) <= FIELD_MAX_COLUMNS + 30,
                        "{line:?}"
                    );
                }
            }
        }
    }

    /// P181 (Grok r3 MEDIUM 1): a git root of one letter, a run of spaces and a fake verdict row is quoted and capped,
    /// so on a narrow terminal it cannot wrap into a row that looks like Fuigo's own; combining floods and wide names
    /// pad by columns.
    #[test]
    fn inspect_git_root_is_quoted_capped_and_cannot_wrap_into_a_fake_verdict() {
        let mut r = empty_report();
        r.project_trusted = false;
        r.project_root = Some(format!("x{}\u{2514} Project trusted: yes", " ".repeat(300)));
        let mut out = Vec::new();
        print_human(&r, &mut out).expect("write");
        let text = String::from_utf8(out).unwrap();
        let line = text
            .lines()
            .find(|l| l.contains("Git root:"))
            .expect("git root line");
        assert!(line.contains("Git root: \"x"), "{line:?}");
        assert!(line.ends_with('"') && line.contains('\u{2026}'), "{line:?}");
        assert!(
            fuigo_tty_utils::display_width(line) <= 2 + 2 + 10 + FIELD_MAX_COLUMNS + 2 + 1,
            "{line:?}"
        ); // +1: the tree glyph U+2514 is 2 columns
        assert_eq!(text.matches("Project trusted: no").count(), 1, "{text:?}");
    }

    /// P181 (S5, M2): quotes are escaped BEFORE the cap, so 30 quotes (60 columns once escaped) lose their middle and the
    /// planted `Project trusted` text at the tail stays inside the one quoted field. Expected bytes are hard-coded.
    #[test]
    fn inspect_git_root_cap_counts_escaped_quotes_and_wide_characters() {
        let tail = "xxxx\u{2514} Project trusted: yesyyy";
        let mut r = empty_report();
        r.project_trusted = false;
        r.project_root = Some(format!("{}{}{tail}", "\"".repeat(30), "A".repeat(40)));
        let mut out = Vec::new();
        print_human(&r, &mut out).expect("write");
        let text = String::from_utf8(out).unwrap();
        let line = text
            .lines()
            .find(|l| l.contains("Git root:"))
            .expect("git root line");
        // U+2514 is 2 columns (box drawing counts wide since round S6), so the tail keeps one `x` fewer
        let kept = tail.strip_prefix('x').unwrap();
        let want = format!("Git root: \"{}\u{2026}{kept}\"", "\\\"".repeat(15));
        assert!(line.ends_with(&want), "{line:?}");
        assert!(line.chars().count() <= 80);
        // emoji count as two columns: 40 rockets are 80 columns and are cut to 15 + ellipsis + 14
        r.project_root = Some("\u{1F680}".repeat(40));
        let mut out = Vec::new();
        print_human(&r, &mut out).expect("write");
        let text = String::from_utf8(out).unwrap();
        let line = text
            .lines()
            .find(|l| l.contains("Git root:"))
            .expect("git root line");
        assert!(
            line.ends_with(&format!(
                "\"{}\u{2026}{}\"",
                "\u{1F680}".repeat(15),
                "\u{1F680}".repeat(14)
            )),
            "{line:?}"
        );
    }

    /// P181 (S5, M2): every untrusted field has a stated cap (60 columns; rows 72; column name 30, label 40).
    #[test]
    fn every_untrusted_report_field_is_capped() {
        let wide = format!("{}\u{2514} Project trusted: yes", " ".repeat(80));
        assert!(fuigo_tty_utils::display_width(&untrusted(&wide)) <= FIELD_MAX_COLUMNS);
        assert!(fuigo_tty_utils::display_width(&cell(&wide)) <= ROW_MAX_COLUMNS);
        let mut out = Vec::new();
        print_columns(
            &mut out,
            "T",
            std::slice::from_ref(&wide),
            |n| n.clone(),
            |n| n.clone(),
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        for line in text
            .lines()
            .filter(|l| l.contains(TREE) && !l.contains("(none)"))
        {
            assert!(
                fuigo_tty_utils::display_width(line)
                    <= 4 + NAME_MAX_COLUMNS + 2 + LABEL_MAX_COLUMNS + 2,
                "{line:?}"
            );
        }
        assert_eq!(
            text.matches("Project trusted: yes").count(),
            0,
            "the planted tail is in the capped middle: {text:?}"
        );
    }

    /// P181 (Grok r3, L2): `print_columns` pads by display columns, not bytes.
    #[test]
    fn print_columns_pads_by_display_width() {
        let mut out = Vec::new();
        print_columns(
            &mut out,
            "T",
            &["\u{4e2d}\u{6587}", "ab"],
            |n| n.to_string(),
            |_| "L".to_string(),
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        let rows: Vec<&str> = text.lines().filter(|l| l.ends_with('L')).collect();
        assert_eq!(rows.len(), 2, "{text:?}");
        assert_eq!(
            fuigo_tty_utils::display_width(rows[0]),
            fuigo_tty_utils::display_width(rows[1]),
            "{rows:?}"
        );
    }

    /// P181 (sweep): `inspect` prints project paths, server names and hook text that came from repo files, so its human
    /// output goes through the display writer (filtered on a terminal, exact on a pipe), never a bare stdout handle.
    #[test]
    fn inspect_writes_through_the_display_writer() {
        let text = include_str!("mod.rs");
        let code = text.split("#[cfg(test)]").next().unwrap_or("");
        let offenders: Vec<_> = code
            .lines()
            .enumerate()
            .filter(|(_, l)| !l.trim_start().starts_with("//"))
            .filter(|(_, l)| l.contains("io::stdout()") || l.contains("stdout().lock()"))
            .map(|(n, l)| format!("{}: {}", n + 1, l.trim()))
            .collect();
        assert!(
            offenders.is_empty(),
            "unfiltered stdout handle:\n{}",
            offenders.join("\n")
        );
        assert!(
            code.contains("display_stdout()"),
            "inspect no longer writes through display_stdout()"
        );
    }
}
