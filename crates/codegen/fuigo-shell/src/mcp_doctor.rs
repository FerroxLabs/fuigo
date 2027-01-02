//! `fuigo mcp doctor`: runtime health check for MCP servers.

// CLI printer: stdout goes through `fuigo_tty_utils::cli_println!` (a raw `println!` aborts the
// process when stdout's reader is gone, R060).
#![deny(clippy::print_stdout)]
use std::collections::HashMap;
use std::path::Path;

use fuigo_tools::types::compat::{COMPAT_CELLS, CompatConfig, CompatSurface};
use fuigo_tools::types::config_source::ConfigSource;
use serde::Serialize;

use crate::session::mcp_servers;
use crate::util::config::mcp_approvals;

// ── Report types ────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct ConfigSourceStatus {
    pub path: String,
    pub status: ConfigSourceState,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ConfigSourceState {
    Found {
        server_count: usize,
    },
    NotFound,
    Skipped {
        reason: String,
    },
    /// A managed policy row (P169): what the source enforces.
    Policy {
        detail: String,
    },
}

#[derive(Debug, Serialize)]
pub struct McpServerStatus {
    pub name: String,
    pub transport: String,
    pub target: String,
    pub source: String,
    pub checks: Vec<Check>,
    pub healthy: bool,
}

#[derive(Debug, Serialize)]
pub struct Check {
    pub label: String,
    pub passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl Check {
    fn pass(label: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            passed: true,
            detail: Some(detail.into()),
            hint: None,
        }
    }

    fn fail(label: impl Into<String>, detail: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            passed: false,
            detail: Some(detail.into()),
            hint: Some(hint.into()),
        }
    }

    fn fail_no_hint(label: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            passed: false,
            detail: Some(detail.into()),
            hint: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct DoctorReport {
    pub sources: Vec<ConfigSourceStatus>,
    pub servers: Vec<McpServerStatus>,
    #[serde(skip)]
    pub all_server_names: Vec<String>,
    pub healthy_count: usize,
    pub failing_count: usize,
}

// ── Server discovery ────────────────────────────────────────────

struct DiscoveredServer {
    server: agent_client_protocol::McpServer,
    source: ConfigSource,
}

fn discover_servers(
    cwd: &Path,
    compat: &CompatConfig,
) -> (Vec<ConfigSourceStatus>, Vec<DiscoveredServer>) {
    let trust_store = fuigo_agent::plugins::TrustStore::load();
    let mut plugins_cfg: crate::agent::config::PluginsConfig =
        crate::config::load_effective_config()
            .ok()
            .map(|t| crate::agent::config::PluginsConfig::from_config_warn(&t, "user config"))
            .unwrap_or_default();
    plugins_cfg.merge_claude_enabled_plugins(Some(cwd));
    let mut plugin_config = plugins_cfg.to_discovery_config();
    // Route through the live folder-trust gate, the same gate that covers hooks, MCP, and LSP
    // The doctor report then shows an untrusted folder's project-plugin MCP servers as blocked
    // No session resolve has run for a one-shot doctor, so resolve and record the verdict here, then gate plugins on it
    let project_trusted = crate::agent::folder_trust::resolve_and_record(cwd, None, false);
    let discovered_plugins = fuigo_agent::plugins::discover_plugins(
        Some(cwd),
        &plugin_config,
        &trust_store,
        project_trusted,
    );
    plugin_config.populate_plugin_lists(&discovered_plugins);
    let plugin_registry = fuigo_agent::plugins::PluginRegistry::from_discovered(
        discovered_plugins,
        &plugin_config.disabled,
        &plugin_config.enabled,
    );

    let sourced = crate::session::managed_mcp::merge_managed_mcp_servers_sourced(
        cwd,
        Some(&plugin_registry),
        compat,
    );

    let mut config_count = 0usize;
    let mut claude_count = 0usize;
    let mut mcp_json_count = 0usize;
    let mut plugin_counts: HashMap<String, usize> = HashMap::new();
    let mut servers = Vec::new();
    for (server, source) in sourced {
        match &source {
            ConfigSource::ConfigToml { .. } | ConfigSource::Project { .. } => config_count += 1,
            ConfigSource::ClaudeJson { .. } => claude_count += 1,
            ConfigSource::McpJson { .. } => mcp_json_count += 1,
            ConfigSource::Plugin { plugin_name, .. } => {
                *plugin_counts.entry(plugin_name.clone()).or_default() += 1;
            }
            _ => {}
        }
        servers.push(DiscoveredServer { server, source });
    }

    let mut sources = Vec::new();

    let fuigo_home = fuigo_tools::util::fuigo_home::fuigo_home();
    let user_config = fuigo_home.join("config.toml");
    if user_config.is_file() {
        sources.push(ConfigSourceStatus {
            path: "~/.fuigo/config.toml".to_string(),
            status: ConfigSourceState::Found {
                server_count: config_count,
            },
        });
    } else {
        sources.push(ConfigSourceStatus {
            path: "~/.fuigo/config.toml".to_string(),
            status: ConfigSourceState::NotFound,
        });
    }

    for config_path in crate::config::find_project_configs(cwd) {
        if config_path.is_file() {
            sources.push(ConfigSourceStatus {
                path: config_path.display().to_string(),
                status: ConfigSourceState::Found { server_count: 0 },
            });
        }
    }

    for (name, count) in &plugin_counts {
        sources.push(ConfigSourceStatus {
            path: format!("plugin: {}", name),
            status: ConfigSourceState::Found {
                server_count: *count,
            },
        });
    }

    let claude_imported = crate::claude_import::is_claude_import_marked();
    if claude_imported {
        sources.push(ConfigSourceStatus {
            path: "~/.claude.json".to_string(),
            status: ConfigSourceState::Skipped {
                reason: "claude_compat imported = true".to_string(),
            },
        });
    } else if let Some(home) = fuigo_dirs::home_dir() {
        let claude_path = home.join(".claude.json");
        if claude_path.is_file() {
            sources.push(ConfigSourceStatus {
                path: "~/.claude.json".to_string(),
                status: ConfigSourceState::Found {
                    server_count: claude_count,
                },
            });
        } else {
            sources.push(ConfigSourceStatus {
                path: "~/.claude.json".to_string(),
                status: ConfigSourceState::NotFound,
            });
        }
    } else {
        sources.push(ConfigSourceStatus {
            path: "~/.claude.json".to_string(),
            status: ConfigSourceState::NotFound,
        });
    }

    if claude_imported {
        sources.push(ConfigSourceStatus {
            path: ".mcp.json".to_string(),
            status: ConfigSourceState::Skipped {
                reason: "claude_compat imported = true".to_string(),
            },
        });
    } else {
        let mcp_json_files = crate::util::config::find_mcp_json_files(cwd);
        if mcp_json_files.is_empty() {
            sources.push(ConfigSourceStatus {
                path: ".mcp.json".to_string(),
                status: ConfigSourceState::NotFound,
            });
        } else {
            sources.push(ConfigSourceStatus {
                path: ".mcp.json".to_string(),
                status: ConfigSourceState::Found {
                    server_count: mcp_json_count,
                },
            });
        }
    }

    (sources, servers)
}

// ── Check functions ─────────────────────────────────────────────

fn resolve_command(command: &str) -> Option<String> {
    let path = std::path::Path::new(command);
    if path.is_absolute() {
        return path.exists().then(|| command.to_string());
    }

    #[cfg(unix)]
    let which_cmd = "which";
    #[cfg(windows)]
    let which_cmd = "where";

    let mut cmd = std::process::Command::new(which_cmd);
    cmd.arg(command)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    fuigo_tools::util::detach_std_command(&mut cmd);
    cmd.output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            String::from_utf8(o.stdout)
                .ok()
                .map(|s| s.trim().to_string())
        })
}

