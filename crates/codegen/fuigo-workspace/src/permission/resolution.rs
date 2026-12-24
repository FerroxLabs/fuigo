//! Merges native `.fuigo/config.toml`, managed/enterprise settings, and `.claude` settings into the effective `PermissionConfig`.
//! Also holds the MCP-server and marketplace allowlists and the always-approve policy pin.

use crate::permission::claude_settings::*;
use crate::permission::rules::*;

use std::path::{Path, PathBuf};
use std::str::FromStr;

use tracing::{debug, info, warn};

use crate::permission::types::{
    PatternMode, PermissionConfig, PermissionRule, PromptPolicy, ResolvedBaseMode, RuleAction,
    ToolFilter,
};

/// Whether user/project/local files should apply their own `defaultMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UserDefaultModeLoad {
    /// Apply most-specific user/project/local `defaultMode`.
    Apply,
    /// Managed-settings already owns the mode; load allow/deny/ask only.
    SkipManagedOwns,
}

/// Synthetic rules and skip records for `acceptEdits` / `bypassPermissions`.
///
/// Shared by managed and user-tier application so pin handling cannot drift.
fn synthetic_rules_for_default_mode(
    mode: DefaultPermissionMode,
    policy_block: Option<&str>,
) -> (
    Vec<PermissionRule>,
    Vec<SkippedPermission>,
    bool, /* bypass_blocked */
) {
    let effects = mode.effects();
    let mut rules = Vec::new();
    let mut skipped = Vec::new();
    let mut bypass_blocked = false;

    if effects.bypass_permissions {
        if let Some(reason) = policy_block {
            warn!(
                reason,
                "defaultMode=bypassPermissions ignored: always-approve is locked off"
            );
            bypass_blocked = true;
            skipped.push(SkippedPermission {
                rule: "defaultMode=bypassPermissions".to_string(),
                reason: reason.to_string(),
            });
        } else {
            debug!("defaultMode=bypassPermissions: appending catch-all Allow Any rule");
            rules.push(PermissionRule {
                action: RuleAction::Allow,
                tool: ToolFilter::Any,
                pattern: None,
                pattern_mode: PatternMode::Glob,
            });
        }
    } else if effects.accept_edits {
        debug!("defaultMode=acceptEdits: appending synthetic Allow Edit rule");
        rules.push(PermissionRule {
            action: RuleAction::Allow,
            tool: ToolFilter::Edit,
            pattern: None,
            pattern_mode: PatternMode::Glob,
        });
    }

    (rules, skipped, bypass_blocked)
}

/// Parse a defaultMode string; an unknown value fails safe to [`DefaultPermissionMode::Default`] with a warn and a skip record for `fuigo inspect`.
fn parse_default_mode_claiming_scope(
    raw: &str,
    path: &Path,
    skipped: &mut Vec<SkippedPermission>,
) -> DefaultPermissionMode {
    match DefaultPermissionMode::from_str(raw) {
        Ok(mode) => mode,
        Err(invalid) => {
            warn!(
                path = %path.display(),
                default_mode = %invalid,
                "settings: unrecognized defaultMode value; treating as default (prompt)"
            );
            skipped.push(SkippedPermission {
                rule: format!("defaultMode={invalid}"),
                reason: "unrecognized value; treated as default".to_string(),
            });
            DefaultPermissionMode::Default
        }
    }
}

/// Parse `[permission]` from TOML.
/// Tries compact (`deny = ["Read(...)"]`) first, falls back to verbose (`[[permission.rules]]`).
#[cfg(test)]
pub(crate) fn parse_toml_permission_section_for_test(
    permission_value: &toml::Value,
) -> Vec<PermissionRule> {
    parse_toml_permission_section(permission_value).expect("valid [permission]")
}

fn parse_toml_permission_section(
    permission_value: &toml::Value,
) -> Result<Vec<PermissionRule>, String> {
    parse_toml_permission_section_noting(permission_value, &mut Vec::new())
}

/// [`parse_toml_permission_section`], also collecting each entry it skips into `problems` for the session-open notice.
fn parse_toml_permission_section_noting(
    permission_value: &toml::Value,
    problems: &mut Vec<String>,
) -> Result<Vec<PermissionRule>, String> {
    let mut rules = Vec::new();
    let mut found_compact = false;

    for (action, key) in [
        (RuleAction::Deny, "deny"),
        (RuleAction::Allow, "allow"),
        (RuleAction::Ask, "ask"),
    ] {
        if let Some(value) = permission_value.get(key) {
            let Some(arr) = value.as_array() else {
                // Don't drop a security rule list silently.
                warn!(
                    "permission.{key}: expected an array of rule strings, got {} -- ignored",
                    toml_type_name(value)
                );
                problems.push(format!(
                    "permission.{key}: expected a list of rules, got {}",
                    toml_type_name(value)
                ));
                continue;
            };
            found_compact = true;
            for (i, item) in arr.iter().enumerate() {
                if let Some(s) = item.as_str() {
                    match parse_permission_rule(s, action) {
                        Ok(rule) => rules.push(rule),
                        Err(e) => {
                            warn!("permission.{key}[{i}]: \"{s}\" -- {e}");
                            problems.push(format!(
                                "`{}` ({})",
                                printable(s),
                                printable(&e.to_string())
                            ));
                        }
                    }
                } else {
                    warn!(
                        "permission.{key}[{i}]: expected string, got {}",
                        toml_type_name(item)
                    );
                    problems.push(format!(
                        "permission.{key}[{i}]: expected a string, got {}",
                        toml_type_name(item)
                    ));
                }
            }
        }
    }

    // P183 round 7 (sweep): a layer that writes both forms keeps both; before, `[[permission.rules]]` was ignored next to
    // `deny = [...]`
    if found_compact {
        if let Some(verbose) = permission_value.get("rules") {
            // A bad `rules` list must not take the compact rules down with it (startup refuses it in an admin layer)
            match verbose.clone().try_into::<Vec<PermissionRule>>() {
                Ok(verbose) => rules.extend(verbose),
                Err(e) => {
                    warn!("permission.rules: {e} -- ignored");
                    problems.push(format!("permission.rules ({})", printable(&e.to_string())));
                }
            }
        }
        return Ok(rules);
    }

    permission_value
        .clone()
        .try_into::<PermissionConfig>()
        .map(|config| config.rules)
        .map_err(|e| e.to_string())
}

fn toml_type_name(v: &toml::Value) -> &'static str {
    match v {
        toml::Value::String(_) => "string",
        toml::Value::Integer(_) => "integer",
        toml::Value::Float(_) => "float",
        toml::Value::Boolean(_) => "boolean",
        toml::Value::Datetime(_) => "datetime",
        toml::Value::Array(_) => "array",
        toml::Value::Table(_) => "table",
    }
}

use crate::permission::types::{RequirementSource, Sourced};

/// Try to extract `[permission]` rules from a TOML config value.
fn extract_toml_permissions(
    config: &toml::Value,
    make_source: impl Fn() -> RequirementSource,
) -> Vec<Sourced<PermissionRule>> {
    let Some(permission_value) = config.get("permission") else {
        return Vec::new();
    };
    match parse_toml_permission_section(permission_value) {
        Ok(rules) => {
            let source = make_source();
            if !rules.is_empty() {
                info!(count = rules.len(), %source, "Loaded permission rules");
            }
            rules
                .into_iter()
                .map(|rule| Sourced {
                    value: rule,
                    source: source.clone(),
                })
                .collect()
        }
        Err(e) => {
            let source = make_source();
            warn!(error = %e, %source, "Failed to parse [permission]");
            Vec::new()
        }
    }
}

/// W-SEC-08 (P-63): `[auto_mode] ask_tools` from the user config, the trusted project configs and every managed layer, as
/// `Ask` rules. Tighten only (it can only send a call to the user), so every tier may add to it.
fn auto_ask_tools(values: &[toml::Value]) -> Vec<PermissionRule> {
    let mut rules = Vec::new();
    for value in values {
        let Some(entries) = value
            .get("auto_mode")
            .and_then(|a| a.get("ask_tools"))
            .and_then(toml::Value::as_array)
        else {
            continue;
        };
        for entry in entries {
            match entry
                .as_str()
                .map(|s| parse_permission_rule(s, RuleAction::Ask))
            {
                Some(Ok(rule)) => rules.push(rule),
                Some(Err(e)) => warn!("auto_mode.ask_tools: {e} -- ignored"),
                None => warn!("auto_mode.ask_tools: expected strings -- ignored"),
            }
        }
    }
    rules
}

/// The Fuigo config layers a tighten-only key may come from: the user config, the trusted project configs and every
/// managed layer.
fn config_toml_values(cwd: &Path, project_trusted: bool) -> Vec<toml::Value> {
    let mut values: Vec<toml::Value> = Vec::new();
    if let Some(global) = fuigo_config::user_fuigo_home()
        .map(|g| g.join("config.toml"))
        .filter(|p| p.is_file())
        && let Ok(value) = fuigo_config::load_config_file(&global)
    {
        values.push(value);
    }
    if project_trusted {
        for path in crate::project_config::find_project_configs(cwd) {
            if let Ok(value) = fuigo_config::load_project_config_file(&path) {
                values.push(value);
            }
        }
    }
    values.extend(
        fuigo_config::managed_config_layers()
            .into_iter()
            .map(|layer| layer.value),
    );
    // The requirements layers too: both keys are typed pins there.
    values.extend(
        fuigo_config::requirements_layers()
            .into_iter()
            .map(|layer| layer.value),
    );
    values
}

/// W-SEC-05: one `additionalDirectories` entry as an absolute path (`~` expands to `$HOME`); anything else is ignored.
fn additional_directory(raw: &str, source: &Path) -> Option<PathBuf> {
    let home = || {
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
    };
    let path = match raw.strip_prefix("~/") {
        Some(rest) => home()?.join(rest),
        None if raw == "~" => home()?,
        None => PathBuf::from(raw),
    };
    if path.is_absolute() {
        Some(path)
    } else {
        warn!(path = %source.display(), entry = raw, "additionalDirectories: not an absolute path -- ignored");
        None
    }
}

/// Load `[permission]` rules from requirements.toml layers. Trust keys on the
/// `is_system` flag (set at load, never from `path`): system → `SystemRequirements`,
/// user `~/.fuigo` → `Requirements`, so [`is_admin_source`] trusts only the root tier.
fn load_requirements_permissions() -> Vec<Sourced<PermissionRule>> {
    fuigo_config::requirements_layers()
        .into_iter()
        .flat_map(|layer| {
            let source = if layer.is_system {
                RequirementSource::SystemRequirements {
                    path: PathBuf::from(layer.source.label().as_ref()),
                }
            } else {
                RequirementSource::Requirements {
                    path: PathBuf::from(layer.source.label().as_ref()),
                }
            };
            extract_toml_permissions(&layer.value, || source.clone())
        })
        .collect()
}

/// Load `[permission]` rules from native Fuigo TOML config files:
///
///   * `~/.fuigo/config.toml` (lowest priority)
///   * Each `.fuigo/config.toml` from the git repo root down to `cwd` (highest priority last).
///     The walk matches folder-trust's [`crate::project_config::find_project_configs`], so detector and loader agree on which project configs exist.
///
/// Returns the rules tagged with `RequirementSource::Config`, or empty if no config file contains a `[permission]` section.
fn load_config_toml_permissions(cwd: &Path, project_trusted: bool) -> Vec<Sourced<PermissionRule>> {
    let mut rules = Vec::new();

    // Global `~/.fuigo/config.toml` first (lowest priority within this layer).
    // Gated on user_fuigo_home() so a project's .fuigo/config.toml is never read as global permissions when neither FUIGO_HOME nor a home dir resolves
    if let Some(global_path) = fuigo_config::user_fuigo_home().map(|g| g.join("config.toml"))
        && global_path.is_file()
    {
        match fuigo_config::load_config_file(&global_path) {
            Ok(value) => rules.extend(extract_toml_permissions(&value, || {
                RequirementSource::Config {
                    path: global_path.clone(),
                }
            })),
            Err(e) => {
                warn!(path = %global_path.display(), error = %e, "Failed to load global config.toml")
            }
        }
    }

    // Project-scoped configs walking from git root down to cwd, gated on trust.
    // An untrusted clone must not contribute allow/deny/ask rules via `.fuigo/config.toml` (same gate as project `.claude/settings.json`)
    if project_trusted {
        for path in crate::project_config::find_project_configs(cwd) {
            match fuigo_config::load_project_config_file(&path) {
                Ok(value) => {
                    // u35 t1 (design d2 §2.3): folder trust is decided by the user's own config only.
                    if value.get("folder_trust").is_some() {
                        warn!(path = %path.display(), "[folder_trust] in a project config is ignored; set it in your own ~/.fuigo/config.toml");
                    }
                    rules.extend(extract_toml_permissions(&value, || {
                        RequirementSource::Config { path: path.clone() }
                    }))
                }
                Err(e) => {
                    warn!(path = %path.display(), error = %e, "Failed to load project config.toml")
                }
            }
        }
    }

    rules
}