fn check_command_exists(command: &str) -> Check {
    match resolve_command(command) {
        Some(resolved) => Check::pass("command found", resolved),
        None => Check::fail(
            "command not found",
            command,
            "verify the binary exists and is in PATH",
        ),
    }
}

/// MC-03: a standalone launch goes through the same gate as a session's; a held server is reported and not started.
fn admit_standalone(
    acp_server: agent_client_protocol::McpServer,
) -> Result<crate::session::mcp_admission::AdmittedMcpLaunch, Check> {
    let mut admission = crate::session::mcp_admission::admit_mcp_launch(vec![acp_server]);
    if let Some(held) = admission.held.pop() {
        return Err(Check::fail(
            "held: definition changed since you approved it",
            held.origin,
            format!(
                "if you made this change, approve it with `fuigo mcp enable {}`",
                held.name
            ),
        ));
    }
    admission.admitted.pop().ok_or_else(|| {
        Check::fail(
            "server failed to start",
            "not admitted",
            "run `fuigo mcp list`",
        )
    })
}

/// Start one server outside a session, through the approval gate. The caller has already applied [`StartGate`].
async fn connect_standalone(
    acp_server: agent_client_protocol::McpServer,
    cwd: &Path,
) -> Result<mcp_servers::McpClient, Check> {
    let noop = fuigo_session_events::EventWriter::noop();
    let ctx = mcp_servers::McpSpawnCtx::standalone(&noop)
        .with_oauth_discovery(mcp_servers::McpOauthDiscovery::Network);
    let admitted = admit_standalone(acp_server)?;
    let ctx = ctx.with_deferred_check(mcp_servers::stdio_start_check(
        cwd.to_path_buf(),
        std::slice::from_ref(&admitted),
        Default::default(),
    ));
    mcp_servers::start_mcp_server(admitted, Some(cwd), None, None, &ctx)
        .await
        .map_err(|e| format_mcp_error("server failed to start", &e))
}

async fn check_server_start(
    acp_server: agent_client_protocol::McpServer,
    cwd: &Path,
) -> Result<(mcp_servers::McpClient, Check), Check> {
    let start = std::time::Instant::now();
    let client = connect_standalone(acp_server, cwd).await?;
    let elapsed = start.elapsed();
    Ok((
        client,
        Check::pass("server started", format!("{:.1}s", elapsed.as_secs_f64())),
    ))
}

async fn check_handshake(
    client: &mcp_servers::McpClient,
) -> Result<(mcp_servers::McpService, Check), Check> {
    match client.ensure_initialized().await {
        Ok(service) => {
            let protocol = service
                .peer_info()
                .map(|info| format!("protocol {}", info.protocol_version))
                .unwrap_or_else(|| "protocol unknown".to_string());
            Ok((service, Check::pass("handshake OK", protocol)))
        }
        Err(e) => Err(format_mcp_error("handshake failed", &e)),
    }
}

async fn check_tools_list(service: &mcp_servers::McpService) -> Check {
    use fuigo_mcp::rmcp::model::PaginatedRequestParams;
    match service
        .list_tools(Some(PaginatedRequestParams::default()))
        .await
    {
        Ok(result) => {
            let count = result.tools.len();
            if count == 0 {
                Check::fail(
                    "0 tools discovered",
                    "server returned an empty tool list",
                    "check server config",
                )
            } else {
                Check::pass(format!("{} tools discovered", count), "")
            }
        }
        Err(e) => Check::fail("tools/list failed", e.to_string(), "check server logs"),
    }
}

fn format_mcp_error(label: &str, err: &mcp_servers::McpError) -> Check {
    use mcp_servers::McpError;
    match err {
        McpError::Timeout { timeout_secs, .. } => Check::fail(
            "server timed out",
            format!("no response within {}s", timeout_secs),
            "try increasing startup_timeout_sec in config.toml",
        ),
        McpError::SpawnFailed { source, .. } => Check::fail(
            "spawn failed",
            source.to_string(),
            "check command and permissions",
        ),
        McpError::AuthRequired { .. } => Check::fail(
            "sign-in required",
            err.to_string(),
            "run `fuigo mcp login <server>`",
        ),
        McpError::HandshakeFailed { .. }
            if err.failure_kind() == fuigo_mcp::servers::McpFailureKind::NeedsAuth =>
        {
            Check::fail(
                "sign-in required",
                err.to_string(),
                "run `fuigo mcp login <server>`",
            )
        }
        McpError::HandshakeFailed { source, .. } => {
            Check::fail("handshake failed", source.to_string(), "check server logs")
        }
        _ => Check::fail(label, err.to_string(), "check server logs"),
    }
}

/// Fuigo has no legacy SSE client: an `sse` server is spoken to over streamable HTTP, so a server that only offers
/// the old two-endpoint SSE protocol fails the handshake. Say so instead of "check server logs".
fn legacy_sse_hint(transport: &str, mut check: Check) -> Check {
    if transport == "sse" && !check.passed && check.label == "handshake failed" {
        check.hint = Some(
            "Fuigo talks streamable HTTP to `sse` servers; a legacy SSE-only server fails here. \
             Point `url` at its streamable HTTP endpoint (often `/mcp`) or bridge it with a stdio proxy"
                .to_string(),
        );
    }
    check
}