/// The `FUIGO_CONFIG` / `FUIGO_CONFIG_PATH` overlay's deny `entries` as rules, and the places of those that cannot be
/// applied, never their text.
fn overlay_deny_rules(
    entries: &[fuigo_config::OverlayDeny],
) -> (Vec<Sourced<PermissionRule>>, Vec<String>) {
    let (mut rules, mut bad) = (Vec::new(), Vec::new());
    for fuigo_config::OverlayDeny { source, at, rule } in entries {
        let rule = rule.as_deref();
        let rule = rule.and_then(|text| parse_permission_rule(text, RuleAction::Deny).ok());
        // A pattern that is no glob matches as plain text at most: it stays, and is reported
        let pattern = rule.as_ref().map(|r| r.pattern.as_deref().unwrap_or(""));
        if pattern.is_none_or(|p| glob::Pattern::new(p).is_err()) {
            bad.push(format!("{source} permission.deny[{at}]"));
        }
        let source = RequirementSource::Config {
            path: source.into(),
        };
        rules.extend(rule.map(|value| Sourced { value, source }));
    }
    (rules, bad)
}

/// One note per Fuigo config file whose `[permission]` rules did not all load, for the session-open notice: a file that
/// cannot be loaded, a section that does not parse, the entries that were skipped, and each path rule that can never
/// match. The files and the trust gate are those of [`load_config_toml_permissions`], then the managed config and
/// requirements layers ([`admin_permission_warnings`]). A warning only: every rule that loaded still applies.
pub(crate) fn config_permission_warnings(cwd: &Path, project_trusted: bool) -> Vec<String> {
    let mut files: Vec<(PathBuf, bool)> = fuigo_config::user_fuigo_home()
        .map(|g| g.join("config.toml"))
        .filter(|p| p.is_file())
        .map(|p| (p, false))
        .into_iter()
        .collect();
    if project_trusted {
        for path in crate::project_config::find_project_configs(cwd) {
            if !files.iter().any(|(seen, _)| *seen == path) {
                files.push((path, true));
            }
        }
    }
    let mut out = Vec::new();
    for (path, project) in files {
        let shown = printable(&path.display().to_string());
        let place = format!("in {shown}");
        let loaded = if project {
            fuigo_config::load_project_config_file(&path)
        } else {
            fuigo_config::load_config_file(&path)
        };
        let value = match loaded {
            Ok(value) => value,
            Err(e) => {
                out.push(format!(
                    "The config file {shown} could not be loaded ({}), so its permission rules did not load.",
                    first_line(&e.to_string())
                ));
                continue;
            }
        };
        out.extend(permission_section_warnings(&value, &place));
    }
    out.extend(admin_permission_warnings(
        &fuigo_config::managed_config_layers(),
        &fuigo_config::requirements_layers(),
    ));
    if let Some(home) = fuigo_config::user_fuigo_home() {
        out.extend(user_admin_file_warnings(&home));
    }
    out
}

/// The user-tier managed config and requirements files under `home` that exist but do not load: the loader drops them
/// with only a log line, and their permission rules with them. (A broken system file is the lock-down, told elsewhere.)
pub(crate) fn user_admin_file_warnings(home: &Path) -> Vec<String> {
    let managed = home.join(fuigo_config::MANAGED_CONFIG_FILENAME);
    let managed_error = managed
        .is_file()
        .then(|| fuigo_config::load_config_file(&managed).err())
        .flatten()
        .map(|e| e.to_string());
    let requirements = home.join("requirements.toml");
    let requirements_error = fuigo_config::requirements_file_load_error(&requirements);
    [(managed, managed_error), (requirements, requirements_error)]
        .into_iter()
        .filter_map(|(path, error)| {
            Some(format!(
                "The config file {} could not be loaded ({}), so its permission rules did not load.",
                printable(&path.display().to_string()),
                first_line(&error?)
            ))
        })
        .collect()
}

/// [`config_permission_warnings`] for the managed config and requirements layers, which the loader has already read.
pub(crate) fn admin_permission_warnings(
    managed: &[fuigo_config::ManagedConfigLayer],
    requirements: &[fuigo_config::RequirementsLayer],
) -> Vec<String> {
    let managed = managed
        .iter()
        .map(|layer| (printable(&layer.path.display().to_string()), &layer.value));
    let requirements = requirements
        .iter()
        .map(|layer| (printable(&layer.source.label()), &layer.value));
    managed
        .chain(requirements)
        .flat_map(|(shown, value)| permission_section_warnings(value, &format!("in {shown}")))
        .collect()
}

/// The notes for one config file's `[permission]` section found `place`: a section that does not parse, the entries
/// that were skipped, and each path rule that can never match.
fn permission_section_warnings(value: &toml::Value, place: &str) -> Vec<String> {
    let Some(section) = value.get("permission") else {
        return Vec::new();
    };
    let mut bad = Vec::new();
    match parse_toml_permission_section_noting(section, &mut bad) {
        Ok(rules) => skipped_rules_note(bad, place)
            .into_iter()
            .chain(
                rules
                    .iter()
                    .filter_map(|rule| invalid_path_glob_note(rule, place)),
            )
            .collect(),
        Err(e) => vec![format!(
            "[permission] {place} is not valid ({}), so its permission rules did not load.",
            first_line(&e)
        )],
    }
}

/// The first line of an error, made printable: parser errors quote the offending source line below it.
fn first_line(text: &str) -> String {
    printable(text.lines().next().unwrap_or_default())
}

/// A Read/Edit/Grep rule whose pattern is no valid glob: `CompiledPolicy::new` drops its matcher, so the rule matches
/// no path at all. One note per such rule; `place` says where it came from ("in <file>", "on the command line").
pub(crate) fn invalid_path_glob_note(rule: &PermissionRule, place: &str) -> Option<String> {
    let tool = match rule.tool {
        ToolFilter::Read => "Read",
        ToolFilter::Edit => "Edit",
        ToolFilter::Grep => "Grep",
        _ => return None,
    };
    let pattern = rule.pattern.as_deref().filter(|p| *p != "*")?;
    let error = glob::Pattern::new(pattern).err()?;
    let action = match rule.action {
        RuleAction::Allow => "allow",
        RuleAction::Deny => "deny",
        RuleAction::Ask => "ask",
    };
    Some(format!(
        "The {action} rule {tool}({}) {place} has an invalid path pattern ({}), so it matches nothing.",
        printable(pattern),
        printable(&error.to_string())
    ))
}

/// The `--allow`/`--deny` notes of this process: the interactive TUI has no stderr, so they are told at session open.
static CLI_RULE_NOTES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// Record what the interactive `--allow`/`--deny` rules lose (a rule that does not parse is skipped; a path rule with an
/// invalid pattern matches nothing), for every session-open notice of this process. Headless refuses instead.
pub fn note_cli_rule_problems(allow: &[String], deny: &[String]) {
    let _ = CLI_RULE_NOTES.set(cli_rule_notes(allow, deny));
}

/// The notes [`note_cli_rule_problems`] recorded; empty when it was never called.
pub(crate) fn cli_rule_warnings() -> Vec<String> {
    CLI_RULE_NOTES.get().cloned().unwrap_or_default()
}

pub(crate) fn cli_rule_notes(allow: &[String], deny: &[String]) -> Vec<String> {
    const PLACE: &str = "on the command line";
    let (mut bad, mut globs) = (Vec::new(), Vec::new());
    for (flag, action, list) in [
        ("--deny", RuleAction::Deny, deny),
        ("--allow", RuleAction::Allow, allow),
    ] {
        for text in list {
            match parse_permission_rule(text, action) {
                Ok(rule) => globs.extend(invalid_path_glob_note(&rule, PLACE)),
                Err(e) => bad.push(format!(
                    "{flag} `{}` ({})",
                    printable(text),
                    printable(&e.to_string())
                )),
            }
        }
    }
    let mut out: Vec<String> = skipped_rules_note(bad, PLACE).into_iter().collect();
    out.extend(globs);
    out
}

/// One note for everything the config overlay loses, malformed deny rules included: names and places, never a value.
pub fn overlay_warning() -> Option<String> {
    overlay_note(
        fuigo_config::overlay_losses(),
        fuigo_config::overlay_denies(),
    )
}