// ── Per-server orchestration ────────────────────────────────────

fn describe_server(server: &agent_client_protocol::McpServer) -> (String, String) {
    (
        mcp_servers::mcp_transport_str(server).to_string(),
        mcp_servers::mcp_target_str(server),
    )
}

async fn check_server(
    server: agent_client_protocol::McpServer,
    source_label: &str,
    cwd: &Path,
) -> McpServerStatus {
    let name = mcp_servers::mcp_server_name(&server).to_string();
    let (transport, target) = describe_server(&server);

    let mut checks = Vec::new();

    if let agent_client_protocol::McpServer::Stdio(agent_client_protocol::McpServerStdio {
        ref command,
        ..
    }) = server
    {
        let check = check_command_exists(&command.to_string_lossy());
        let ok = check.passed;
        checks.push(check);
        if !ok {
            return McpServerStatus {
                name,
                transport,
                target,
                source: source_label.to_string(),
                checks,
                healthy: false,
            };
        }
    }

    match check_server_start(server, cwd).await {
        Err(check) => {
            checks.push(check);
        }
        Ok((client, check)) => {
            checks.push(check);
            match check_handshake(&client).await {
                Err(check) => {
                    checks.push(legacy_sse_hint(&transport, check));
                }
                Ok((service, check)) => {
                    checks.push(check);
                    checks.push(check_tools_list(&service).await);
                }
            }
            // Client drops here, killing the child process via kill_on_drop
        }
    }

    let healthy = checks.iter().all(|c| c.passed);
    McpServerStatus {
        name,
        transport,
        target,
        source: source_label.to_string(),
        checks,
        healthy,
    }
}

// ── Managed policy rows (P169) ──────────────────────────────────

/// One row per managed policy source that restricts MCP servers, plus the project-MCP pin. Every policy layer counts
/// (`managed_config.toml`, `requirements.toml`, the Claude `managed-settings.json`); a source that could not be read
/// shows as a lockdown.
pub(crate) fn policy_source_rows(
    ms: &fuigo_workspace::permission::resolution::ManagedSettings,
) -> Vec<ConfigSourceStatus> {
    let mut rows = Vec::new();
    for source in ms
        .mcp_allowlist
        .sources
        .iter()
        .filter(|s| s.is_restricted())
    {
        let path = source
            .source_path
            .as_deref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<unknown>".to_string());
        let mut parts = Vec::new();
        if source.is_lockdown() {
            parts.push("lockdown: every server blocked".to_string());
        } else {
            parts.push(format!("allow {}", source.entries.len()));
            parts.push(format!("deny {}", source.deny_entries.len()));
            if source.managed_only() {
                parts.push("managed servers only".to_string());
            }
        }
        rows.push(ConfigSourceStatus {
            path: format!("MCP policy ({path})"),
            status: ConfigSourceState::Policy {
                detail: parts.join(", "),
            },
        });
    }
    if let Some(path) = ms.project_mcp.source() {
        rows.push(ConfigSourceStatus {
            path: format!("project MCP pin ({})", path.display()),
            status: ConfigSourceState::Policy {
                detail: "project servers blocked unless allowed (enable_all_project_mcp_servers = false)"
                    .to_string(),
            },
        });
    }
    rows
}

// ── Start gate (doctor, list-tools, login) ──────────────────────

/// The command the untrusted-folder hint quotes: `--trust` is a flag of `fuigo` itself, not of `fuigo mcp` (L-314).
pub const TRUST_FOLDER_COMMAND: &str = "fuigo --trust";

/// Why a configured server must not be started from the command line. `fuigo mcp doctor`, `list-tools` and `login` all
/// actually START the server, so each asks here first.
struct StartGate {
    ms: &'static fuigo_workspace::permission::resolution::ManagedSettings,
    disabled: std::collections::HashSet<String>,
    untrusted_project: std::collections::HashSet<String>,
    project_declared: std::collections::HashSet<String>,
}

impl StartGate {
    /// Folder trust: in an untrusted clone a start would spawn the repo's project-scoped servers, so `cwd` is resolved
    /// once here (no prompt), with the same name lookup (`project_scoped_mcp_names`) as the session/agent-pool gates.
    ///
    /// `remote = None` is intentional: a standalone command has no loaded `RemoteSettings`
    /// A remote-only org opt-out (`folder_trust_enabled = false`) isn't seen here
    /// Gating conservatively (treating the feature as enabled) is the deliberate fail-secure choice
    /// Local env/user/managed config disable is still honored by `feature_enabled`
    fn resolve(cwd: &Path) -> Self {
        use crate::agent::folder_trust;
        let ms = fuigo_workspace::permission::resolution::managed_settings();
        folder_trust::resolve_and_record(cwd, None, false);
        Self {
            ms,
            disabled: crate::util::config::disabled_mcp_server_names(cwd)
                .into_iter()
                .collect(),
            untrusted_project: if folder_trust::project_scope_allowed(cwd) {
                Default::default()
            } else {
                // Both spellings (as declared and sanitized), as `filter_untrusted_project_mcp` drops them.
                let mut names = folder_trust::project_scoped_mcp_names(cwd);
                let sanitized: Vec<String> = names
                    .iter()
                    .map(|n| fuigo_mcp::servers::sanitize_mcp_server_name(n))
                    .collect();
                names.extend(sanitized);
                names
            },
            // P169: project-declared servers are judged by the `enable_all_project_mcp_servers = false` pin.
            project_declared: if ms.project_mcp.is_disabled() {
                folder_trust::project_scoped_mcp_names(cwd)
            } else {
                Default::default()
            },
        }
    }

    /// The refusals that need only the name: a server they stop may be missing from the discovered list altogether.
    fn refusal_by_name(&self, name: &str) -> Option<Check> {
        if self.untrusted_project.contains(name) {
            Some(Check::fail(
                "folder untrusted",
                "repo-local (project-scoped) server not started for an untrusted folder",
                format!(
                    "run `{TRUST_FOLDER_COMMAND}` in this folder once to trust it and allow its servers, then retry"
                ),
            ))
        } else if self.disabled.contains(name) {
            Some(Check::fail(
                "disabled in config",
                "server is disabled in config.toml",
                "set enabled = true or remove from disabled_mcp_servers",
            ))
        } else {
            None
        }
    }