fn overlay_note(mut lost: Vec<String>, denies: &[fuigo_config::OverlayDeny]) -> Option<String> {
    lost.extend(overlay_deny_rules(denies).1);
    lost.sort_unstable();
    let more = match lost.len().saturating_sub(MAX_REPORTED_RULES) {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    lost.truncate(MAX_REPORTED_RULES);
    (!lost.is_empty()).then(|| {
        format!(
            "Config overlay: ignored {}{more} (not allowed there, or not valid).",
            lost.join(", ")
        )
    })
}

fn managed_config_permissions(
    layers: &[fuigo_config::ManagedConfigLayer],
) -> Vec<Sourced<PermissionRule>> {
    layers
        .iter()
        .flat_map(|layer| {
            extract_toml_permissions(&layer.value, || RequirementSource::ManagedConfig {
                path: layer.path.clone(),
            })
        })
        .collect()
}

// ═════════════════════════════════════════════════════════════════════════════
// Fallback Resolver
// ═════════════════════════════════════════════════════════════════════════════

/// Resolve permission config, merging native Fuigo and Claude sources.
/// Evaluation is order-independent (deny > ask > allow); merge order affects provenance display only.
///
/// `defaultMode: "acceptEdits"` in Claude settings generates a synthetic `Allow Edit` rule appended to the Claude rules.
///
/// `project_trusted` gates project-tier `.claude/settings.json` and `.fuigo/config.toml` permission rules (mirrors [`load_claude_env_with_project`]).
/// Global/user/admin tiers always load.
/// Callers pass the folder-trust bridge verdict for local sessions; hub/cloud defaults trusted.
pub async fn resolve_permission_config_with_fallback(
    cwd: &Path,
    project_trusted: bool,
) -> Option<PermissionConfig> {
    resolve_permission_config_with_fallback_launch(cwd, project_trusted, None).await
}

/// [`resolve_permission_config_with_fallback`] with a session's launch policy file added beside the process one.
pub async fn resolve_permission_config_with_fallback_launch(
    cwd: &Path,
    project_trusted: bool,
    session_policy: Option<&crate::permission::launch_policy::LaunchPolicy>,
) -> Option<PermissionConfig> {
    let lock = yolo_policy_lock();
    resolve_permissions_with_provenance_inner(
        cwd,
        ResolveInputs::live_with_session(
            project_trusted,
            lock.as_ref().map(|lock| lock.reason),
            session_policy,
        ),
    )
    .await
    .map(|r| r.config)
}

/// R-115(1): the block-outside switch's extra writable roots for the folder `cwd`, as the strict check seals them:
/// `additionalDirectories` from the user and managed tiers only (the resolution without the project tier), with the
/// broad ones dropped ([`switch_roots_from`]).
pub fn block_outside_extra_roots(cwd: &Path) -> Vec<PathBuf> {
    use futures::FutureExt as _;
    // The resolution never awaits, so one poll finishes it; were it ever to pend, no extra root is granted (fails closed).
    let dirs = resolve_permission_config_with_fallback(cwd, false)
        .now_or_never()
        .flatten()
        .map(|config| config.additional_directories)
        .unwrap_or_default();
    switch_roots_from(dirs, fuigo_dirs::home_dir().as_deref())
}

/// `dirs` canonicalized, without the broad ones the strict check ignores (`/`, a first-level folder, `$HOME`;
/// `OutsideGuard::evaluate`), so the sandbox never grants a root the strict check would refuse.
pub(crate) fn switch_roots_from(dirs: Vec<PathBuf>, home: Option<&Path>) -> Vec<PathBuf> {
    let home = home.map(|h| dunce::canonicalize(h).unwrap_or_else(|_| h.to_path_buf()));
    dirs.into_iter()
        .map(|dir| dunce::canonicalize(&dir).unwrap_or(dir))
        .filter(|dir| dir.components().count() > 2 && home.as_deref() != Some(dir.as_path()))
        .collect()
}

/// u35 t1 (design d2 §3.4): what a session's permission policy is built from besides the folder's own layer: the
/// session folder, the CLI's `--allow`/`--deny` rules and the client's permission-mode hint. Passed to the
/// permission manager beside the config built from it, so the manager can build the policy with and without the
/// project tier and rebuild it when folder trust changes.
#[derive(Debug, Clone)]
pub struct SessionPolicyInputs {
    pub cwd: std::path::PathBuf,
    pub cli_rules: Vec<crate::permission::types::PermissionRule>,
    pub mode_hint: Option<String>,
    pub yolo_pin: Option<&'static str>,
    /// The session's launch policy file (`_meta` path + sha256), pinned; `None` for an ungoverned session.
    pub session_policy: Option<std::sync::Arc<crate::permission::launch_policy::LaunchPolicy>>,
}

/// The session permission config: the layered resolution for `inputs.cwd` (its project tier only when
/// `project_trusted`), the CLI rules first, then the mode hint.
pub async fn resolve_session_policy(
    inputs: &SessionPolicyInputs,
    project_trusted: bool,
) -> Option<PermissionConfig> {
    let mut config = resolve_permission_config_with_fallback_launch(
        &inputs.cwd,
        project_trusted,
        inputs.session_policy.as_deref(),
    )
    .await;
    if !inputs.cli_rules.is_empty() {
        match &mut config {
            Some(config) => {
                let mut merged = inputs.cli_rules.clone();
                merged.append(&mut config.rules);
                config.rules = merged;
            }
            None => config = Some(PermissionConfig::new(inputs.cli_rules.clone())),
        }
    }
    apply_permission_mode_hint(&mut config, inputs.mode_hint.as_deref(), inputs.yolo_pin);
    config
}

/// Wire value a client sets in `startupHints.permissionMode` to pre-declare an allow answer for permission prompts.
/// Meant for headless sessions where no client is attached on agent-initiated turns.
///
/// **Trust model:** any authenticated client that can create or cold-load the session can stamp this; there is no separate trusted-stamper tier.
/// Per ACP, `session/request_permission` answers are the client's to give and clients MAY auto-allow.
/// Stamping grants nothing a client could not get by staying connected and answering allow to every prompt.
/// The hint adds one thing: agent-initiated turns keep resolving after the client hangs up.
/// It never weakens rule enforcement: deny rules and pre-prompt rejections are decided before the prompt gate.
/// The always-approve pin (`[ui] disable_bypass_permissions_mode`) kills it fleet-wide, and an explicitly configured `defaultMode` outranks it.
pub const PERMISSION_MODE_ALWAYS_ALLOW: &str = "alwaysAllow";

/// Apply a client-requested `startupHints.permissionMode` to the resolved session permission config.
/// Only [`PERMISSION_MODE_ALWAYS_ALLOW`] is honored (see its trust-model note).
/// It applies only when always-approve is not pinned off by managed policy (`policy_block`).
/// It also requires that no settings layer explicitly configured `permissions.defaultMode`.
/// That check keys on [`PermissionConfig::default_mode_configured`], not on `prompt_policy`.
/// Explicit `default` / `plan` / `acceptEdits` and invalid fail-safe modes all project to `Ask` and must not be upgraded.
/// Returns whether the hint was applied.
pub fn apply_permission_mode_hint(
    config: &mut Option<PermissionConfig>,
    requested: Option<&str>,
    policy_block: Option<&'static str>,
) -> bool {
    let Some(mode) = requested else { return false };
    if mode != PERMISSION_MODE_ALWAYS_ALLOW {
        warn!(mode, "unrecognized startupHints.permissionMode ignored");
        return false;
    }
    if let Some(reason) = policy_block {
        warn!(
            reason,
            "startupHints.permissionMode=alwaysAllow ignored: always-approve is locked off"
        );
        return false;
    }
    let config = config.get_or_insert_with(|| PermissionConfig::new(Vec::new()));
    if config.deny_instead_of_prompting {
        warn!(
            "startupHints.permissionMode=alwaysAllow ignored: permissions.denyInsteadOfPrompting is set"
        );
        return false;
    }
    if config.default_mode_configured {
        warn!(
            prompt_policy = ?config.prompt_policy,
            "startupHints.permissionMode=alwaysAllow ignored: permissions.defaultMode is explicitly configured"
        );
        return false;
    }
    config.prompt_policy = PromptPolicy::Allow;
    info!("session permission prompts resolve as allow (startupHints.permissionMode)");
    true
}

/// Patterns of `Deny` rules that forbid *reading* a path: those on `Read`, `Grep`, or `Any` (the tools that return file contents).
/// Write-only denies (`Edit`/`Write`/`Bash`) and non-deny actions are excluded.
///
/// Public so a caller holding the manager's *effective* config (managed, claude fallback, CLI `--deny`) can derive Grep's ripgrep excludes from it.
/// Re-resolving would see managed-only rules and miss CLI read denies.
pub fn deny_read_globs_from_config(config: &PermissionConfig) -> Vec<String> {
    config
        .rules
        .iter()
        .filter(|r| {
            r.action == RuleAction::Deny
                && matches!(
                    r.tool,
                    ToolFilter::Read | ToolFilter::Grep | ToolFilter::Any
                )
        })
        .filter_map(|r| r.pattern.clone())
        .collect()
}

/// Result of permission resolution with provenance metadata.
pub struct ResolvedPermissions {
    pub config: PermissionConfig,
    /// `sources[i]` is where `config.rules[i]` came from.
    pub sources: Vec<RequirementSource>,
    /// Rules from `.claude/settings.json` that couldn't be parsed (empty for TOML).
    pub skipped: Vec<SkippedPermission>,
}

/// A permission rule that was recognized but not loaded.
pub struct SkippedPermission {
    pub rule: String,
    pub reason: String,
}

fn tag_with_source(
    target: &mut Vec<Sourced<PermissionRule>>,
    rules: Vec<PermissionRule>,
    source: RequirementSource,
) {
    target.extend(rules.into_iter().map(|rule| Sourced {
        value: rule,
        source: source.clone(),
    }));
}

/// Whether an Allow rule is a blanket `--yolo` substitute the pin must drop.
/// That means a catch-all on `Any` or on a freeform authority dimension (Bash/MCP/WebFetch/AgentMessage); Read/Edit/Grep catch-alls survive.
pub fn is_catchall_allow(rule: &PermissionRule) -> bool {
    if rule.action != RuleAction::Allow {
        return false;
    }
    if matches!(
        rule.tool,
        ToolFilter::Read | ToolFilter::Edit | ToolFilter::Grep
    ) {
        return false;
    }
    crate::permission::policy::rule_is_catchall(rule)
}

/// Root-owned tiers whose catch-all allows survive the pin (managed-settings, system requirements).
/// Keyed on provenance, never a spoofable `path`.
fn is_admin_source(source: &RequirementSource) -> bool {
    matches!(
        source,
        RequirementSource::SystemRequirements { .. } | RequirementSource::ManagedSettings { .. }
    )
}

/// Under the pin, drop untrusted catch-all Allow rules (they substitute for the blocked `--yolo`); keep admin-tier ones.
/// Records each drop for `fuigo inspect`.
fn drop_untrusted_catchall_allows(
    rules: Vec<Sourced<PermissionRule>>,
    policy_block: Option<&'static str>,
    skipped: &mut Vec<SkippedPermission>,
) -> Vec<Sourced<PermissionRule>> {
    let Some(reason) = policy_block else {
        return rules;
    };
    rules
        .into_iter()
        .filter(|sourced| {
            if is_catchall_allow(&sourced.value) && !is_admin_source(&sourced.source) {
                warn!(
                    source = %sourced.source,
                    reason,
                    "catch-all allow rule ignored: always-approve is locked off"
                );
                skipped.push(SkippedPermission {
                    rule: format!(
                        "allow {} (catch-all)",
                        sourced.value.pattern.as_deref().unwrap_or("*")
                    ),
                    reason: reason.to_string(),
                });
                false
            } else {
                true
            }
        })
        .collect()
}

/// Inputs to [`resolve_permissions_with_provenance_inner`].
/// Production uses [`ResolveInputs::live`]; tests construct the fields directly so they never read the host's real managed files.
struct ResolveInputs<'a> {
    policy_block: Option<&'static str>,
    managed: &'a ManagedSettings,
    managed_config_rules: Vec<Sourced<PermissionRule>>,
    /// Deny rules of the config overlay ([`overlay_deny_rules`]).
    overlay_rules: Vec<Sourced<PermissionRule>>,
    /// Folder-trust verdict for `cwd`.
    /// When false, project-tier `.claude/settings.json` / `.fuigo/config.toml` permission rules are dropped (global/user/admin tiers still load).
    project_trusted: bool,
    /// Launch policy rules (process file, then the session's), tagged with their source. Empty without a launch policy.
    launch_rules: Vec<Sourced<PermissionRule>>,
}

impl ResolveInputs<'static> {
    fn live(project_trusted: bool, policy_block: Option<&'static str>) -> Self {
        Self::live_with_session(project_trusted, policy_block, None)
    }

    fn live_with_session(
        project_trusted: bool,
        policy_block: Option<&'static str>,
        session_policy: Option<&crate::permission::launch_policy::LaunchPolicy>,
    ) -> Self {
        Self {
            policy_block,
            managed: managed_settings(),
            managed_config_rules: managed_config_permissions(&fuigo_config::managed_config_layers()),
            overlay_rules: overlay_deny_rules(fuigo_config::overlay_denies()).0,
            project_trusted,
            launch_rules: launch_policy_rules(session_policy),
        }
    }
}

/// The process launch policy's rules, then the session's (a session naming the process file adds nothing twice).
fn launch_policy_rules(
    session_policy: Option<&crate::permission::launch_policy::LaunchPolicy>,
) -> Vec<Sourced<PermissionRule>> {
    use crate::permission::launch_policy::{LaunchScope, process};
    let process = process();
    if process.is_none() && session_policy.is_none() {
        return Vec::new();
    }
    let mut rules = Vec::new();
    if let Some(policy) = process {
        tag_with_source(
            &mut rules,
            policy.rules.clone(),
            policy.source(LaunchScope::Process),
        );
    }
    if let Some(policy) = session_policy
        && process.is_none_or(|p| p.sha256 != policy.sha256 || p.path != policy.path)
    {
        tag_with_source(
            &mut rules,
            policy.rules.clone(),
            policy.source(LaunchScope::Session),
        );
    }
    rules
}

/// Collect permission rules from every source, keeping each rule's origin.
/// Sources: requirements.toml, managed-settings.json, managed_config.toml, config.toml, the denies of the `FUIGO_CONFIG`
/// overlay, and .claude/settings.json.
/// A deny always wins over an ask, and an ask over an allow, no matter which file a rule comes from.
/// The source order above only affects how origins are displayed.
///
/// Rules are read when a session starts.
/// Changes take effect in the next session.
///
/// `permissions.defaultMode` from **managed-settings** outranks user/project/local for the *mode* scalar (managed scope wins).
/// User-tier defaultMode is applied only when managed does not set one.
///
/// **Always-approve (yolo) is independent of defaultMode.**
/// Session always-approve still auto-approves before [`PromptPolicy::Deny`] (`dontAsk`) is consulted, so it outranks `defaultMode`.
/// The exception: bypass pinned off via fuigo `requirements.toml` (`[ui] disable_bypass_permissions_mode = true`).
/// Pair managed `dontAsk` with that pin when org policy must not be bypassable by `--always-approve`.
///
/// `project_trusted` gates project-tier Claude settings and `.fuigo/config.toml` permission rules just as [`load_claude_env_with_project`] gates env.
/// An untrusted clone could otherwise ship `defaultMode: bypassPermissions` or broad allow rules and disable approval prompts.
pub async fn resolve_permissions_with_provenance(
    cwd: &Path,
    project_trusted: bool,
) -> Option<ResolvedPermissions> {
    let lock = yolo_policy_lock();
    resolve_permissions_with_provenance_pinned(cwd, project_trusted, lock.as_ref()).await
}

/// [`resolve_permissions_with_provenance`] with a caller-supplied pin, so the `fuigo inspect` report reads the pin once and cannot contradict itself.
pub async fn resolve_permissions_with_provenance_pinned(
    cwd: &Path,
    project_trusted: bool,
    yolo_lock: Option<&YoloPolicyLock>,
) -> Option<ResolvedPermissions> {
    resolve_permissions_with_provenance_inner(
        cwd,
        ResolveInputs::live(project_trusted, yolo_lock.map(|lock| lock.reason)),
    )
    .await
}

async fn resolve_permissions_with_provenance_inner(
    cwd: &Path,
    inputs: ResolveInputs<'_>,
) -> Option<ResolvedPermissions> {
    let ResolveInputs {
        policy_block,
        managed,
        managed_config_rules,
        overlay_rules,
        project_trusted,
        launch_rules,
    } = inputs;
    let config_toml_rules = load_config_toml_permissions(cwd, project_trusted);
    let toml_values = config_toml_values(cwd, project_trusted);
    let ask_tools = auto_ask_tools(&toml_values);

    // Managed defaultMode wins; skip user-tier defaultMode application so a project acceptEdits cannot loosen a managed dontAsk/auto/default
    let managed_mode = managed.default_mode;
    let user_mode_load = if managed_mode.is_some() {
        UserDefaultModeLoad::SkipManagedOwns
    } else {
        UserDefaultModeLoad::Apply
    };

    // Phase 2 cutoff: skip the .claude/ fallback once the user has imported.
    // Native config-derived permissions still apply.
    let skip_claude = is_claude_import_marked_with_log("resolve_permissions_with_provenance");
    let settings_json = if skip_claude {
        None
    } else {
        resolve_claude_settings_inner(cwd, project_trusted, policy_block, user_mode_load)
    };

    // W-SEC-06: any tier may turn prompts into denials; applied after every `defaultMode`, managed included.
    let deny_instead = managed.deny_instead_of_prompting
        || settings_json
            .as_ref()
            .is_some_and(|(config, _, _)| config.deny_instead_of_prompting);
    // W-SEC-05: the strict flag from any tier (tighten only); extra roots from the user and managed tiers only.
    let block_outside = managed.block_writes_outside
        || settings_json
            .as_ref()
            .is_some_and(|(config, _, _)| config.block_writes_outside)
        || toml_values.iter().any(|value| {
            value
                .get("permission")
                .and_then(|p| p.get("block_writes_outside_working_directories"))
                .and_then(toml::Value::as_bool)
                == Some(true)
        });
    let mut additional_directories = managed.additional_directories.clone();
    if let Some((config, _, _)) = &settings_json {
        additional_directories.extend(config.additional_directories.iter().cloned());
    }

    let mut all_rules: Vec<Sourced<PermissionRule>> = Vec::new();
    all_rules.extend(load_requirements_permissions());
    all_rules.extend(managed.permissions.clone());

    let mut skipped = Vec::new();
    let mut prompt_policy = PromptPolicy::default();
    let mut default_mode_configured = false;
    let mut resolved_base = ResolvedBaseMode::Default;

    // Apply managed defaultMode synthetics and prompt policy (highest mode tier)
    if let Some(mode) = managed_mode {
        default_mode_configured = true;
        prompt_policy = mode.effects().prompt_policy;
        let managed_path = managed
            .features
            .source_path
            .clone()
            .unwrap_or_else(|| PathBuf::from("managed-settings.json"));
        let source = RequirementSource::ManagedSettings { path: managed_path };
        let (syn_rules, syn_skipped, blocked) =
            synthetic_rules_for_default_mode(mode, policy_block);
        if !blocked {
            resolved_base = mode.resolved_base();
        }
        skipped.extend(syn_skipped);
        for rule in syn_rules {
            all_rules.push(Sourced {
                value: rule,
                source: source.clone(),
            });
        }
    }

    all_rules.extend(managed_config_rules);
    all_rules.extend(config_toml_rules);
    all_rules.extend(overlay_rules);
    if let Some((config, skipped_rules, path)) = settings_json {
        skipped.extend(skipped_rules);
        // User-tier prompt_policy only when managed did not set defaultMode.
        if managed_mode.is_none() {
            prompt_policy = config.prompt_policy;
            default_mode_configured = config.default_mode_configured;
            resolved_base = config.resolved_base;
        }
        tag_with_source(
            &mut all_rules,
            config.rules,
            RequirementSource::Settings { path },
        );
    }

    all_rules.extend(launch_rules);
    if deny_instead {
        prompt_policy = PromptPolicy::Deny;
    }

    // Must run while provenance is in scope (discarded by the unzip below)
    // CLI `--allow '*'` is filtered at its own merge site (acp_session)
    let all_rules = drop_untrusted_catchall_allows(all_rules, policy_block, &mut skipped);
    let launch_rules: Vec<PermissionRule> = all_rules
        .iter()
        .filter(|s| matches!(s.source, RequirementSource::LaunchPolicy { .. }))
        .map(|s| s.value.clone())
        .collect();

    // Keep skip-only resolutions alive so the drop reaches `fuigo inspect`
    // Zero rules with Ask is a no-op for the evaluator, identical to the `None` arm
    // A rule-less explicit defaultMode (`default` / `plan`) must also survive
    // Dropping it to `None` would erase `default_mode_configured` and let the alwaysAllow startup hint upgrade an explicitly configured mode
    if all_rules.is_empty()
        && prompt_policy == PromptPolicy::Ask
        && skipped.is_empty()
        && !default_mode_configured
        && !deny_instead
        && ask_tools.is_empty()
        && !block_outside
        && additional_directories.is_empty()
    {
        return None;
    }

    let (rules, sources): (Vec<_>, Vec<_>) =
        all_rules.into_iter().map(|s| (s.value, s.source)).unzip();

    debug!(rules = rules.len(), "Resolved permission rules");

    Some(ResolvedPermissions {
        config: PermissionConfig {
            rules,
            prompt_policy,
            default_mode_configured,
            resolved_base,
            launch_rules,
            deny_instead_of_prompting: deny_instead,
            ask_tools,
            block_writes_outside: block_outside,
            additional_directories,
        },
        sources,
        skipped,
    })
}

/// Resolve permissions from Claude settings, merging allow/deny/ask across all settings scopes.
/// Broad global grants therefore survive when a project file also exists.
/// `defaultMode` is not merged: the most-specific file that sets it wins.
/// An unrecognized value still claims the slot, as the fail-safe `default`.
///
/// `defaultMode` handling:
///   - `bypassPermissions`: catch-all `Allow Any`, but ignored (recorded as a [`SkippedPermission`]) when [`yolo_disabled_by_policy`] pins bypass off
///   - `acceptEdits`: synthetic `Allow Edit`
///   - `default` / `plan`: no synthetic rules
///   - `dontAsk`: [`PromptPolicy::Deny`] (unapproved tools auto-denied)
///   - `auto`: [`PromptPolicy::Auto`] (classifier; seeded on the manager)
///
/// When [`UserDefaultModeLoad::SkipManagedOwns`], only allow/deny/ask rules are loaded from user/project/local files.
///
/// Synthetic rules are appended last as fallbacks (explicit deny still wins).
/// `policy_block` is threaded for testability; prod passes the live pin.
/// When `project_trusted` is false, only global `~/.claude` settings load.
/// Project-tree rules and `defaultMode` are dropped (same gate as env injection).
fn resolve_claude_settings_inner(
    cwd: &Path,
    project_trusted: bool,
    policy_block: Option<&'static str>,
    user_mode_load: UserDefaultModeLoad,
) -> Option<(PermissionConfig, Vec<SkippedPermission>, PathBuf)> {
    let mut all_rules = Vec::new();
    let mut all_skipped = Vec::new();
    let mut primary_source_path: Option<PathBuf> = None;
    // Track defaultMode from the most specific file (paths are most-specific-first).
    // Also track its source path so synthetic rules have provenance even when no explicit permissions block exists
    let mut default_mode_source: Option<PathBuf> = None;
    let mut applied_mode: Option<DefaultPermissionMode> = None;
    let mut prompt_policy = PromptPolicy::default();
    let mut files_with_rules: u32 = 0;
    let mut deny_instead = false;
    // W-SEC-05: the flag from any tier; `additionalDirectories` from the user files only (never the project tier).
    let mut block_outside = false;
    let mut extra_dirs: Vec<PathBuf> = Vec::new();
    let user_files = claude_settings_paths_for_trust(cwd, false);

    // Same path set as env injection ([`claude_settings_paths_for_trust`]).
    for path in claude_settings_paths_for_trust(cwd, project_trusted) {
        let Some(settings) = load_claude_settings(&path) else {
            continue;
        };

        deny_instead |= settings.deny_instead_of_prompting;

        block_outside |= settings.block_writes_outside;
        if let Some(dirs) = &settings.additional_directories {
            if user_files.contains(&path) {
                extra_dirs.extend(dirs.iter().filter_map(|d| additional_directory(d, &path)));
            } else {
                info!(
                    path = %path.display(),
                    "Claude settings: a project file's additionalDirectories is ignored (user and managed tiers only)"
                );
            }
        }

        // defaultMode: most-specific file that *sets* the key wins, including typos (treated as default)
        // Skipped when managed-settings owns mode
        if user_mode_load == UserDefaultModeLoad::Apply
            && default_mode_source.is_none()
            && let Some(raw) = &settings.default_mode
        {
            default_mode_source = Some(path.clone());
            let mode = parse_default_mode_claiming_scope(raw, &path, &mut all_skipped);
            applied_mode = Some(mode);
            prompt_policy = mode.effects().prompt_policy;
        }

        if let Some(perms) = settings.permissions {
            let (cfg, warnings) = perms.into_permission_config();
            for w in &warnings {
                warn!(path = %path.display(), "{}", w);
            }
            // Rules *or* skip-only parse failures still own provenance for `fuigo inspect`
            // All-invalid allow/deny/ask must not leave primary_source_path unset and panic below
            if (!cfg.rules.is_empty() || !warnings.is_empty()) && primary_source_path.is_none() {
                primary_source_path = Some(path.clone());
            }
            if !cfg.rules.is_empty() {
                files_with_rules += 1;
                debug!(
                    path = %path.display(),
                    rules = cfg.rules.len(),
                    "Claude settings: loaded permission rules"
                );
            }
            all_rules.extend(cfg.rules);
            all_skipped.extend(warnings.into_iter().map(|w| {
                let (rule, reason) = w
                    .split_once(" \u{2014} ")
                    .or_else(|| w.split_once(" -- "))
                    .map_or((w.as_str(), ""), |(r, d)| (r, d));
                SkippedPermission {
                    rule: rule.to_string(),
                    reason: reason.to_string(),
                }
            }));
        }
    }

    if deny_instead {
        prompt_policy = PromptPolicy::Deny;
    }

    let mut bypass_blocked = false;
    if let Some(mode) = applied_mode {
        let (syn_rules, syn_skipped, blocked) =
            synthetic_rules_for_default_mode(mode, policy_block);
        bypass_blocked = blocked;
        all_skipped.extend(syn_skipped);
        all_rules.extend(syn_rules);
    }

    // A blocked bypass, a claimed defaultMode (incl. a typo treated as default), or skip records still resolve (possibly zero rules).
    // Provenance then reaches `fuigo inspect` via the outer resolver
    if all_rules.is_empty()
        && prompt_policy == PromptPolicy::Ask
        && !bypass_blocked
        && default_mode_source.is_none()
        && all_skipped.is_empty()
        && !deny_instead
        && !block_outside
        && extra_dirs.is_empty()
    {
        return None;
    }

    if files_with_rules > 1 {
        info!(
            files = files_with_rules,
            total_rules = all_rules.len(),
            "Claude settings: merged permission rules from multiple files"
        );
    }

    // Prefer the first file with explicit permission rules or skip-only parse failures; fall back to the file that provided defaultMode
    // Never panic: a skip-only / mode-only resolution must always surface.
    let source_path = primary_source_path
        .or(default_mode_source)
        .unwrap_or_else(|| {
            warn!(
                cwd = %cwd.display(),
                skipped = all_skipped.len(),
                "Claude settings resolution has no settings file provenance; using cwd"
            );
            cwd.to_path_buf()
        });

    Some((
        PermissionConfig {
            rules: all_rules,
            prompt_policy,
            default_mode_configured: applied_mode.is_some(),
            resolved_base: if bypass_blocked {
                ResolvedBaseMode::Default
            } else {
                applied_mode.map_or(
                    ResolvedBaseMode::Default,
                    DefaultPermissionMode::resolved_base,
                )
            },
            launch_rules: Vec::new(),
            deny_instead_of_prompting: deny_instead,
            ask_tools: Vec::new(),
            block_writes_outside: block_outside,
            additional_directories: extra_dirs,
        },
        all_skipped,
        source_path,
    ))
}

// ═════════════════════════════════════════════════════════════════════════════
// managed-settings.json
// ═════════════════════════════════════════════════════════════════════════════

pub use fuigo_config::policy_sources::{PolicyLayerOwnership, PolicyPin};

#[path = "managed_policy.rs"]
mod managed_policy;
pub use managed_policy::{
    MarketplacePolicy, McpBlockReason, McpServerPolicy, McpVerdict, user_facing_policy_source,
};

/// Managed MCP, marketplace and hooks policy from every policy layer (P169): the Claude `managed-settings.json` plus
/// every `managed_config.toml` / `requirements.toml` layer ([`fuigo_config::policy_sources`]), strictest wins.
/// The Claude file also supplies `env` feature flags, permission rules and `permissions.defaultMode`.
/// Claude's `managed-settings.d/` drop-ins and Windows registry delivery are not merged.
#[derive(Debug, Default)]
pub struct ManagedSettings {
    pub features: ManagedSettingsFeatures,
    pub permissions: Vec<Sourced<PermissionRule>>,
    /// Parsed `permissions.defaultMode` (highest mode precedence over user files).
    default_mode: Option<DefaultPermissionMode>,
    /// W-SEC-06: `permissions.denyInsteadOfPrompting: true` in the managed file.
    pub deny_instead_of_prompting: bool,
    /// W-SEC-05: `permissions.blockWritesOutsideWorkingDirectories: true` in the managed file.
    pub block_writes_outside: bool,
    /// W-SEC-05: the managed file's `permissions.additionalDirectories`.
    pub additional_directories: Vec<PathBuf>,
    pub mcp_allowlist: McpServerPolicy,
    pub marketplace_allowlist: MarketplacePolicy,
    /// `enable_all_project_mcp_servers = false`: project MCP servers are dropped unless an allow entry grants them.
    pub project_mcp: PolicyPin,
    /// `allow_managed_hooks_only = true`: hooks that are not managed policy do not run.
    pub non_managed_hooks: PolicyPin,
    /// `allow_managed_status_line_only = true`: a status line command that is not managed policy does not run.
    pub non_managed_status_line: PolicyPin,
}