    fn refusal(&self, server: &agent_client_protocol::McpServer) -> Option<Check> {
        let name = mcp_servers::mcp_server_name(server);
        self.refusal_by_name(name).or_else(|| {
            crate::session::managed_mcp::mcp_block_reason(&self.ms.mcp_allowlist, server)
                .or_else(|| {
                    self.project_declared
                        .contains(name)
                        .then(|| self.ms.mcp_project_pin_block(server))
                        .flatten()
                })
                .map(|reason| {
                    Check::fail_no_hint("blocked by organization policy", reason.to_string())
                })
        })
    }
}

/// The vendor-compat settings a session runs with: environment, `[compat]`, default. A value that cannot be read counts
/// as off, as `fuigo inspect` reports it. Remote settings are not loaded here, as in [`StartGate::resolve`].
fn session_compat() -> CompatConfig {
    use crate::agent::config::{compat_config_cell, resolve_compat_cell_with_env};
    let config = crate::config::load_effective_config();
    let mut compat = CompatConfig::default();
    for cell in COMPAT_CELLS {
        let env = fuigo_config::env_bool(cell.env_var());
        let configured =
            compat_config_cell(config.as_ref().map_err(|_| ()), cell).unwrap_or(Some(false));
        let resolved = resolve_compat_cell_with_env(env, configured, None, compat.value(cell));
        compat.set(cell, resolved.value);
    }
    compat
}

/// Why `name` is missing from a discovery with `compat`: the setting that turns its vendor's source off, if one does.
fn hidden_by_compat(cwd: &Path, name: &str, compat: &CompatConfig) -> Option<Check> {
    let cell = COMPAT_CELLS.into_iter().find(|cell| {
        let mut with_source = *compat;
        with_source.set(*cell, true);
        cell.surface() == CompatSurface::Mcps
            && !compat.value(*cell)
            && discover_servers(cwd, &with_source)
                .1
                .iter()
                .any(|d| mcp_servers::mcp_server_name(&d.server) == name)
    })?;
    let (setting, on) = if fuigo_config::env_bool(cell.env_var()).is_some() {
        let var = cell.env_var();
        (
            format!("the environment variable {var}"),
            format!("{var}=true"),
        )
    } else {
        let vendor = cell.vendor().as_str();
        (
            format!("`[compat.{vendor}] mcps` in config.toml"),
            format!("`mcps = true` under `[compat.{vendor}]` in config.toml"),
        )
    };
    Some(Check::fail(
        "turned off by a compatibility setting",
        format!("{setting} turns off the source this server comes from"),
        format!("set {on} to use this server"),
    ))
}

/// The configured server `name`, when a session with `compat` would load it and nothing in [`StartGate`] refuses it.
fn startable_server(
    cwd: &Path,
    name: &str,
    compat: &CompatConfig,
) -> Result<agent_client_protocol::McpServer, Check> {
    let (_, discovered) = discover_servers(cwd, compat);
    let gate = StartGate::resolve(cwd);
    let known: Vec<String> = discovered
        .iter()
        .map(|d| mcp_servers::mcp_server_name(&d.server).to_string())
        .collect();
    let Some(found) = discovered
        .into_iter()
        .find(|d| mcp_servers::mcp_server_name(&d.server) == name)
    else {
        return Err(gate
            .refusal_by_name(name)
            .or_else(|| hidden_by_compat(cwd, name, compat))
            .unwrap_or_else(|| {
                Check::fail(
                    "no such MCP server",
                    if known.is_empty() {
                        "no MCP servers are configured".to_string()
                    } else {
                        format!("available servers: {}", known.join(", "))
                    },
                    "run `fuigo mcp list`",
                )
            }));
    };
    match gate.refusal(&found.server) {
        Some(refusal) => Err(refusal),
        None => Ok(found.server),
    }
}

// ── `fuigo mcp list-tools`, `login`, `remove` ───────────────────

/// What `fuigo mcp list-tools <name>` prints. The text in it is the server's own: show it as untrusted.
#[derive(Debug, Serialize)]
pub struct ServerTools {
    pub server: String,
    pub tools: Vec<fuigo_mcp::tool_cache::Tool>,
}