/// The managed settings as the policy files are NOW. P183 round 9 (Grok r5 H2): read for every call (a session start), not
/// once per process: a file that breaks after a good first read locks down without a restart, and a repair is picked up.
/// The result is cached by the sources it was built from; a changed source builds (and leaks, once per change) a new value.
pub fn managed_settings() -> &'static ManagedSettings {
    static CACHE: std::sync::Mutex<Option<(String, &'static ManagedSettings)>> =
        std::sync::Mutex::new(None);
    let sources = fuigo_config::policy_sources::policy_sources();
    // P183 round 10 (Grok r6 H): the value also depends on whether a validated copy of each admin file exists (it decides
    // "enforce the copy" against "deny every tool"), which the sources' text alone does not show. A copy that appears or is
    // forgotten changes the key, so a stale "a copy exists" answer is never served.
    let env_hooks_only = fuigo_config::policy_sources::managed_hooks_only_env_now();
    let key = format!(
        "{}|env_hooks_only={env_hooks_only}",
        managed_settings_cache_key(&sources, fuigo_config::admin_requirements_copy_id)
    );
    let mut guard = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((k, ms)) = guard.as_ref()
        && *k == key
    {
        return ms;
    }
    let mut built = managed_policy::load_managed_settings_from(sources);
    // `FUIGO_MANAGED_HOOKS_ONLY` folds into the pin, so `inspect` shows it like the file-pinned form.
    built.non_managed_hooks = fuigo_config::policy_sources::with_env_managed_hooks_only(
        std::mem::take(&mut built.non_managed_hooks),
        env_hooks_only,
    );
    let ms: &'static ManagedSettings = Box::leak(Box::new(built));
    *guard = Some((key, ms));
    ms
}

/// The cache key of [`managed_settings`]: the sources (which carry their content or error) AND whether a validated copy of
/// each exists. P183 round 10 (Grok r6 H): the second part decides "enforce the copy" against "deny every tool", and the
/// first alone left a stale answer after the copy was dropped or first appeared.
pub(super) fn managed_settings_cache_key(
    sources: &[fuigo_config::policy_sources::PolicySource],
    copy_id: impl Fn(&Path) -> Option<u64>,
) -> String {
    // P183 round 11 (Grok r7 H1): the identity (a hash of the text) of each validated copy, not just whether one exists
    let copies: Vec<Option<u64>> = sources.iter().map(|s| copy_id(&s.path)).collect();
    format!("{sources:?}{copies:?}")
}

/// P183 round 9 (Grok r5 H2): the Claude file is present but cannot be trusted and this process never validated a copy:
/// every tool call is denied (the rule the P183 engine used before the P169 merge), always-approve and telemetry are off.
/// MCP, marketplaces, hooks and project MCP are locked by the policy engine's handling of the same `Err` source.
fn locked_down_base(path: &Path) -> ManagedSettings {
    warn!(path = %path.display(), "managed policy file is broken and was never validated; denying every tool call");
    ManagedSettings {
        features: ManagedSettingsFeatures {
            disable_telemetry: Some(true),
            disable_feedback: Some(true),
            disable_yolo: Some(true),
            source_path: Some(path.to_path_buf()),
        },
        permissions: vec![Sourced {
            value: PermissionRule {
                action: RuleAction::Deny,
                tool: ToolFilter::Any,
                pattern: None,
                pattern_mode: PatternMode::default(),
            },
            source: RequirementSource::ManagedSettings {
                path: path.to_path_buf(),
            },
        }],
        ..ManagedSettings::default()
    }
}

/// The Claude file's non-policy settings: `env` feature flags, permission rules and `defaultMode`. Its MCP and
/// marketplace keys are applied by the policy engine with every other layer.
fn parse_managed_settings_base(json: &serde_json::Value, path: &Path) -> ManagedSettings {
    let env = json.get("env");
    let features = ManagedSettingsFeatures {
        disable_telemetry: json_env_flag(env, "DISABLE_TELEMETRY"),
        disable_feedback: json_env_flag(env, "DISABLE_FEEDBACK_COMMAND"),
        disable_yolo: parse_disable_bypass_permissions(json),
        source_path: Some(path.to_path_buf()),
    };

    let permissions = parse_managed_settings_permissions(json, path);
    let mut skipped = Vec::new();
    let default_mode = extract_default_mode(json, path).map(|raw| {
        let mode = parse_default_mode_claiming_scope(&raw, path, &mut skipped);
        info!(
            path = %path.display(),
            default_mode = %raw,
            "Loaded permissions.defaultMode from managed-settings.json"
        );
        for s in &skipped {
            warn!(path = %path.display(), rule = %s.rule, reason = %s.reason, "managed defaultMode");
        }
        mode
    });

    ManagedSettings {
        features,
        permissions,
        default_mode,
        deny_instead_of_prompting: crate::permission::claude_settings::permission_flag(
            json,
            "denyInsteadOfPrompting",
        ),
        block_writes_outside: crate::permission::claude_settings::permission_flag(
            json,
            "blockWritesOutsideWorkingDirectories",
        ),
        additional_directories: json
            .get("permissions")
            .and_then(|p| p.get("additionalDirectories"))
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .filter_map(|d| additional_directory(d, Path::new("managed-settings.json")))
            .collect(),
        ..ManagedSettings::default()
    }
}

/// The Claude file alone, as the runtime applies it (base settings plus its policy keys). Tests only; the runtime path
/// is [`managed_policy::resolve_managed_settings`] over every layer.
#[cfg(test)]
fn parse_managed_settings_json(json: &serde_json::Value, path: &Path) -> ManagedSettings {
    let mut ms = parse_managed_settings_base(json, path);
    managed_policy::apply_policy_source(
        &mut ms,
        json,
        path,
        fuigo_config::policy_sources::PolicyLayerOwnership::Admin,
    );
    ms
}

/// One MCP policy list's usable entries (tests; a malformed list yields none and fails closed at the engine).
#[cfg(test)]
fn parse_mcp_entries(json: &serde_json::Value, key: &str) -> Vec<AllowedMcpServer> {
    managed_policy::parse_mcp_entries_for_key(json, key).entries()
}

/// Allow matching compares schemes literally ([`url_allow_matches`]).
/// A pattern with no scheme or a glob in the scheme (`*://host/*`, `*.corp.com/*`) can never match a runtime URL.
/// That fails closed, but a fleet policy written this way silently loses its grants; tell the admin.
fn warn_on_unmatchable_allow_url(pattern: &str) {
    match split_scheme(pattern) {
        (None, _) => warn!(
            pattern,
            "allowedMcpServers serverUrl has no scheme; schemes match literally, so this entry can never match — write e.g. https://{pattern}"
        ),
        (Some(scheme), _) if scheme.contains(['*', '?', '[']) => {
            warn!(
                pattern,
                "allowedMcpServers serverUrl has a glob in its scheme; schemes match literally, so this entry can never match — write the scheme out (e.g. https://)"
            );
        }
        (Some(_), rest) => {
            let (authority, _) = split_authority_path(rest);
            let authority = authority.rsplit('@').next().unwrap_or(authority);
            if is_bracketed_ipv6(authority) {
                // Bracketed IPv6 compares by parsed address; any spelling of the same address matches
                // Its port still matches as a literal number, so a glob or non-numeric port grants nothing, same as on a domain host
                let suffix = authority.split_once(']').map_or("", |(_, rest)| rest);
                let port_ok = suffix.is_empty()
                    || suffix
                        .strip_prefix(':')
                        .is_some_and(|p| p.parse::<u16>().is_ok());
                if !port_ok {
                    warn!(
                        pattern,
                        "allowedMcpServers serverUrl port is not a number; ports match literally, so this entry can never match"
                    );
                }
                return;
            }
            // Warn against the MATCHER's view of the pattern (host is everything before the last `:`, trailing dots trimmed like canonicalization)
            // A shape the matcher already handles must not warn: a false "can never match" trains admins to ignore load-bearing warns
            let (host, port) = match authority.rsplit_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (authority, None),
            };
            let host = host.trim_end_matches('.');
            // Ports are literal numbers; a glob or non-numeric port grants nothing
            // The old whole-URL glob match honored `:*`, so legacy configs must hear about the change
            if !host.contains(':')
                && let Some(p) = port
                && p.parse::<u16>().is_err()
            {
                warn!(
                    pattern,
                    "allowedMcpServers serverUrl port is not a number; ports match literally, so this entry can never match"
                );
                return;
            }
            if host.is_empty() {
                warn!(
                    pattern,
                    "allowedMcpServers serverUrl has no host; this entry can never match"
                );
            } else if let Ok(v6) = host.parse::<std::net::Ipv6Addr>() {
                // The matcher's host text works only when it equals the canonical spelling the runtime side reports
                // `…::1:443` with a canonical address and port works; `2001:0db8::1:443` does not
                if v6.to_string() != host {
                    warn!(
                        pattern,
                        canonical = %v6,
                        "allowedMcpServers serverUrl IPv6 host is not in canonical form and can never match — write the canonical spelling or bracket the address"
                    );
                }
            } else if host.contains(':') && !host.contains(['*', '?', '[']) {
                // A colon-bearing LITERAL that isn't a valid address (the port split ate part of an unbracketed IPv6)
                // A glob host like `2001:db8*` can still match and stays silent
                warn!(
                    pattern,
                    "allowedMcpServers serverUrl IPv6 host must be bracketed; as written this entry can never match"
                );
            } else if let Some(ip) = parse_ip_host(host)
                && ip.to_string() != host
            {
                // Allow hosts glob-match the canonical runtime host
                // An IP in a non-canonical spelling (`127.1`, `0xa9fea9fe`) can never match its connect target
                warn!(
                    pattern,
                    canonical = %ip,
                    "allowedMcpServers serverUrl IP host is not in canonical form and can never match — write the canonical spelling"
                );
            } else if glob::Pattern::new(&canonicalize_pattern_host(host)).is_err() {
                warn!(
                    pattern,
                    "allowedMcpServers serverUrl host glob does not compile; this entry can never match"
                );
            } else {
                warn_on_dead_unicode_glob_label(pattern, host, "allowedMcpServers");
            }
        }
    }
}

/// A deny entry that can never match silently enforces nothing; tell the admin.
/// Covers a host-less pattern, a host glob that doesn't compile (no parseable runtime host contains `[`), and a label mixing Unicode with glob chars.
/// Returns whether the entry can never match (P169: the managed-policy parser then fails the deny key closed).
fn warn_on_unmatchable_deny_url(pattern: &str) -> bool {
    let (host, _) = split_host_path(pattern);
    let Some(host) = host else {
        warn!(
            pattern,
            "deniedMcpServers serverUrl has no host; this entry can never match"
        );
        return true;
    };
    let broken_glob = glob::Pattern::new(&canonicalize_pattern_host(&host)).is_err();
    if broken_glob {
        warn!(
            pattern,
            "deniedMcpServers serverUrl host glob does not compile; the entry matches nothing"
        );
    }
    // Not short-circuited: every defect in the pattern gets reported.
    broken_glob | warn_on_dead_unicode_glob_label(pattern, &host, "deniedMcpServers")
}

/// A host label mixing non-ASCII with glob metacharacters can never match: runtime hosts are punycoded, and a partial label can't be.
/// Returns whether it warned.
fn warn_on_dead_unicode_glob_label(pattern: &str, host: &str, key: &str) -> bool {
    let dead = host
        .split('.')
        .any(|label| !label.is_ascii() && label.contains(['*', '?', '[']));
    if dead {
        warn!(
            pattern,
            "{key} serverUrl mixes Unicode and glob characters in one host label; runtime hosts are punycoded, so this entry can never match"
        );
    }
    dead
}

fn parse_managed_settings_permissions(
    json: &serde_json::Value,
    path: &Path,
) -> Vec<Sourced<PermissionRule>> {
    let Some(perms_value) = json.get("permissions") else {
        return Vec::new();
    };
    let permissions: ParsedPermissions = match serde_json::from_value(perms_value.clone()) {
        Ok(p) => p,
        // Unreachable for a validated file (`managed_settings_policy_errors` checks these types); loud if it ever is reached
        Err(e) => {
            warn!(path = %path.display(), error = %e, "managed-settings.json permissions could not be decoded");
            return Vec::new();
        }
    };
    let (config, warnings) = permissions.into_permission_config();
    for w in &warnings {
        warn!(path = %path.display(), "{}", w);
    }
    if !config.rules.is_empty() {
        info!(
            path = %path.display(),
            count = config.rules.len(),
            "Loaded permission rules from managed-settings.json"
        );
    }
    let source = RequirementSource::ManagedSettings {
        path: path.to_path_buf(),
    };
    config
        .rules
        .into_iter()
        .map(|rule| Sourced {
            value: rule,
            source: source.clone(),
        })
        .collect()
}

#[derive(Debug, Default)]
pub struct ManagedSettingsFeatures {
    pub disable_telemetry: Option<bool>,
    pub disable_feedback: Option<bool>,
    pub disable_yolo: Option<bool>,
    pub source_path: Option<std::path::PathBuf>,
}

pub fn json_env_flag(env: Option<&serde_json::Value>, key: &str) -> Option<bool> {
    let val = env?.get(key)?;
    match val {
        serde_json::Value::Number(n) => Some(n.as_i64().unwrap_or(0) != 0),
        serde_json::Value::Bool(b) => Some(*b),
        serde_json::Value::String(s) => match s.as_str() {
            "0" | "" | "false" => Some(false),
            _ => Some(true),
        },
        _ => None,
    }
}

fn parse_disable_bypass_permissions(json: &serde_json::Value) -> Option<bool> {
    let val = json
        .get("permissions")?
        .get("disableBypassPermissionsMode")?;
    Some(val.as_str() == Some("disable"))
}

/// Shared pin-reason literals ([`yolo_disabled_by_policy`]); the named source tells an admin which file activated the lock.
pub const YOLO_PIN_REASON_REQUIREMENTS: &str = "always-approve disabled by managed policy ([ui] disable_bypass_permissions_mode = true in requirements.toml)";
/// Back-compat: the legacy `[ui] yolo = false` requirements key still locks.
pub const YOLO_PIN_REASON_LEGACY_YOLO: &str =
    "always-approve disabled by managed policy ([ui] yolo = false in requirements.toml)";

/// The active always-approve hard lock: the pin reason plus the label of the requirements layer that set it.
/// The label is a file path, or the diskless macOS MDM source id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YoloPolicyLock {
    pub source_label: String,
    pub reason: &'static str,
}

/// Hard-lock predicate (client gates, permission manager, vendor bypass gate).
/// Returns `Some(reason)` iff a requirements layer sets `[ui] disable_bypass_permissions_mode = true` (or legacy `[ui] yolo = false`),
/// or the user's own `$FUIGO_HOME/config.toml` sets `[ui] disable_bypass_permissions_mode = true` (requirements win the label).
/// The manager and the pager pin the lock at session/launch start, so one added mid-session applies from the next
/// session start (the hub reads it per call, so there it applies at once); removing it is the user's own choice and
/// likewise takes effect next session. The agent cannot remove it: `$FUIGO_HOME/config.toml` is a protected edit target
/// and every unprompted write route is exactly what the lock pins off. A repo cannot set or clear it (user file only).
/// Vendor `managed-settings.json` `disableBypassPermissionsMode` is deliberately not consulted.
/// fuigo must not inherit a host-wide always-approve lockdown from that file.
/// fuigo still honors that file's permission rules and MCP / marketplace allowlists.
/// The user's own `--yolo` / `[ui] permission_mode` / runtime toggle drive always-approve.
/// To disable it in fuigo, use a root-owned `requirements.toml`, or for yourself `[ui] disable_bypass_permissions_mode = true`
/// in your own `config.toml`.
pub fn yolo_disabled_by_policy() -> Option<&'static str> {
    yolo_policy_lock().map(|lock| lock.reason)
}

/// Layer-attributed form of [`yolo_disabled_by_policy`] so provenance displays can name the pinning layer.
pub fn yolo_policy_lock() -> Option<YoloPolicyLock> {
    let layers = fuigo_config::requirements_layers();
    // Owned so the label outlives the borrowed layer temporaries below.
    let labeled: Vec<(PathBuf, &toml::Value)> = layers
        .iter()
        .map(|l| (PathBuf::from(l.source.label().as_ref()), &l.value))
        .collect();
    resolve_yolo_policy_block(labeled.iter().map(|(p, v)| (p.as_path(), *v)))
        .or_else(user_config_lock)
}

/// Read `[ui] <key>` as a bool; a non-bool value warns (naming key and layer) rather than silently failing to lock.
fn requirements_lock_bool(ui: Option<&toml::Value>, key: &str, path: &Path) -> Option<bool> {
    let value = ui?.get(key)?;
    match value.as_bool() {
        Some(b) => Some(b),
        None => {
            warn!(
                path = %path.display(),
                key,
                "[ui] {key} must be a boolean; ignoring non-bool value \
                 (always-approve lock not applied from this key in this layer)"
            );
            None
        }
    }
}

/// Reason for the user's own lock in `$FUIGO_HOME/config.toml`.
pub const YOLO_PIN_REASON_USER_CONFIG: &str =
    "always-approve disabled by your config.toml ([ui] disable_bypass_permissions_mode = true)";

/// The user half of [`yolo_policy_lock`]: `[ui] disable_bypass_permissions_mode = true` in the user's own
/// `$FUIGO_HOME/config.toml` (never a project layer, `FUIGO_CONFIG*`, overlay, remote or managed config).
/// An unreadable or unparseable file warns once per process per path and does not lock.
pub fn user_config_lock() -> Option<YoloPolicyLock> {
    let (path, read) = fuigo_config::user_config_raw()?;
    match read {
        Ok(value) => resolve_yolo_policy_block_with_user(std::iter::empty(), Some((&path, &value))),
        Err(e) => {
            static WARNED: std::sync::LazyLock<
                std::sync::Mutex<std::collections::HashSet<PathBuf>>,
            > = std::sync::LazyLock::new(Default::default);
            let first = WARNED
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(path.clone());
            if first {
                warn!(
                    path = %path.display(),
                    "config.toml could not be read ({e}); [ui] disable_bypass_permissions_mode is not applied from it"
                );
            }
            None
        }
    }
}

/// Pure form of [`yolo_policy_lock`] over pre-loaded requirements layers plus the user's own config.toml.
/// Requirements win (the admin label is reported); otherwise the user's `[ui] disable_bypass_permissions_mode = true`
/// locks under the user label. A user `[ui] yolo = false` is not a lock, and `false` clears nothing.
fn resolve_yolo_policy_block_with_user<'a>(
    requirement_layers: impl Iterator<Item = (&'a Path, &'a toml::Value)>,
    user: Option<(&Path, &toml::Value)>,
) -> Option<YoloPolicyLock> {
    if let Some(lock) = resolve_yolo_policy_block(requirement_layers) {
        return Some(lock);
    }
    let (path, value) = user?;
    (requirements_lock_bool(value.get("ui"), "disable_bypass_permissions_mode", path) == Some(true))
        .then(|| YoloPolicyLock {
            source_label: path.display().to_string(),
            reason: YOLO_PIN_REASON_USER_CONFIG,
        })
}