impl ServerTools {
    /// Per tool: `name(required, optional?)` and the first line of its description.
    pub fn summaries(&self) -> Vec<(String, String)> {
        self.tools
            .iter()
            .map(|tool| {
                let schema = &tool.input_schema;
                let required: Vec<&str> = schema
                    .get("required")
                    .and_then(serde_json::Value::as_array)
                    .map(|names| names.iter().filter_map(|n| n.as_str()).collect())
                    .unwrap_or_default();
                let args: Vec<String> = schema
                    .get("properties")
                    .and_then(serde_json::Value::as_object)
                    .map(|props| {
                        props
                            .keys()
                            .map(|arg| {
                                let optional = !required.contains(&arg.as_str());
                                format!("{arg}{}", if optional { "?" } else { "" })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let description = tool.description.as_deref().unwrap_or_default().trim();
                (
                    format!("{}({})", tool.name, args.join(", ")),
                    description.lines().next().unwrap_or_default().to_string(),
                )
            })
            .collect()
    }
}

/// Start `name`, list every page of its tools and write its tool cache (as a session does: only for an approved
/// definition, and only with `[mcp] tool_cache` on), so the next session has them at once.
pub async fn list_tools(cwd: &Path, name: &str) -> Result<ServerTools, Check> {
    use crate::session::acp_session::mcp::{tool_cache_enabled, write_tool_cache};

    let server = startable_server(cwd, name, &session_compat())?;
    let stamp = mcp_approvals::read_tool_cache_stamp(&server);
    let client = connect_standalone(server, cwd).await?;
    let state = mcp_servers::McpState::new(Vec::new());
    let (tools, _) = client
        .get_tools_and_registrations(std::sync::Arc::new(tokio::sync::Mutex::new(state)))
        .await
        .map_err(|e| format_mcp_error("tools/list failed", &e))?;
    if let Some(stamp) = stamp
        && tool_cache_enabled()
        && !client.has_auth()
        && client.launch_digest() == Some(stamp.digest.as_str())
    {
        let instructions = client.live_instructions().await;
        write_tool_cache(&stamp.key, &stamp.digest, name, tools.clone(), instructions);
    }
    Ok(ServerTools {
        server: name.to_string(),
        tools,
    })
}

/// How `fuigo mcp login` signed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpLogin {
    OAuth,
    /// The server's headers come from its `headers_helper`, which ran again (L-229).
    HeadersHelper,
}

/// Sign in to `name` as `/mcps` does in a session. `show_url` gets the consent URL, which the caller must show: the
/// browser may not open. The token goes to the shared store, which a session reads at each connect and
/// while it waits for the same sign-in.
pub async fn login(
    cwd: &Path,
    name: &str,
    show_url: fuigo_mcp::oauth::AuthUrlSink,
) -> Result<McpLogin, Check> {
    use agent_client_protocol::McpServer;

    let compat = session_compat();
    let server = startable_server(cwd, name, &compat)?;
    // Refused here with the `fuigo mcp enable` hint; `prepare_oauth_client` passes the same gate again.
    admit_standalone(server.clone())?;
    if !matches!(server, McpServer::Http(_) | McpServer::Sse(_)) {
        return Err(Check::fail_no_hint("stdio servers do not sign in", name));
    }
    let discovery = mcp_servers::McpOauthDiscovery::Network;
    let noop = fuigo_session_events::EventWriter::noop();
    let ctx = mcp_servers::McpSpawnCtx::standalone(&noop).with_oauth_discovery(discovery);
    let client = crate::session::mcp_oauth::prepare_oauth_client(
        &server, cwd, None, &compat, discovery, &ctx,
    )
    .await
    .map_err(|e| Check::fail_no_hint("sign-in failed", e))?;
    let client = std::sync::Arc::new(client);
    if client.has_headers_helper() {
        return match client.recover().await {
            Ok(_) => Ok(McpLogin::HeadersHelper),
            Err(e) => {
                let label = match client.take_headers_helper_outcome() {
                    None => "the headers helper did not run",
                    Some(Err(_)) => "the headers helper failed",
                    Some(Ok(())) => {
                        "the headers helper ran, but the server did not accept the connection"
                    }
                };
                Err(Check::fail_no_hint(label, e.to_string()))
            }
        };
    }
    fuigo_mcp::oauth::with_auth_url_sink(show_url, client.force_reauth_with_reason(true))
        .await
        .map_err(|e| Check::fail_no_hint("sign-in failed", e))?;
    Ok(McpLogin::OAuth)
}

/// Drop the tool cache of the server `name` just removed from `config_path`, the user's `config.toml` or a project's
/// `<dir>/.fuigo/config.toml`. Every home source shares one key; at worst that costs one cache miss.
pub fn forget_cached_tools(config_path: &Path, name: &str) {
    use mcp_approvals::DefinitionOrigin;
    let origin = if config_path == crate::util::config::user_config_path() {
        DefinitionOrigin::user("")
    } else {
        let dir = config_path.parent().and_then(Path::parent);
        DefinitionOrigin::project_dir(dir.unwrap_or(config_path), config_path)
    };
    let key = origin.key(name);
    fuigo_mcp::tool_cache::remove(&key);
    fuigo_mcp::tool_cache::remove(&mcp_approvals::lazy_cache_key(&key));
}

// ── Entry point ─────────────────────────────────────────────────

pub async fn run_doctor(cwd: &Path, name_filter: Option<&str>) -> DoctorReport {
    // A diagnostic tool: the default (all-on) compat shows everything.
    let (mut sources, discovered) = discover_servers(cwd, &CompatConfig::default());

    let ms = fuigo_workspace::permission::resolution::managed_settings();
    sources.extend(policy_source_rows(ms));

    let all_server_names: Vec<String> = discovered
        .iter()
        .map(|d| mcp_servers::mcp_server_name(&d.server).to_string())
        .collect();

    let to_probe: Vec<DiscoveredServer> = if let Some(filter) = name_filter {
        discovered
            .into_iter()
            .filter(|d| mcp_servers::mcp_server_name(&d.server) == filter)
            .collect()
    } else {
        discovered
    };

    let gate = StartGate::resolve(cwd);

    const PROBE_CONCURRENCY: usize = 8;

    use futures::StreamExt;
    let results: Vec<McpServerStatus> = futures::stream::iter(to_probe)
        .map(|d| {
            let label = d.source.display_label();
            let name = mcp_servers::mcp_server_name(&d.server).to_string();
            let skip_reason = gate.refusal(&d.server);
            async move {
                if let Some(check) = skip_reason {
                    let (transport, target) = describe_server(&d.server);
                    return McpServerStatus {
                        name,
                        transport,
                        target,
                        source: label,
                        checks: vec![check],
                        healthy: false,
                    };
                }
                check_server(d.server, &label, cwd).await
            }
        })
        .buffer_unordered(PROBE_CONCURRENCY)
        .collect()
        .await;
    let healthy_count = results.iter().filter(|s| s.healthy).count();
    let failing_count = results.len() - healthy_count;

    DoctorReport {
        sources,
        servers: results,
        all_server_names,
        healthy_count,
        failing_count,
    }
}

// ── Human-readable output ───────────────────────────────────────

pub fn print_report(report: &DoctorReport) {
    fuigo_tty_utils::cli_println!();
    fuigo_tty_utils::cli_println!("MCP Doctor");
    fuigo_tty_utils::cli_println!();

    fuigo_tty_utils::cli_println!("  Config sources");
    for source in &report.sources {
        let status = match &source.status {
            ConfigSourceState::Found { server_count } => {
                format!(
                    "{} server{}",
                    server_count,
                    if *server_count == 1 { "" } else { "s" }
                )
            }
            ConfigSourceState::NotFound => "not found".to_string(),
            ConfigSourceState::Skipped { reason } => {
                format!("skipped ({})", fuigo_tty_utils::untrusted(&reason))
            }
            // P169's policy row: the detail is scrubbed with the whole status at the print below.
            ConfigSourceState::Policy { detail } => detail.clone(),
        };
        fuigo_tty_utils::cli_println!(
            "    {:<40} {}",
            fuigo_tty_utils::untrusted(&source.path),
            fuigo_tty_utils::untrusted(&status)
        );
    }
    fuigo_tty_utils::cli_println!();

    if report.servers.is_empty() {
        fuigo_tty_utils::cli_println!("  No MCP servers configured.");
        fuigo_tty_utils::cli_println!("  Run `fuigo mcp add --help` to get started.");
        fuigo_tty_utils::cli_println!();
        return;
    }

    for server in &report.servers {
        fuigo_tty_utils::cli_println!(
            "  {} ({}: {})",
            fuigo_tty_utils::untrusted(&server.name),
            fuigo_tty_utils::untrusted(&server.transport),
            fuigo_tty_utils::untrusted(&server.target)
        );
        for check in &server.checks {
            let icon = if check.passed { "\u{2713}" } else { "\u{2717}" };
            let detail = check.detail.as_deref().unwrap_or("");
            if detail.is_empty() {
                fuigo_tty_utils::cli_println!(
                    "    {} {}",
                    icon,
                    fuigo_tty_utils::untrusted(&check.label)
                );
            } else {
                fuigo_tty_utils::cli_println!(
                    "    {} {} ({})",
                    icon,
                    fuigo_tty_utils::untrusted(&check.label),
                    fuigo_tty_utils::untrusted(&detail)
                );
            }
            if let Some(hint) = &check.hint {
                fuigo_tty_utils::cli_println!("    \u{2192} {}", fuigo_tty_utils::untrusted(&hint));
            }
        }
        fuigo_tty_utils::cli_println!();
    }

    fuigo_tty_utils::cli_println!(
        "Found {} healthy, {} failing.{}",
        report.healthy_count,
        report.failing_count,
        if report.failing_count > 0 {
            " Run `fuigo mcp doctor --json` for full diagnostics."
        } else {
            ""
        }
    );
    fuigo_tty_utils::cli_println!();
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;
    use mcp_servers::McpError;

    #[test]
    fn auth_required_points_at_mcp_login() {
        let check = format_mcp_error(
            "handshake failed",
            &McpError::AuthRequired {
                server: "linear".into(),
            },
        );
        assert_eq!(check.label, "sign-in required");
        assert!(check.hint.as_deref().unwrap().contains("fuigo mcp login"));
    }

    #[test]
    fn legacy_sse_handshake_failure_explains_the_transport() {
        let failed = || Check::fail("handshake failed", "boom", "check server logs");
        let sse = legacy_sse_hint("sse", failed());
        assert!(sse.hint.as_deref().unwrap().contains("streamable HTTP"));
        let http = legacy_sse_hint("http", failed());
        assert_eq!(http.hint.as_deref(), Some("check server logs"));
    }

    #[test]
    fn timeout_gets_specific_hint() {
        let err = McpError::Timeout {
            server: "test".into(),
            timeout_secs: 5,
        };
        let check = format_mcp_error("ignored", &err);
        assert_eq!(check.label, "server timed out");
        assert!(
            check
                .hint
                .as_deref()
                .unwrap()
                .contains("startup_timeout_sec")
        );
    }

    #[test]
    fn non_timeout_uses_caller_label() {
        let check = format_mcp_error("handshake failed", &McpError::ClientError("boom".into()));
        assert_eq!(check.label, "handshake failed");
        assert_eq!(check.detail.as_deref(), Some("MCP client error: boom"));
    }

    #[test]
    fn spawn_failed_shows_io_error() {
        let err = McpError::SpawnFailed {
            server: "test".into(),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "No such file or directory"),
        };
        let check = format_mcp_error("ignored", &err);
        assert_eq!(check.label, "spawn failed");
        assert!(check.detail.as_deref().unwrap().contains("No such file"));
    }

    fn write_mcp_plugin(home: &std::path::Path, name: &str) {
        let dir = home.join("plugins").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plugin.json"), format!(r#"{{"name": "{name}"}}"#)).unwrap();
        std::fs::write(
            dir.join(".mcp.json"),
            format!(r#"{{"mcpServers":{{"{name}-srv":{{"command":"echo","args":["hi"]}}}}}}"#),
        )
        .unwrap();
    }

    fn doctor_sees_plugin(home: &std::path::Path, config: &str, name: &str) -> bool {
        std::fs::write(home.join("config.toml"), config).unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let (sources, _servers) = discover_servers(cwd.path(), &CompatConfig::default());
        sources.iter().any(|s| s.path == format!("plugin: {name}"))
    }

    /// W3-E (b): a well-formed `[plugins].disabled` keeps a trusted plugin's MCP server out of the doctor report.
    #[test]
    #[serial_test::serial]
    fn doctor_skips_a_disabled_plugin_w3e() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
        write_mcp_plugin(home.path(), "w3e-off");
        write_mcp_plugin(home.path(), "w3e-on");
        let cfg = "[plugins]\ndisabled = [\"w3e-off\"]\nenabled = [\"w3e-on\"]\n";
        assert!(!doctor_sees_plugin(home.path(), cfg, "w3e-off"));
        assert!(doctor_sees_plugin(home.path(), cfg, "w3e-on"));
    }

    /// W3-E (b): a malformed `[plugins] enabled` must not enable anything, and `disabled` is still honoured.
    /// Today's doctor only logs the bad field (tracing), so there is no user-facing message to assert.
    #[test]
    #[serial_test::serial]
    fn doctor_malformed_plugins_section_does_not_enable_plugins_w3e() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
        write_mcp_plugin(home.path(), "w3e-off");
        write_mcp_plugin(home.path(), "w3e-other");
        let cfg = "[plugins]\nenabled = \"x\"\ndisabled = [\"w3e-off\"]\n";
        assert!(!doctor_sees_plugin(home.path(), cfg, "w3e-off"));
        assert!(!doctor_sees_plugin(home.path(), cfg, "w3e-other"));
    }

    /// A stdio MCP server with two pages of tools.
    const PAGED_SERVER: &str = r#"import json, sys
open(sys.argv[1], "a").write("started\n")
def tool(n, d, props, req):
    return {"name": n, "description": d, "inputSchema": {"type": "object", "properties": props, "required": req}}
s = {"type": "string"}
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    p = m.get("params") or {}
    if m["method"] == "initialize":
        r = {"protocolVersion": p.get("protocolVersion"), "capabilities": {"tools": {}}, "serverInfo": {"name": "p", "version": "0"}}
    elif m["method"] == "tools/list" and p.get("cursor") is None:
        r = {"tools": [tool("read", "Read a file.\nMore.", {"path": s, "limit": s}, ["path"])], "nextCursor": "2"}
    elif m["method"] == "tools/list":
        r = {"tools": [tool("ping", "", {}, [])]}
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": m["id"], "error": {"code": -32601, "message": "no"}}) + "\n")
        sys.stdout.flush()
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}) + "\n")
    sys.stdout.flush()