/// Pure form of [`yolo_policy_lock`] over pre-loaded layers; `path` labels the lock's provenance and non-bool warnings.
fn resolve_yolo_policy_block<'a>(
    requirement_layers: impl Iterator<Item = (&'a Path, &'a toml::Value)>,
) -> Option<YoloPolicyLock> {
    let lock = |path: &Path, reason| {
        Some(YoloPolicyLock {
            source_label: path.display().to_string(),
            reason,
        })
    };
    for (path, layer) in requirement_layers {
        let ui = layer.get("ui");
        // Native lock key (default false). `true` pins always-approve off.
        if requirements_lock_bool(ui, "disable_bypass_permissions_mode", path) == Some(true) {
            return lock(path, YOLO_PIN_REASON_REQUIREMENTS);
        }
        // Back-compat alias: `[ui] yolo = false` in requirements.toml still pins (pre-rename configs)
        // A config.toml `yolo` is unaffected (not read here)
        if requirements_lock_bool(ui, "yolo", path) == Some(false) {
            return lock(path, YOLO_PIN_REASON_LEGACY_YOLO);
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AllowedMcpServer {
    Http {
        url_pattern: String,
    },
    Stdio {
        command: String,
    },
    /// Claude `serverCommand`: exact argv match on `[command, args...]`.
    StdioArgv {
        argv: Vec<String>,
    },
    /// Match by config name (any transport); see [`mcp_name_matches`].
    Name {
        name: String,
    },
}

/// MCP server policy from ONE policy source: `allowedMcpServers` plus `deniedMcpServers`. Deny takes precedence over
/// allow. [`McpServerPolicy`] combines the sources (strictest wins).
#[derive(Debug, Clone)]
pub struct McpServerAllowlist {
    pub entries: Vec<AllowedMcpServer>,
    pub deny_entries: Vec<AllowedMcpServer>,
    url_patterns: Vec<String>,
    commands: Vec<String>,
    argvs: Vec<Vec<String>>,
    names: Vec<String>,
    deny_url_patterns: Vec<String>,
    deny_commands: Vec<String>,
    deny_argvs: Vec<Vec<String>>,
    deny_names: Vec<String>,
    /// `allow_managed_mcp_servers_only`: a positive allow-entry match (from a layer this source's owner accepts) is
    /// required.
    managed_only: bool,
    /// Present-but-empty allow list, a malformed key, or an unreadable policy file: every server is blocked.
    lockdown: bool,
    /// Who can write the layer this source came from.
    ownership: PolicyLayerOwnership,
    pub source_path: Option<std::path::PathBuf>,
}

struct SplitEntries {
    url_patterns: Vec<String>,
    commands: Vec<String>,
    argvs: Vec<Vec<String>>,
    names: Vec<String>,
}

fn split_mcp_entries(entries: &[AllowedMcpServer]) -> SplitEntries {
    let mut out = SplitEntries {
        url_patterns: Vec::new(),
        commands: Vec::new(),
        argvs: Vec::new(),
        names: Vec::new(),
    };
    for entry in entries {
        match entry {
            AllowedMcpServer::Http { url_pattern } => out.url_patterns.push(url_pattern.clone()),
            AllowedMcpServer::Stdio { command } => out.commands.push(command.clone()),
            AllowedMcpServer::StdioArgv { argv } => out.argvs.push(argv.clone()),
            AllowedMcpServer::Name { name } => out.names.push(name.clone()),
        }
    }
    out
}

/// Exact `argv == [command, args...]` (Claude semantics, no partial match).
fn argv_matches(argv: &[String], command: &std::path::Path, args: &[String]) -> bool {
    let Some((first, rest)) = argv.split_first() else {
        return false;
    };
    *first == command.to_string_lossy() && rest == args
}

/// Http, Sse and Stdio are the only transports this build can inspect; anything else fails closed.
fn mcp_transport_known(server: &agent_client_protocol::McpServer) -> bool {
    matches!(
        server,
        agent_client_protocol::McpServer::Http(_)
            | agent_client_protocol::McpServer::Sse(_)
            | agent_client_protocol::McpServer::Stdio(_)
    )
}

impl McpServerAllowlist {
    /// Build a policy source from raw allow/deny entries (tests build one without a file on disk). Ownership starts
    /// `User`: its managed-only lockdown accepts any grant.
    pub fn new(
        entries: Vec<AllowedMcpServer>,
        deny_entries: Vec<AllowedMcpServer>,
        source_path: Option<std::path::PathBuf>,
    ) -> Self {
        let allow = split_mcp_entries(&entries);
        let deny = split_mcp_entries(&deny_entries);
        Self {
            entries,
            deny_entries,
            url_patterns: allow.url_patterns,
            commands: allow.commands,
            argvs: allow.argvs,
            names: allow.names,
            deny_url_patterns: deny.url_patterns,
            deny_commands: deny.commands,
            deny_argvs: deny.argvs,
            deny_names: deny.names,
            managed_only: false,
            lockdown: false,
            ownership: PolicyLayerOwnership::User,
            source_path,
        }
    }

    /// `allow_managed_mcp_servers_only`: only positively granted servers run.
    pub fn with_managed_only(mut self) -> Self {
        self.managed_only = true;
        self
    }

    /// Mark this source a full lockdown: nothing runs.
    pub fn with_lockdown(mut self) -> Self {
        self.lockdown = true;
        self
    }

    /// Set who can write this source's layer.
    pub fn with_ownership(mut self, ownership: PolicyLayerOwnership) -> Self {
        self.ownership = ownership;
        self
    }

    pub fn managed_only(&self) -> bool {
        self.managed_only
    }

    /// Full lockdown; reporting must not render it unrestricted just because it has no entries.
    pub fn is_lockdown(&self) -> bool {
        self.lockdown
    }

    pub fn ownership(&self) -> PolicyLayerOwnership {
        self.ownership
    }

    pub fn is_restricted(&self) -> bool {
        self.lockdown
            || self.managed_only
            || !self.entries.is_empty()
            || !self.deny_entries.is_empty()
    }

    /// URL-only (no name-deny check); use `is_server_allowed` for policy. Test-only.
    #[cfg(test)]
    fn is_http_allowed(&self, url: &str) -> bool {
        if self.lockdown {
            return false;
        }
        if self
            .deny_url_patterns
            .iter()
            .any(|pat| url_deny_matches(pat, url))
        {
            return false;
        }
        if self.url_patterns.is_empty() {
            return true;
        }
        self.url_patterns
            .iter()
            .any(|pat| url_allow_matches(pat, url))
    }

    /// Command-only (no name-deny check); use `is_server_allowed` for policy. Test-only.
    #[cfg(test)]
    fn is_stdio_allowed(&self, command: &str) -> bool {
        if self.lockdown {
            return false;
        }
        if self.deny_commands.iter().any(|c| c == command) {
            return false;
        }
        if self.commands.is_empty() {
            return true;
        }
        self.commands.iter().any(|c| c == command)
    }

    /// This source alone: not denied, and allowed by its allow lists and managed-only rule (a managed-only source
    /// accepts any of its own grants here; [`McpServerPolicy`] applies the cross-source ownership rule).
    pub fn is_server_allowed(&self, server: &agent_client_protocol::McpServer) -> bool {
        if !self.is_restricted() {
            return true;
        }
        if self.is_server_denied(server) {
            return false;
        }
        if self.managed_only && !self.matches_allow_entry(server) {
            return false;
        }
        self.allows_ignoring_managed_only(server)
    }

    /// Per-dimension allow check without the deny or managed-only checks. A lockdown allows nothing.
    ///
    /// Allow is a union across dimensions (match any applicable URL/command/argv/name), and a deny-only source allows
    /// the rest. A command-only allow list restricts stdio, never HTTP. A transport this build cannot inspect is
    /// restricted by every allow entry (fail closed).
    pub(crate) fn allows_ignoring_managed_only(
        &self,
        server: &agent_client_protocol::McpServer,
    ) -> bool {
        if self.lockdown {
            return false;
        }
        let restricted = if !mcp_transport_known(server) {
            !self.entries.is_empty()
        } else {
            !self.names.is_empty()
                || match server {
                    agent_client_protocol::McpServer::Http(_)
                    | agent_client_protocol::McpServer::Sse(_) => !self.url_patterns.is_empty(),
                    _ => !self.commands.is_empty() || !self.argvs.is_empty(),
                }
        };
        !restricted || self.matches_allow_entry(server)
    }

    /// Positive grant: the server matches at least one allow entry.
    pub(crate) fn matches_allow_entry(&self, server: &agent_client_protocol::McpServer) -> bool {
        if self
            .names
            .iter()
            .any(|pat| mcp_name_matches(pat, mcp_server_name(server)))
        {
            return true;
        }
        match server {
            agent_client_protocol::McpServer::Http(agent_client_protocol::McpServerHttp {
                url,
                ..
            })
            | agent_client_protocol::McpServer::Sse(agent_client_protocol::McpServerSse {
                url,
                ..
            }) => self
                .url_patterns
                .iter()
                .any(|pat| url_allow_matches(pat, url)),
            agent_client_protocol::McpServer::Stdio(agent_client_protocol::McpServerStdio {
                command,
                args,
                ..
            }) => {
                let lossy = command.to_string_lossy();
                self.commands.iter().any(|c| *c == lossy)
                    || self
                        .argvs
                        .iter()
                        .any(|argv| argv_matches(argv, command, args))
            }
            _ => false,
        }
    }

    /// A server known only by its name (an in-process ACP SDK server, P169 Grok 4.7 #4) matches a `serverName` deny.
    pub(crate) fn is_name_denied(&self, name: &str) -> bool {
        self.deny_names
            .iter()
            .any(|pat| mcp_name_matches(pat, name))
    }

    /// A name-only server is positively granted only by a `serverName` allow entry.
    pub(crate) fn matches_name_allow_entry(&self, name: &str) -> bool {
        self.names.iter().any(|pat| mcp_name_matches(pat, name))
    }

    /// [`Self::allows_ignoring_managed_only`] for a name-only server: a lockdown allows nothing, a source with any allow
    /// entry allows it only through a `serverName` entry, a deny-only source allows it.
    pub(crate) fn allows_name_ignoring_managed_only(&self, name: &str) -> bool {
        !self.lockdown && (self.entries.is_empty() || self.matches_name_allow_entry(name))
    }

    /// True when the server matches a `deniedMcpServers` entry (vs merely missing from the allowlist).
    /// Includes a transport-agnostic `serverName` deny match. A transport this build cannot inspect is denied when
    /// this source has any deny entry (fail closed).
    pub fn is_server_denied(&self, server: &agent_client_protocol::McpServer) -> bool {
        if !mcp_transport_known(server) {
            return !self.deny_entries.is_empty();
        }
        if self
            .deny_names
            .iter()
            .any(|pat| mcp_name_matches(pat, mcp_server_name(server)))
        {
            return true;
        }
        match server {
            agent_client_protocol::McpServer::Http(agent_client_protocol::McpServerHttp {
                url,
                ..
            })
            | agent_client_protocol::McpServer::Sse(agent_client_protocol::McpServerSse {
                url,
                ..
            }) => self
                .deny_url_patterns
                .iter()
                .any(|pat| url_deny_matches(pat, url)),
            agent_client_protocol::McpServer::Stdio(agent_client_protocol::McpServerStdio {
                command,
                args,
                ..
            }) => {
                let lossy = command.to_string_lossy();
                self.deny_commands.iter().any(|c| *c == lossy)
                    || self
                        .deny_argvs
                        .iter()
                        .any(|argv| argv_matches(argv, command, args))
            }
            _ => false,
        }
    }
}

/// Namespace prefix for legacy injected MCP server names (`fuigo_com_*`).
/// Policy matching still uses this spelling.
pub const MANAGED_MCP_PREFIX: &str = "fuigo_com_";

/// Max `char` length of a managed runtime name (`fuigo_com_` + normalized display name), sized to the 64-char tool-name budget.
/// Shared with `mcp_name_matches` so a long policy `serverName` still matches its truncated runtime name.
pub const MANAGED_MCP_NAME_MAX_CHARS: usize = 39;

/// Normalize a bare MCP display name to its runtime spelling (lowercase, spaces become `_`).
/// Shared with `mcp_name_matches` so the policy and runtime sides never drift.
pub fn normalize_managed_name(bare: &str) -> String {
    bare.to_lowercase().replace(' ', "_")
}

/// The transport-agnostic config name of an MCP server.
fn mcp_server_name(server: &agent_client_protocol::McpServer) -> &str {
    match server {
        agent_client_protocol::McpServer::Http(http) => &http.name,
        agent_client_protocol::McpServer::Sse(sse) => &sse.name,
        agent_client_protocol::McpServer::Stdio(stdio) => &stdio.name,
        // TODO(acp-0.10): `McpServer` is #[non_exhaustive]; an unknown
        // transport has no name to match, so it never matches a policy entry.
        _ => "",
    }
}

/// Match a policy `serverName` against a runtime server name.
/// Both sides reduce to one key (strip `fuigo_com_`, [`normalize_managed_name`]) and compare by exact equality, never substring.
/// An empty key never matches.
fn mcp_name_matches(pattern: &str, name: &str) -> bool {
    fn key(s: &str) -> String {
        normalize_managed_name(s.strip_prefix(MANAGED_MCP_PREFIX).unwrap_or(s))
    }
    // Mirror the legacy injected-name truncation: `fuigo_com_*` runtime names were capped at MANAGED_MCP_NAME_MAX_CHARS total
    // The cap counts the prefix, so the bare part keeps the remainder
    fn truncate(key: String) -> String {
        let max_bare = MANAGED_MCP_NAME_MAX_CHARS - MANAGED_MCP_PREFIX.len();
        match key.char_indices().nth(max_bare) {
            Some((i, _)) => key[..i].to_string(),
            None => key,
        }
    }
    let mut pattern_key = key(pattern);
    let mut name_key = key(name);
    // Truncate only for the shape runtime truncation produces (a managed name at exactly the cap)
    // That way a long entry never becomes a prefix grant over decoys
    // Residual: a decoy spelled exactly like the truncated managed name is string-identical; no name matcher can tell them apart
    if name.starts_with(MANAGED_MCP_PREFIX) && name.chars().count() == MANAGED_MCP_NAME_MAX_CHARS {
        pattern_key = truncate(pattern_key);
        name_key = truncate(name_key);
    }
    !pattern_key.is_empty() && pattern_key == name_key
}

/// Glob options for hosts and DENY paths: case-insensitive (hosts are, and an insensitive deny only over-blocks), `*` spans `/`.
/// Path scoping is enforced by the authority/path split, not by the glob.
const POLICY_GLOB_OPTS: glob::MatchOptions = glob::MatchOptions {
    case_sensitive: false,
    require_literal_separator: false,
    require_literal_leading_dot: false,
};

/// Glob options for ALLOW paths: case-sensitive.
/// URL paths name case-sensitive resources, and an allow match is a positive grant, so `/mcp/*` must not grant `/MCP/*`.
const ALLOW_PATH_GLOB_OPTS: glob::MatchOptions = glob::MatchOptions {
    case_sensitive: true,
    require_literal_separator: false,
    require_literal_leading_dot: false,
};

/// Split `authority/path…` at the first `/` into `(authority, path)`.
fn split_authority_path(s: &str) -> (&str, &str) {
    match s.find('/') {
        Some(i) => (&s[..i], &s[i..]),
        None => (s, ""),
    }
}

/// A runtime MCP URL reduced to its connect-time components by the WHATWG parser reqwest uses.
/// Hand-parsing diverges from the connect target; that gap is behind every dodge in this class.
/// Examples: `\` authority ends, `%2e%2e` segments, userinfo, default ports, alternate IP spellings.
/// Patterns must NOT use this: they may hold globs the parser rejects.
struct RuntimeUrl {
    scheme: String,
    host: url::Host<String>,
    /// `None` when elided or equal to the scheme default, like the client.
    port: Option<u16>,
    /// WHATWG-normalized: never empty, dot segments resolved, no query.
    path: String,
}

impl RuntimeUrl {
    fn parse(url: &str) -> Option<Self> {
        let parsed = url::Url::parse(url).ok()?;
        let host = parsed.host()?.to_owned();
        Some(Self {
            scheme: parsed.scheme().to_string(),
            host,
            port: parsed.port(),
            path: decode_unreserved_escapes(parsed.path()),
        })
    }

    /// Canonical bare host (lowercase, trailing dot stripped, unbracketed IPv6); the same shape [`split_host_path`] yields for patterns.
    fn host_text(&self) -> String {
        match &self.host {
            url::Host::Domain(d) => d.trim_end_matches('.').to_ascii_lowercase(),
            url::Host::Ipv4(a) => a.to_string(),
            url::Host::Ipv6(a) => a.to_string(),
        }
    }

    /// Canonical `host[:port]` for allow matching; IPv6 stays bracketed so it lines up with `[...]` patterns.
    fn authority(&self) -> String {
        let host = match &self.host {
            url::Host::Ipv6(a) => format!("[{a}]"),
            _ => self.host_text(),
        };
        match self.port {
            Some(port) => format!("{host}:{port}"),
            None => host,
        }
    }
}

/// Glob-match an ALLOW pattern: scheme, host, port, and path matched separately so a wildcard can't cross a component boundary.
/// An allow match is a positive grant under the lockdown.
/// Scheme and port stay literal, except a scheme-default `:443`/`:80` matches the port-less spelling.
/// The URL side is parsed as the client connects ([`RuntimeUrl`]); an unparseable URL grants nothing.
/// Deny matching must NOT reuse this; see [`url_deny_matches`].
fn url_allow_matches(pattern: &str, url: &str) -> bool {
    let Some(runtime) = RuntimeUrl::parse(url) else {
        return false;
    };
    let (pat_scheme, pat_rest) = split_scheme(pattern);
    match pat_scheme {
        Some(p) if p.eq_ignore_ascii_case(&runtime.scheme) => {}
        // Scheme-less and glob-scheme patterns never match (warned at parse).
        _ => return false,
    }
    let (pat_authority, pat_path) = split_authority_path(pat_rest);
    // Userinfo in a pattern drops like the connect-time parser drops it: before bracket detection, so `token@[::1]` still reads as IPv6
    let pat_authority = pat_authority.rsplit('@').next().unwrap_or(pat_authority);
    let url_authority = runtime.authority();
    // A bracketed IPv6 PATTERN isn't a valid glob (`[` opens a class): compare parsed addresses, ports literal, so alternate spellings can't dodge
    // Only the pattern side chooses this branch; a host glob like `*` must still see IPv6 runtimes or wildcard allows lose those grants
    // A leading `[` whose content isn't an address opens a glob character class and matches below, like the deny side
    if is_bracketed_ipv6(pat_authority) {
        let pat_authority = strip_pattern_default_port(pat_authority, &runtime.scheme);
        if !ipv6_authorities_equal(pat_authority, &url_authority) {
            return false;
        }
        return allow_path_matches(&canonicalize_pattern_path(pat_path), &runtime.path);
    }
    // Host and port match separately so a trailing host wildcard can't absorb a port constraint
    // No pattern port means scheme-default only; an explicit port matches the effective connect port either spelling
    let (pat_host, pat_port) = match pat_authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (pat_authority, None),
    };
    let glob_match = |pat: &str, s: &str| {
        glob::Pattern::new(pat)
            .map(|p| p.matches_with(s, POLICY_GLOB_OPTS))
            .unwrap_or(false)
    };
    if !glob_match(&canonicalize_pattern_host(pat_host), &runtime.host_text()) {
        return false;
    }
    // Ports are literal numbers; a glob or non-numeric port grants nothing (fail closed), and leading zeros compare numerically
    let port_ok = match (pat_port, runtime.port) {
        (None, None) => true,
        (None, Some(_)) => false,
        (Some(p), Some(port)) => p.parse::<u16>() == Ok(port),
        (Some(p), None) => scheme_default_port(&runtime.scheme)
            .is_some_and(|default| p.parse::<u16>().ok() == default.parse::<u16>().ok()),
    };
    if !port_ok {
        return false;
    }
    allow_path_matches(&canonicalize_pattern_path(pat_path), &runtime.path)
}

/// Canonicalize a pattern host like the WHATWG parser: lowercase, trailing dot dropped, IDNA/punycode, percent-decoding.
/// `bücher.example` becomes `xn--bcher-kva.example`; `%61dmin.example` becomes `admin.example`.
/// Per label; glob labels stay literal.
fn canonicalize_pattern_host(host: &str) -> String {
    let host = host.trim_end_matches('.');
    if host.is_ascii() && !host.contains('%') {
        return host.to_ascii_lowercase();
    }
    host.split('.')
        .map(|label| {
            if label.contains(['*', '?', '[']) || (label.is_ascii() && !label.contains('%')) {
                label.to_ascii_lowercase()
            } else {
                match url::Host::parse(label) {
                    Ok(url::Host::Domain(canonical)) => canonical,
                    _ => label.to_ascii_lowercase(),
                }
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// Decode percent escapes of UNRESERVED bytes (RFC 3986 alphanumeric and `-._~`), which the WHATWG parser leaves as-is.
/// Otherwise `/%61dmin/x` dodges a `/admin/*` deny.
/// Reserved escapes (`%2F`) stay encoded (decoding them would change the path structure) but normalize to uppercase hex.
/// The parser preserves pre-existing escape case, and allow paths match case-sensitively, so `%2f` and `%2F` must compare equal.
/// Escaped dot segments are already resolved on the runtime side, so a remaining `%2e` can't re-create one.
fn decode_unreserved_escapes(path: &str) -> String {
    fn hex_val(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            let decoded = hi * 16 + lo;
            if decoded.is_ascii_alphanumeric() || matches!(decoded, b'-' | b'.' | b'_' | b'~') {
                out.push(decoded);
            } else {
                out.push(b'%');
                out.push(bytes[i + 1].to_ascii_uppercase());
                out.push(bytes[i + 2].to_ascii_uppercase());
            }
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    // Only ASCII bytes were substituted, so the result stays valid UTF-8.
    String::from_utf8_lossy(&out).into_owned()
}

/// Resolve literal `.`/`..` segments in a PATTERN path the way the WHATWG parser resolves the runtime path.
/// A deny spelled `/x/../admin/*` then scopes to `/admin/*` instead of never matching (the runtime side always arrives resolved).
/// `..` clamps at root; a trailing dot segment keeps the directory slash, like the serializer.
/// A glob counts as one segment, so `..` pops it whole.
fn resolve_pattern_dot_segments(path: &str) -> String {
    if !path.contains("/.") {
        return path.to_string();
    }
    let ends_dir = matches!(path.rsplit('/').next(), Some(".") | Some(".."));
    let mut out: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "." => {}
            ".." => {
                if out.len() > 1 {
                    out.pop();
                }
            }
            s => out.push(s),
        }
    }
    let mut joined = out.join("/");
    if joined.is_empty() {
        joined.push('/');
    }
    if ends_dir && !joined.ends_with('/') {
        joined.push('/');
    }
    joined
}

/// Percent-encode a pattern path the way the WHATWG serializer emits runtime paths.
/// A Unicode policy path (`/café/*`) then matches its connect spelling (`/caf%C3%A9/*`).
/// Unreserved escapes decode (kept escapes uppercase, both sides) and dot segments resolve first.
/// `?` stays literal (glob metachar; a runtime path can't contain one).
fn canonicalize_pattern_path(path: &str) -> String {
    let path = resolve_pattern_dot_segments(&decode_unreserved_escapes(path));
    fn needs_encoding(b: u8) -> bool {
        !b.is_ascii()
            || b < 0x20
            || matches!(
                b,
                b' ' | b'"' | b'#' | b'<' | b'>' | b'`' | b'{' | b'}' | 0x7f
            )
    }
    if !path.bytes().any(needs_encoding) {
        return path;
    }
    let hex = |n: u8| {
        char::from_digit(n as u32, 16)
            .unwrap_or('0')
            .to_ascii_uppercase()
    };
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        if needs_encoding(b) {
            out.push('%');
            out.push(hex(b >> 4));
            out.push(hex(b & 0x0f));
        } else {
            out.push(b as char);
        }
    }
    out
}

/// Default port the WHATWG parser elides for a scheme.
/// `None` for unknown schemes (their pattern ports stay literal, failing closed on a mismatch).
fn scheme_default_port(scheme: &str) -> Option<&'static str> {
    match scheme {
        "http" | "ws" => Some("80"),
        "https" | "wss" => Some("443"),
        _ => None,
    }
}

/// Strip an explicit scheme-default port (numerically, so `:0443` counts) from a bracketed-IPv6 pattern authority.
/// The WHATWG parser elides it on the URL side, and both spellings name the same connect target.
/// The `]` guard keeps a port-less address ending in a default-port hextet intact.
fn strip_pattern_default_port<'a>(authority: &'a str, scheme: &str) -> &'a str {
    let Some(default) = scheme_default_port(scheme).and_then(|d| d.parse::<u16>().ok()) else {
        return authority;
    };
    match authority.rsplit_once(':') {
        Some((host, port)) if host.ends_with(']') && port.parse::<u16>() == Ok(default) => host,
        _ => authority,
    }
}

/// Allow-side path match: an authority-only pattern matches only the root path; `/*` spans nested segments.
/// The URL path arrives WHATWG-normalized, so the glob sees what the server will actually receive.
fn allow_path_matches(pat_path: &str, url_path: &str) -> bool {
    if pat_path.is_empty() || pat_path == "/" {
        return url_path == "/";
    }
    glob::Pattern::new(pat_path)
        .map(|p| p.matches_with(url_path, ALLOW_PATH_GLOB_OPTS))
        .unwrap_or(false)
}

/// True when a pattern authority is a bracketed IPv6 literal, `[v6]` or `[v6]:port`.
/// A leading `[` whose content doesn't parse as an address opens a glob character class instead (`[ab]host.example`).
fn is_bracketed_ipv6(authority: &str) -> bool {
    authority
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .is_some_and(|(addr, _)| addr.parse::<std::net::Ipv6Addr>().is_ok())
}

/// Compare two bracketed-IPv6 authorities by parsed address (ports numeric when both parse, so `:0443` equals `:443`).
/// Alternate spellings of one address (`[2001:0db8::1]`, `[2001:db8:0:0:0:0:0:1]`) then can't dodge a policy entry.
/// When either side isn't a parseable bracketed literal, fall back to the literal comparison (an imprecise allow only over-blocks).
fn ipv6_authorities_equal(a: &str, b: &str) -> bool {
    fn parse(authority: &str) -> Option<(std::net::Ipv6Addr, &str)> {
        let rest = authority.strip_prefix('[')?;
        let end = rest.find(']')?;
        let addr: std::net::Ipv6Addr = rest[..end].parse().ok()?;
        Some((addr, &rest[end + 1..]))
    }
    fn ports_equal(a: &str, b: &str) -> bool {
        match (
            a.strip_prefix(':').map(str::parse::<u16>),
            b.strip_prefix(':').map(str::parse::<u16>),
        ) {
            (Some(Ok(pa)), Some(Ok(pb))) => pa == pb,
            _ => a == b,
        }
    }
    match (parse(a), parse(b)) {
        (Some((addr_a, port_a)), Some((addr_b, port_b))) => {
            addr_a == addr_b && ports_equal(port_a, port_b)
        }
        _ => a.eq_ignore_ascii_case(b),
    }
}

/// Split `scheme://rest` into `(Some(scheme), rest)`, or `(None, s)`.
fn split_scheme(s: &str) -> (Option<&str>, &str) {
    match s.find("://") {
        Some(i) => (Some(&s[..i]), &s[i + 3..]),
        None => (None, s),
    }
}

/// Host-normalized, scheme/port-agnostic match of a DENY pattern against a URL.
/// Deliberately asymmetric with [`url_allow_matches`]: an imprecise allow only over-blocks (safe), but a deny must never fail open.
/// Scheme and port are therefore ignored: a `host` / `scheme://host/*` entry blocks that host on ANY scheme, port, and path.
/// A URL [`RuntimeUrl`] rejects is denied outright: a spelling we can't interpret must not slip past.
fn url_deny_matches(pattern: &str, url: &str) -> bool {
    let (Some(pat_host), pat_path) = split_host_path(pattern) else {
        return false;
    };
    let Some(runtime) = RuntimeUrl::parse(url) else {
        return true;
    };
    let url_host = runtime.host_text();
    // An invalid deny HOST glob still denies by literal comparison.
    let glob_match = |pat: &str, s: &str| match glob::Pattern::new(pat) {
        Ok(p) => p.matches_with(s, POLICY_GLOB_OPTS),
        Err(_) => pat.eq_ignore_ascii_case(s),
    };
    // IP-named entries compare parsed addresses so alternate spellings of one connect target (`0xa9fea9fe`, `127.1`) are still denied
    // Globs never parse as an IP and fall through
    if let (Some(pat_ip), Some(url_ip)) = (parse_ip_host(&pat_host), parse_ip_host(&url_host)) {
        if pat_ip != url_ip {
            return false;
        }
    } else if !glob_match(&canonicalize_pattern_host(&pat_host), &url_host) {
        return false;
    }
    // A host-only pattern blocks every path on that host
    // That includes every spelling whose CANONICAL path is `/` (`https://host/`, `/.`, `/mcp/..`), all WHATWG-equal to the pathless form
    // Otherwise glob the canonical pattern path against the WHATWG-normalized URL path
    // `/admin/*` then can't be dodged by spelling the URL `/mcp/../admin/x`
    let pat_path = canonicalize_pattern_path(&pat_path);
    if pat_path.is_empty() || pat_path == "/" {
        return true;
    }
    match glob::Pattern::new(&pat_path) {
        Ok(p) => p.matches_with(&runtime.path, POLICY_GLOB_OPTS),
        // Host matched and broken path glob: deny the whole host, never fail open
        Err(e) => {
            warn!(
                pattern,
                error = %e,
                "invalid deniedMcpServers path glob; denying every path on the matched host"
            );
            true
        }
    }
}

/// Parse a bare host as an IP, accepting every spelling the WHATWG parser canonicalizes at connect time (hex, shortened, decimal, unbracketed IPv6).
/// IPv4-mapped IPv6 canonicalizes to the IPv4 it reaches on a dual-stack socket.
/// Domains and glob patterns return `None`.
fn parse_ip_host(host: &str) -> Option<std::net::IpAddr> {
    let addr = if let Ok(v6) = host.parse::<std::net::Ipv6Addr>() {
        std::net::IpAddr::V6(v6)
    } else {
        match url::Host::parse(host) {
            Ok(url::Host::Ipv4(a)) => std::net::IpAddr::V4(a),
            Ok(url::Host::Ipv6(a)) => std::net::IpAddr::V6(a),
            _ => return None,
        }
    };
    Some(addr.to_canonical())
}

/// Split a URL PATTERN into `(host, path)`, dropping scheme, userinfo, and port.
/// The host is lowercased with a trailing dot stripped; the path keeps its original case and any glob metacharacters.
/// Runtime URLs must be parsed with [`RuntimeUrl`] instead; hand-splitting a runtime URL diverges from the connect target.
fn split_host_path(s: &str) -> (Option<String>, String) {
    let after_scheme = match s.find("://") {
        Some(i) => &s[i + 3..],
        None => s,
    };
    let (authority, path) = match after_scheme.find('/') {
        Some(i) => (&after_scheme[..i], &after_scheme[i..]),
        None => (after_scheme, ""),
    };
    // Drop userinfo then the port; IPv6 keeps its colons whether bracketed or not (a naive `:`-split truncates `2001:db8::1` to `2001`)
    // A decimal suffix is also a valid hextet; the `host:port` reading wins that ambiguity
    // `…::1:443` is a copied URL's host and port, and reading it as an address under-blocks the intended host. `:ffff` is a hextet.
    // A leading `[` only means IPv6 when its content parses as one; otherwise it opens a glob character class (`[ab]evil.example`)
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let bracket_ipv6 = authority.strip_prefix('[').and_then(|rest| {
        let content = match rest.find(']') {
            Some(i) => &rest[..i],
            None => rest,
        };
        content
            .parse::<std::net::Ipv6Addr>()
            .is_ok()
            .then_some(content)
    });
    let host = if let Some(content) = bracket_ipv6 {
        content
    } else if let Some((before_port, port)) = authority.rsplit_once(':')
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
        && before_port.parse::<std::net::Ipv6Addr>().is_ok()
    {
        before_port
    } else if authority.parse::<std::net::Ipv6Addr>().is_ok() {
        authority
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        (None, path.to_string())
    } else {
        (Some(host), path.to_string())
    }
}

/// Marketplace allowlist from ONE policy source. It exists only when the source's `strictKnownMarketplaces` key was
/// present, so an empty `allowed_urls` is a lockdown (P169; previously an empty list meant "unrestricted").
/// [`MarketplacePolicy`] combines the sources.
#[derive(Debug, Clone)]
pub struct MarketplaceAllowlist {
    pub allowed_urls: Vec<String>,
    pub source_path: Option<std::path::PathBuf>,
}

impl MarketplaceAllowlist {
    /// Membership check; an empty list allows nothing.
    pub fn is_url_allowed(&self, url: &str) -> bool {
        let normalized = normalize_git_url(url);
        self.allowed_urls
            .iter()
            .any(|allowed| normalize_git_url(allowed) == normalized)
    }

    pub fn block_reason(&self) -> String {
        match &self.source_path {
            Some(p) => format!("source not in strictKnownMarketplaces ({})", p.display()),
            None => "source not in strictKnownMarketplaces".to_string(),
        }
    }
}

use fuigo_agent::plugins::install_registry::normalize_git_url;

#[cfg(test)]
#[path = "resolution_tests.rs"]
mod tests;