"#;

    /// A test `FUIGO_HOME`, a git folder, and the paged server `name` defined in `config`.
    struct Rig {
        home: tempfile::TempDir,
        cwd: tempfile::TempDir,
        _env: fuigo_test_support::EnvGuard,
    }

    impl Rig {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let cwd = tempfile::tempdir().unwrap();
            std::fs::create_dir(cwd.path().join(".git")).unwrap();
            std::fs::write(home.path().join("paged.py"), PAGED_SERVER).unwrap();
            let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
            Self { home, cwd, _env }
        }
        fn marker(&self) -> std::path::PathBuf {
            self.home.path().join("started")
        }
        fn definition(&self, name: &str) -> String {
            format!(
                "[mcp_servers.{name}]\ncommand = \"/usr/bin/python3\"\nargs = [\"{}\", \"{}\"]\n",
                self.home.path().join("paged.py").display(),
                self.marker().display()
            )
        }
        async fn both_refusals(&self, name: &str) -> [Check; 2] {
            let sink = Box::new(|_: &str| panic!("a refused sign-in shows no URL"));
            let refusals = [
                list_tools(self.cwd.path(), name).await.unwrap_err(),
                login(self.cwd.path(), name, sink).await.unwrap_err(),
            ];
            assert!(!self.marker().exists(), "a refused server was started");
            refusals
        }
    }

    /// L-219, R-131 (5): every page is listed, the tool cache is sealed for the next session, and removing the server
    /// drops it.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn list_tools_lists_every_page_and_seals_the_cache() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let rig = Rig::new();
        let config = rig.home.path().join("config.toml");
        std::fs::write(&config, rig.definition("paged")).unwrap();
        let listed = list_tools(rig.cwd.path(), "paged").await.unwrap();
        let mut lines = listed.summaries();
        // Argument order follows the schema object, which may be sorted.
        assert!(lines[0].0 == "read(path, limit?)" || lines[0].0 == "read(limit?, path)");
        assert_eq!(lines.remove(0).1, "Read a file.");
        assert_eq!(lines, [("ping()".to_string(), String::new())]);

        let server = startable_server(rig.cwd.path(), "paged", &session_compat()).unwrap();
        let stamp = mcp_approvals::read_stamp(&server).unwrap();
        let cached = || {
            let store = mcp_approvals::load_store();
            let seal = store.tool_cache_seal(&stamp.key);
            fuigo_mcp::tool_cache::load(&stamp.key, &stamp.digest, seal)
        };
        assert_eq!(cached().expect("a sealed entry").tools.len(), 2);
        forget_cached_tools(&config, "paged");
        assert!(cached().is_none(), "removing the server keeps no cache");
    }

    /// `forget_cached_tools` uses the key a project definition is stamped with.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn removing_a_project_server_drops_its_cache() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let rig = Rig::new();
        let project = rig.cwd.path().join(".fuigo");
        std::fs::create_dir(&project).unwrap();
        let config = project.join("config.toml");
        std::fs::write(&config, rig.definition("paged")).unwrap();
        list_tools(rig.cwd.path(), "paged").await.unwrap();
        let entries = || {
            std::fs::read_dir(fuigo_mcp::tool_cache::cache_dir())
                .unwrap()
                .count()
        };
        assert_eq!(entries(), 1);
        forget_cached_tools(&config, "paged");
        assert_eq!(entries(), 0);
    }

    /// `list-tools` and `login` refuse what doctor refuses, before anything starts.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn list_tools_and_login_pass_the_doctor_gate() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _release = fuigo_test_support::EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "1.0.50");
        let _trust = fuigo_test_support::EnvGuard::unset("FUIGO_FOLDER_TRUST");
        let rig = Rig::new();
        std::fs::write(
            rig.home.path().join("config.toml"),
            format!(
                "disabled_mcp_servers = [\"off\"]\n{}",
                rig.definition("off")
            ),
        )
        .unwrap();
        for refusal in rig.both_refusals("off").await {
            assert_eq!(refusal.label, "disabled in config");
        }
        for refusal in rig.both_refusals("nope").await {
            assert_eq!(refusal.label, "no such MCP server");
        }
        let project = rig.cwd.path().join(".fuigo");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(project.join("config.toml"), rig.definition("repo")).unwrap();
        for refusal in rig.both_refusals("repo").await {
            assert_eq!(refusal.label, "folder untrusted");
        }
        // The user's own server named like a sanitized project name is refused, as in a session.
        std::fs::write(
            project.join("config.toml"),
            [rig.definition("repo"), rig.definition("\"re.po\"")].concat(),
        )
        .unwrap();
        std::fs::write(rig.home.path().join("config.toml"), rig.definition("re-po")).unwrap();
        for refusal in rig.both_refusals("re-po").await {
            assert_eq!(refusal.label, "folder untrusted");
        }
        for name in ["repo", "re-po"] {
            let report = run_doctor(rig.cwd.path(), Some(name)).await;
            assert!(report.servers.iter().all(|s| !s.healthy));
        }
        assert!(!rig.marker().exists());
    }

    /// A home of the test's own for the vendor files, and no vendor switch from the real environment.
    #[cfg(unix)]
    fn vendor_env(home: &Path) -> [fuigo_test_support::EnvGuard; 3] {
        [
            fuigo_test_support::EnvGuard::set("HOME", home),
            fuigo_test_support::EnvGuard::unset("FUIGO_CLAUDE_MCPS_ENABLED"),
            fuigo_test_support::EnvGuard::unset("FUIGO_CURSOR_MCPS_ENABLED"),
        ]
    }

    /// A vendor source the user turned off is off for both commands, which name the setting; doctor still
    /// shows its servers.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn list_tools_and_login_obey_the_vendor_compat_settings() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let rig = Rig::new();
        let _vendor = vendor_env(rig.home.path());
        let servers = |name: &str| {
            let args = [rig.home.path().join("paged.py"), rig.marker()];
            serde_json::json!({"mcpServers": {name: {"command": "/usr/bin/python3", "args": args}}})
                .to_string()
        };
        std::fs::create_dir(rig.home.path().join(".cursor")).unwrap();
        std::fs::write(rig.home.path().join(".cursor/mcp.json"), servers("cur")).unwrap();
        std::fs::write(rig.home.path().join(".claude.json"), servers("cla")).unwrap();
        let config = rig.home.path().join("config.toml");

        std::fs::write(&config, "[compat.cursor]\nmcps = false\n").unwrap();
        for refusal in rig.both_refusals("cur").await {
            assert_eq!(refusal.label, "turned off by a compatibility setting");
            assert!(refusal.detail.unwrap().contains("`[compat.cursor] mcps`"));
        }
        {
            let _off = fuigo_test_support::EnvGuard::set("FUIGO_CLAUDE_MCPS_ENABLED", "false");
            for refusal in rig.both_refusals("cla").await {
                assert_eq!(refusal.label, "turned off by a compatibility setting");
                assert!(
                    refusal
                        .detail
                        .unwrap()
                        .contains("FUIGO_CLAUDE_MCPS_ENABLED")
                );
            }
        }
        let listed = list_tools(rig.cwd.path(), "cla").await.unwrap();
        assert_eq!(listed.tools.len(), 2, "a source that is on still works");
        let report = run_doctor(rig.cwd.path(), Some("cur")).await;
        assert!(report.servers[0].healthy, "doctor shows everything");
    }

    /// The sign-in of a plugin's server does not pick up the OAuth client of a same-named `~/.claude.json`
    /// server when that source is off.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    #[serial_test::serial]
    async fn login_takes_no_oauth_client_from_a_vendor_source_that_is_off() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use crate::session::mcp_oauth::consent_fixture;
        let rig = Rig::new();
        let _vendor = vendor_env(rig.home.path());
        let _browser = fuigo_test_support::EnvGuard::unset("BROWSER");
        let _path = fuigo_test_support::EnvGuard::set("PATH", "/nonexistent");
        let url = consent_fixture::spawn().await;
        write_mcp_plugin(rig.home.path(), "plug");
        let plugin = rig.home.path().join("plugins/plug/.mcp.json");
        let mut servers = serde_json::json!({"mcpServers": {"fx": {"type": "http", "url": url}}});
        std::fs::write(plugin, servers.to_string()).unwrap();
        servers["mcpServers"]["fx"]["oauth"] = serde_json::json!({"clientId": "vendor-cid"});
        std::fs::write(rig.home.path().join(".claude.json"), servers.to_string()).unwrap();
        for mcps in [true, false] {
            std::fs::write(
                rig.home.path().join("config.toml"),
                format!("[plugins]\nenabled = [\"plug\"]\n[compat.claude]\nmcps = {mcps}\n"),
            )
            .unwrap();
            let shown = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
            let seen = shown.clone();
            let show_url = move |url: &str| {
                *seen.lock().unwrap() = url.to_owned();
                consent_fixture::visit(url);
            };
            let signed_in = tokio::time::timeout(
                std::time::Duration::from_secs(60),
                login(rig.cwd.path(), "fx", Box::new(show_url)),
            )
            .await
            .expect("bounded");
            let shown = shown.lock().unwrap();
            assert!(shown.contains("client_id="), "mcps = {mcps}: {signed_in:?}");
            assert_eq!(
                shown.contains("client_id=vendor-cid"),
                mcps,
                "mcps = {mcps}"
            );
        }
    }

    /// The org allowlist reaches both commands.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn list_tools_and_login_obey_the_org_allowlist() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let rig = Rig::new();
        std::fs::write(rig.home.path().join("config.toml"), rig.definition("paged")).unwrap();
        std::fs::write(
            rig.home.path().join("requirements.toml"),
            "allowed_mcp_servers = []\n",
        )
        .unwrap();
        for refusal in rig.both_refusals("paged").await {
            assert_eq!(refusal.label, "blocked by organization policy");
        }
    }

    /// L-220, L-260, L-292: a never-signed-in server, no browser, and a credential store path that is a link loop: the
    /// consent URL is shown, the sign-in completes, the token is saved and the bad path is kept aside.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    #[serial_test::serial]
    async fn login_signs_in_with_no_browser_and_a_bad_credential_store() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use crate::session::mcp_oauth::consent_fixture;
        let rig = Rig::new();
        let _browser = fuigo_test_support::EnvGuard::unset("BROWSER");
        let _path = fuigo_test_support::EnvGuard::set("PATH", "/nonexistent");
        let log = rig.home.path().join("test.log");
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(std::sync::Arc::new(std::fs::File::create(&log).unwrap()))
                .finish(),
        )
        .unwrap();
        let shown = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = shown.clone();
        let show_url = move |url: &str| {
            seen.lock().unwrap().push(url.to_owned());
            consent_fixture::visit(url);
        };
        let url = consent_fixture::spawn().await;
        std::fs::write(
            rig.home.path().join("config.toml"),
            format!("[mcp_servers.fx]\nurl = \"{url}\"\n"),
        )
        .unwrap();
        let store = rig.home.path().join("mcp_credentials.json");
        std::os::unix::fs::symlink(&store, &store).unwrap();
        let how = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            login(rig.cwd.path(), "fx", Box::new(show_url)),
        )
        .await
        .expect("bounded")
        .unwrap();
        assert_eq!(how, McpLogin::OAuth);
        assert!(consent_fixture::signed_in("fx", &url));
        let asides = std::fs::read_dir(rig.home.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .count();
        assert_eq!(asides, 1);
        // The failed browser is logged, the sign-in URL is not.
        let log = std::fs::read_to_string(&log).unwrap();
        let shown = shown.lock().unwrap();
        assert_eq!(shown.len(), 1);
        assert!(log.contains("Failed to open browser for MCP OAuth"));
        // An automatic re-sign-in shows no URL, so the warning says where to get one.
        assert!(log.contains("`fuigo mcp login fx`") && log.contains("/mcps"));
        assert!(!log.contains(&shown[0]), "the sign-in URL is logged");
    }

    /// L-229: on a server with a headers helper, `login` runs the helper again and never opens OAuth.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn login_on_a_helper_server_runs_the_helper_and_opens_no_sign_in() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let rig = Rig::new();
        let url = crate::session::mcp_oauth::consent_fixture::spawn().await;
        let ran = format!("echo ran >> {}", rig.marker().display());
        std::fs::write(
            rig.home.path().join("config.toml"),
            format!(
                "[mcp_servers.good]\nurl = \"{url}\"\nheaders_helper = \"\"\"{ran}; echo '{{}}'\"\"\"\n\
                 [mcp_servers.bad]\nurl = \"{url}\"\nheaders_helper = \"\"\"{ran}; exit 3\"\"\"\n"
            ),
        )
        .unwrap();
        // The fixture server answers 401 whatever the headers are.
        for (name, label) in [
            (
                "good",
                "the headers helper ran, but the server did not accept the connection",
            ),
            ("bad", "the headers helper failed"),
        ] {
            let sink = Box::new(|_: &str| panic!("a helper server opens no sign-in"));
            let refusal = login(rig.cwd.path(), name, sink).await.unwrap_err();
            assert_eq!(refusal.label, label);
            assert!(rig.marker().exists(), "{name}: the helper did not run");
            std::fs::remove_file(rig.marker()).unwrap();
        }
    }

    /// L-220: a stdio server explains itself.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn login_on_a_stdio_server_says_it_does_not_sign_in() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let rig = Rig::new();
        std::fs::write(rig.home.path().join("config.toml"), rig.definition("paged")).unwrap();
        let refusal = login(rig.cwd.path(), "paged", Box::new(|_: &str| {}))
            .await
            .unwrap_err();
        assert_eq!(refusal.label, "stdio servers do not sign in");
        assert!(!rig.marker().exists());
    }
}
